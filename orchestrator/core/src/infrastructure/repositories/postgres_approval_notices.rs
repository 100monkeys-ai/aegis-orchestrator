// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Whose answer requests wait for, in PostgreSQL
//!
//! Two things wait for a person: a gated tool call that is `pending` in
//! `tool_approval_requests`, and a running workflow run whose newest event
//! from the worker is a human gate's post.
//!
//! A workload's call is nobody's own. It waits for each person who may answer
//! it, the people the request list shows it to
//! (`workload_identity_service::authorize_person`): the person of a personal
//! workspace, whose tenant is `u-` and their id without its hyphens
//! (`TenantId::consumer_user_sub`), and a team's managers, its owner and its
//! admins while their membership is active
//! (`MembershipRole::can_manage_membership`). Left out, such a call was told
//! to nobody and ran out unanswered.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::postgres::PgPool;
use sqlx::Row;

use crate::application::approval_notices::{PersonWaitedOn, WaitingApprovals};
use crate::domain::repository::{RepositoryError, GATE_POSTED_EVENT_TYPE, LOCAL_SEQUENCE_START};

pub struct PostgresWaitingApprovals {
    pool: PgPool,
}

impl PostgresWaitingApprovals {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl WaitingApprovals for PostgresWaitingApprovals {
    async fn waited_on(
        &self,
        asked_by: DateTime<Utc>,
    ) -> Result<Vec<PersonWaitedOn>, RepositoryError> {
        let rows = sqlx::query(
            r#"
            WITH waiting AS (
                SELECT user_sub, created_at AS asked_at
                FROM tool_approval_requests
                WHERE status = 'pending' AND workload_initiator IS NULL
                UNION ALL
                SELECT approver.user_sub, r.created_at
                FROM tool_approval_requests r
                CROSS JOIN LATERAL (
                    SELECT m.user_id AS user_sub
                    FROM teams t
                    JOIN team_memberships m ON m.team_id = t.id
                    WHERE t.tenant_id = r.tenant_id
                      AND m.status = 'active'
                      AND m.role IN ('owner', 'admin')
                    UNION ALL
                    SELECT concat_ws('-',
                        substr(r.tenant_id, 3, 8), substr(r.tenant_id, 11, 4),
                        substr(r.tenant_id, 15, 4), substr(r.tenant_id, 19, 4),
                        substr(r.tenant_id, 23, 12))
                    WHERE r.tenant_id ~ '^u-[0-9A-Fa-f]{32}$'
                ) approver
                WHERE r.status = 'pending' AND r.workload_initiator IS NOT NULL
                UNION ALL
                SELECT w.initiating_user_sub, latest.created_at
                FROM workflow_executions w
                CROSS JOIN LATERAL (
                    SELECT e.event_type, e.created_at
                    FROM execution_events e
                    WHERE e.execution_id = w.id AND e.sequence_number < $2
                    ORDER BY e.sequence_number DESC
                    LIMIT 1
                ) latest
                WHERE w.status = 'running'
                  AND w.initiating_user_sub IS NOT NULL
                  AND w.workload_initiator IS NULL
                  AND latest.event_type = $3
            )
            SELECT user_sub, count(*) AS waiting, max(asked_at) AS newest_at,
                   max(asked_at) FILTER (WHERE asked_at <= $1) AS newest_due_at
            FROM waiting
            GROUP BY user_sub
            HAVING min(asked_at) <= $1
            "#,
        )
        .bind(asked_by)
        .bind(LOCAL_SEQUENCE_START)
        .bind(GATE_POSTED_EVENT_TYPE)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(PersonWaitedOn {
                    user_sub: row.try_get("user_sub")?,
                    waiting: row.try_get("waiting")?,
                    newest_at: row.try_get("newest_at")?,
                    newest_due_at: row.try_get("newest_due_at")?,
                })
            })
            .collect()
    }
}

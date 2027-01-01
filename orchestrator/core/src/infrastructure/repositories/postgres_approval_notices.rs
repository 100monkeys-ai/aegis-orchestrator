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
//!
//! The same people answer three more kinds of request, whoever asked
//! (`ToolApprovalRequest::is_answered_by_approvers`), and each waits for them:
//!
//! - a team's `host-admin` step and the review of a run entering a deploy
//!   environment wait for the approvers alone: the person who asked answers
//!   neither unless they are one of them;
//! - a person's change to a team's secret waits for that person and for the
//!   team's managers, each counted once.
//!
//! A review is answered by an approver who is also one of the environment's
//! reviewers. Those are named in the request's arguments, which are sealed
//! here, so a review is counted for every approver, as the request list shows
//! it to every one of them.
//!
//! A human gate waits for the person who started its run. A run a workload
//! started has no such person: its gate waits for the same approvers as the
//! workload's calls (`ToolApprovalService::answers_workload_gates`).

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::postgres::PgPool;
use sqlx::Row;

use crate::application::approval_notices::{PersonWaitedOn, WaitingApprovals};
use crate::domain::repository::{RepositoryError, GATE_POSTED_EVENT_TYPE, LOCAL_SEQUENCE_START};
use crate::domain::tool_approval::{
    ENVIRONMENT_ENTER_TOOL, SECRET_WARNED_TOOLS, TEAM_HOST_ADMIN_STEP_CONTEXT,
};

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
            WITH gates AS (
                SELECT w.tenant_id, w.initiating_user_sub AS user_sub,
                       w.workload_initiator IS NOT NULL AS of_a_workload,
                       latest.created_at AS asked_at
                FROM workflow_executions w
                CROSS JOIN LATERAL (
                    SELECT e.event_type, e.created_at
                    FROM execution_events e
                    WHERE e.execution_id = w.id AND e.sequence_number < $2
                    ORDER BY e.sequence_number DESC
                    LIMIT 1
                ) latest
                WHERE w.status = 'running'
                  AND latest.event_type = $3
            ), for_approvers AS (
                -- `counted` is the person their own request counts for below.
                SELECT r.tenant_id, r.created_at AS asked_at,
                       CASE WHEN r.workload_initiator IS NULL
                                 AND r.tool_name <> $4
                                 AND r.security_context_name <> $5
                            THEN r.user_sub END AS counted
                FROM tool_approval_requests r
                WHERE r.status = 'pending'
                  AND (r.workload_initiator IS NOT NULL
                       OR r.tool_name = $4
                       OR r.security_context_name = $5
                       OR (left(r.tenant_id, 2) = 't-'
                           AND r.tool_name = ANY($6::TEXT[])))
                UNION ALL
                SELECT tenant_id, asked_at, NULL::TEXT FROM gates WHERE of_a_workload
            ), waiting AS (
                SELECT user_sub, created_at AS asked_at
                FROM tool_approval_requests
                WHERE status = 'pending' AND workload_initiator IS NULL
                  AND tool_name <> $4 AND security_context_name <> $5
                UNION ALL
                SELECT approver.user_sub, a.asked_at
                FROM for_approvers a
                CROSS JOIN LATERAL (
                    SELECT m.user_id AS user_sub
                    FROM teams t
                    JOIN team_memberships m ON m.team_id = t.id
                    WHERE t.tenant_id = a.tenant_id
                      AND m.status = 'active'
                      AND m.role IN ('owner', 'admin')
                    UNION ALL
                    SELECT concat_ws('-',
                        substr(a.tenant_id, 3, 8), substr(a.tenant_id, 11, 4),
                        substr(a.tenant_id, 15, 4), substr(a.tenant_id, 19, 4),
                        substr(a.tenant_id, 23, 12))
                    WHERE a.tenant_id ~ '^u-[0-9A-Fa-f]{32}$'
                ) approver
                WHERE approver.user_sub IS DISTINCT FROM a.counted
                UNION ALL
                SELECT user_sub, asked_at FROM gates
                WHERE NOT of_a_workload AND user_sub IS NOT NULL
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
        .bind(ENVIRONMENT_ENTER_TOOL)
        .bind(TEAM_HOST_ADMIN_STEP_CONTEXT)
        .bind(SECRET_WARNED_TOOLS.map(String::from).to_vec())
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

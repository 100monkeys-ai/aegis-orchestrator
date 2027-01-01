// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The unfinished runs that the workflow engine is asked about, in PostgreSQL
//! ([`crate::application::ended_runs`]), and the cancelled and failed ones
//! whose agents go on ([`crate::application::cancelled_run_agents`]).

use async_trait::async_trait;
use sqlx::postgres::PgPool;
use uuid::Uuid;

use crate::application::cancelled_run_agents::RunsWithAgentsLeft;
use crate::application::ended_runs::UnfinishedRuns;

/// A step that waits asks at least every two minutes while its run lives. A
/// running run that has not moved for five minutes may have ended without a
/// word, whatever it holds (zaru ITEM-2062). A pending one is still starting:
/// the engine does not know it yet, and its start ends it when it fails.
pub const UNFINISHED_SQL: &str = r#"
SELECT DISTINCT r.execution_id
FROM step_room r
JOIN workflow_executions w ON w.id = r.execution_id
WHERE w.status IN ('pending', 'running')
  AND (r.node_id IS NOT NULL
       OR r.last_asked_at < now() - interval '5 minutes')
UNION
SELECT id
FROM workflow_executions
WHERE status = 'running'
  AND last_transition_at < now() - interval '5 minutes'
"#;

/// Read from the unfinished agents, which are few, to their runs. An agent's
/// run is in its stored input alone (AEGIS ADR-005 I9), and is an id only
/// where it has the form of one. A run that completed is not looked at.
pub const ENDED_WITH_AGENTS_SQL: &str = r#"
SELECT DISTINCT w.id
FROM executions e
JOIN workflow_executions w
  ON w.tenant_id = e.tenant_id
 AND w.id = CASE
        WHEN e.input->>'workflow_execution_id'
             ~* '^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$'
        THEN (e.input->>'workflow_execution_id')::uuid
     END
WHERE e.status IN ('pending', 'running')
  AND w.status IN ('cancelled', 'failed', 'timed_out')
  AND ($1::uuid IS NULL OR w.id > $1)
ORDER BY w.id
LIMIT $2
"#;

pub struct PgRunsWithAgentsLeft {
    pool: PgPool,
}

impl PgRunsWithAgentsLeft {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl RunsWithAgentsLeft for PgRunsWithAgentsLeft {
    async fn left(&self, after: Option<Uuid>, limit: usize) -> anyhow::Result<Vec<Uuid>> {
        Ok(sqlx::query_scalar(ENDED_WITH_AGENTS_SQL)
            .bind(after)
            .bind(limit as i64)
            .fetch_all(&self.pool)
            .await?)
    }
}

pub struct PgUnfinishedRuns {
    pool: PgPool,
}

impl PgUnfinishedRuns {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl UnfinishedRuns for PgUnfinishedRuns {
    async fn unfinished(&self) -> anyhow::Result<Vec<Uuid>> {
        Ok(sqlx::query_scalar(UNFINISHED_SQL)
            .fetch_all(&self.pool)
            .await?)
    }
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The unfinished runs that hold room for steps or an edge host, in PostgreSQL
//! ([`crate::application::ended_runs`]).

use async_trait::async_trait;
use sqlx::postgres::PgPool;
use uuid::Uuid;

use crate::application::ended_runs::RunsWithRoom;

/// A step that waits asks at least every two minutes while its run lives. A
/// run on an edge host keeps every other run off it.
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
WHERE edge_id IS NOT NULL
  AND status = 'running'
  AND last_transition_at < now() - interval '5 minutes'
"#;

pub struct PgRunsWithRoom {
    pool: PgPool,
}

impl PgRunsWithRoom {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl RunsWithRoom for PgRunsWithRoom {
    async fn unfinished(&self) -> anyhow::Result<Vec<Uuid>> {
        Ok(sqlx::query_scalar(UNFINISHED_SQL)
            .fetch_all(&self.pool)
            .await?)
    }
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Which runs have ended, by their records in PostgreSQL
//! ([`crate::application::held_runs`]).

use async_trait::async_trait;
use sqlx::postgres::PgPool;
use uuid::Uuid;

use crate::application::held_runs::RunRecords;

pub const ENDED_WORKFLOW_RUNS_SQL: &str = r#"
SELECT id FROM workflow_executions
WHERE id = ANY($1) AND status IN ('completed', 'failed', 'cancelled', 'timed_out')
"#;

pub const ENDED_RUNS_SQL: &str = r#"
SELECT id FROM workflow_executions
WHERE id = ANY($1) AND status IN ('completed', 'failed', 'cancelled', 'timed_out')
UNION
SELECT id FROM executions
WHERE id = ANY($1) AND status IN ('completed', 'failed', 'cancelled')
"#;

pub struct PgRunRecords {
    pool: PgPool,
    sql: &'static str,
}

impl PgRunRecords {
    /// The records of workflow executions alone: an id that names anything
    /// else is never answered as ended.
    pub fn of_workflow_runs(pool: PgPool) -> Self {
        Self {
            pool,
            sql: ENDED_WORKFLOW_RUNS_SQL,
        }
    }

    /// The records of workflow executions and of agent executions.
    pub fn of_every_run(pool: PgPool) -> Self {
        Self {
            pool,
            sql: ENDED_RUNS_SQL,
        }
    }
}

#[async_trait]
impl RunRecords for PgRunRecords {
    async fn ended(&self, runs: &[Uuid]) -> anyhow::Result<Vec<Uuid>> {
        Ok(sqlx::query_scalar(self.sql)
            .bind(runs)
            .fetch_all(&self.pool)
            .await?)
    }
}

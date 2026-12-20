// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `ExecutionEvents`' receipts in PostgreSQL (migration 105):
//! `execution_event_receipts`, one per (execution, sequence), and
//! `container_run_output_receipts`, one per output chunk (AEGIS ADR-170 D2).

use async_trait::async_trait;
use sqlx::postgres::PgPool;
use std::time::Duration;

use crate::domain::execution::ExecutionId;
use crate::domain::execution_event_receipt::{Claim, ExecutionEventReceipts, OutputChunk};
use crate::domain::repository::RepositoryError;

pub struct PostgresExecutionEventReceipts {
    pool: PgPool,
}

impl PostgresExecutionEventReceipts {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn database(what: &str) -> impl Fn(sqlx::Error) -> RepositoryError + '_ {
    move |e| RepositoryError::Database(format!("{what}: {e}"))
}

#[async_trait]
impl ExecutionEventReceipts for PostgresExecutionEventReceipts {
    /// One statement claims: insert the receipt when the sequence is the
    /// first or its predecessor is applied, or take over a claim older than
    /// `stale_after` that was never applied. When it claims nothing, the
    /// receipt's row, or its absence, says why.
    async fn claim(
        &self,
        execution: ExecutionId,
        sequence: i64,
        stale_after: Duration,
    ) -> Result<Claim, RepositoryError> {
        let claimed: Option<(i64,)> = sqlx::query_as(
            "INSERT INTO execution_event_receipts (execution_id, sequence, claimed_at) \
             SELECT $1, $2, now() \
             WHERE $2 = 1 OR EXISTS ( \
               SELECT 1 FROM execution_event_receipts \
               WHERE execution_id = $1 AND sequence = $2 - 1 AND applied_at IS NOT NULL) \
             ON CONFLICT (execution_id, sequence) DO UPDATE SET claimed_at = now() \
             WHERE execution_event_receipts.applied_at IS NULL \
               AND execution_event_receipts.claimed_at <= now() - make_interval(secs => $3) \
             RETURNING sequence",
        )
        .bind(execution.0)
        .bind(sequence)
        .bind(stale_after.as_secs_f64())
        .fetch_optional(&self.pool)
        .await
        .map_err(database("claim an execution event"))?;
        if claimed.is_some() {
            return Ok(Claim::Claimed);
        }
        let receipt: Option<(Option<chrono::DateTime<chrono::Utc>>,)> = sqlx::query_as(
            "SELECT applied_at FROM execution_event_receipts \
             WHERE execution_id = $1 AND sequence = $2",
        )
        .bind(execution.0)
        .bind(sequence)
        .fetch_optional(&self.pool)
        .await
        .map_err(database("read an execution event's receipt"))?;
        Ok(match receipt {
            Some((Some(_),)) => Claim::Applied,
            Some((None,)) => Claim::InFlight,
            None => Claim::Ahead,
        })
    }

    async fn applied(&self, execution: ExecutionId, sequence: i64) -> Result<(), RepositoryError> {
        sqlx::query(
            "UPDATE execution_event_receipts SET applied_at = now() \
             WHERE execution_id = $1 AND sequence = $2",
        )
        .bind(execution.0)
        .bind(sequence)
        .execute(&self.pool)
        .await
        .map_err(database("mark an execution event applied"))?;
        Ok(())
    }

    async fn release(&self, execution: ExecutionId, sequence: i64) -> Result<(), RepositoryError> {
        sqlx::query(
            "DELETE FROM execution_event_receipts \
             WHERE execution_id = $1 AND sequence = $2 AND applied_at IS NULL",
        )
        .bind(execution.0)
        .bind(sequence)
        .execute(&self.pool)
        .await
        .map_err(database("release an execution event"))?;
        Ok(())
    }

    async fn receive_output(
        &self,
        execution: ExecutionId,
        chunk: &OutputChunk,
    ) -> Result<bool, RepositoryError> {
        let received = sqlx::query(
            "INSERT INTO container_run_output_receipts \
               (execution_id, state_name, visit, step_name, attempt, sequence) \
             VALUES ($1, $2, $3, $4, $5, $6) \
             ON CONFLICT DO NOTHING",
        )
        .bind(execution.0)
        .bind(&chunk.state_name)
        .bind(i64::from(chunk.visit))
        .bind(&chunk.step_name)
        .bind(i64::from(chunk.attempt))
        .bind(i64::try_from(chunk.sequence).unwrap_or(i64::MAX))
        .execute(&self.pool)
        .await
        .map_err(database("receive an output chunk"))?;
        Ok(received.rows_affected() == 1)
    }
}

/// An output chunk's receipt: (execution, state, visit, step, attempt,
/// sequence).
type OutputKey = (uuid::Uuid, String, u32, String, u32, u64);

/// The receipts in memory, for a daemon without a database and for tests.
#[derive(Default)]
pub struct InMemoryExecutionEventReceipts {
    /// (execution, sequence) → applied.
    events: std::sync::Mutex<std::collections::HashMap<(uuid::Uuid, i64), bool>>,
    outputs: std::sync::Mutex<std::collections::HashSet<OutputKey>>,
}

#[async_trait]
impl ExecutionEventReceipts for InMemoryExecutionEventReceipts {
    async fn claim(
        &self,
        execution: ExecutionId,
        sequence: i64,
        _stale_after: Duration,
    ) -> Result<Claim, RepositoryError> {
        let mut events = self.events.lock().unwrap();
        match events.get(&(execution.0, sequence)) {
            Some(true) => return Ok(Claim::Applied),
            Some(false) => return Ok(Claim::InFlight),
            None => {}
        }
        if sequence != 1 && events.get(&(execution.0, sequence - 1)) != Some(&true) {
            return Ok(Claim::Ahead);
        }
        events.insert((execution.0, sequence), false);
        Ok(Claim::Claimed)
    }

    async fn applied(&self, execution: ExecutionId, sequence: i64) -> Result<(), RepositoryError> {
        self.events
            .lock()
            .unwrap()
            .insert((execution.0, sequence), true);
        Ok(())
    }

    async fn release(&self, execution: ExecutionId, sequence: i64) -> Result<(), RepositoryError> {
        let mut events = self.events.lock().unwrap();
        if events.get(&(execution.0, sequence)) == Some(&false) {
            events.remove(&(execution.0, sequence));
        }
        Ok(())
    }

    async fn receive_output(
        &self,
        execution: ExecutionId,
        chunk: &OutputChunk,
    ) -> Result<bool, RepositoryError> {
        Ok(self.outputs.lock().unwrap().insert((
            execution.0,
            chunk.state_name.clone(),
            chunk.visit,
            chunk.step_name.clone(),
            chunk.attempt,
            chunk.sequence,
        )))
    }
}

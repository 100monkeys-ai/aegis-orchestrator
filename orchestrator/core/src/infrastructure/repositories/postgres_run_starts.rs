// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Where the starts of runs that are under way are kept (zaru ITEM-2054): in
//! PostgreSQL (migration 138), or in memory on a node without a database.

use crate::domain::repository::RepositoryError;
use crate::domain::run_start::{RunStarts, StartPhase, StartSaid};
use crate::domain::tenant::TenantId;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::postgres::{PgPool, PgRow};
use sqlx::Row;
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use uuid::Uuid;

fn database(error: sqlx::Error) -> RepositoryError {
    RepositoryError::Database(error.to_string())
}

pub struct PostgresRunStarts {
    pool: PgPool,
}

impl PostgresRunStarts {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn said_of(row: &PgRow) -> Result<(Uuid, StartSaid), RepositoryError> {
    let phase: String = row.try_get("phase").map_err(database)?;
    let done: Option<i64> = row.try_get("files_done").map_err(database)?;
    let total: Option<i64> = row.try_get("files_total").map_err(database)?;
    let said = StartSaid {
        phase: StartPhase::parse(&phase).ok_or_else(|| {
            RepositoryError::Serialization(format!("a run's start has the unknown phase '{phase}'"))
        })?,
        since: row.try_get("phase_since").map_err(database)?,
        files: done
            .zip(total)
            .map(|(done, total)| (done as u64, total as u64)),
    };
    Ok((row.try_get("execution_id").map_err(database)?, said))
}

#[async_trait]
impl RunStarts for PostgresRunStarts {
    async fn begin(
        &self,
        tenant_id: &TenantId,
        run: Uuid,
        attempt: Uuid,
        said: &StartSaid,
    ) -> Result<(), RepositoryError> {
        sqlx::query(
            r#"
            INSERT INTO workflow_starts (execution_id, tenant_id, attempt, phase, phase_since)
            VALUES ($1, $2, $3, $4, $5)
            ON CONFLICT (execution_id) DO UPDATE SET
                attempt = EXCLUDED.attempt,
                phase = EXCLUDED.phase,
                phase_since = EXCLUDED.phase_since,
                files_done = NULL,
                files_total = NULL,
                told_at = NOW()
            WHERE workflow_starts.tenant_id = EXCLUDED.tenant_id
            "#,
        )
        .bind(run)
        .bind(tenant_id.as_str())
        .bind(attempt)
        .bind(said.phase.as_str())
        .bind(said.since)
        .execute(&self.pool)
        .await
        .map_err(database)?;
        Ok(())
    }

    async fn tell(
        &self,
        run: Uuid,
        attempt: Uuid,
        said: &StartSaid,
    ) -> Result<bool, RepositoryError> {
        let told = sqlx::query(
            r#"
            UPDATE workflow_starts
            SET phase = $3, phase_since = $4, files_done = $5, files_total = $6, told_at = NOW()
            WHERE execution_id = $1 AND attempt = $2
            "#,
        )
        .bind(run)
        .bind(attempt)
        .bind(said.phase.as_str())
        .bind(said.since)
        .bind(said.files.map(|(done, _)| done as i64))
        .bind(said.files.map(|(_, total)| total as i64))
        .execute(&self.pool)
        .await
        .map_err(database)?;
        Ok(told.rows_affected() == 1)
    }

    async fn end(&self, run: Uuid, attempt: Uuid) -> Result<bool, RepositoryError> {
        let ended =
            sqlx::query("DELETE FROM workflow_starts WHERE execution_id = $1 AND attempt = $2")
                .bind(run)
                .bind(attempt)
                .execute(&self.pool)
                .await
                .map_err(database)?;
        Ok(ended.rows_affected() == 1)
    }

    async fn find(
        &self,
        tenant_id: &TenantId,
        runs: &[Uuid],
    ) -> Result<Vec<(Uuid, StartSaid)>, RepositoryError> {
        sqlx::query(
            r#"
            SELECT execution_id, phase, phase_since, files_done, files_total
            FROM workflow_starts
            WHERE tenant_id = $1 AND execution_id = ANY($2)
            "#,
        )
        .bind(tenant_id.as_str())
        .bind(runs)
        .fetch_all(&self.pool)
        .await
        .map_err(database)?
        .iter()
        .map(said_of)
        .collect()
    }

    async fn take_silent(
        &self,
        before: DateTime<Utc>,
    ) -> Result<Vec<(TenantId, Uuid)>, RepositoryError> {
        let rows = sqlx::query(
            "DELETE FROM workflow_starts WHERE told_at < $1 RETURNING tenant_id, execution_id",
        )
        .bind(before)
        .fetch_all(&self.pool)
        .await
        .map_err(database)?;
        rows.iter()
            .map(|row| {
                let tenant: String = row.try_get("tenant_id").map_err(database)?;
                let tenant = TenantId::from_string(&tenant).map_err(|e| {
                    RepositoryError::Serialization(format!("Invalid tenant_id in database: {e}"))
                })?;
                Ok((tenant, row.try_get("execution_id").map_err(database)?))
            })
            .collect()
    }
}

struct Kept {
    tenant_id: TenantId,
    attempt: Uuid,
    said: StartSaid,
    told_at: DateTime<Utc>,
}

#[derive(Default)]
pub struct InMemoryRunStarts {
    starts: Mutex<HashMap<Uuid, Kept>>,
}

impl InMemoryRunStarts {
    fn starts(&self) -> MutexGuard<'_, HashMap<Uuid, Kept>> {
        self.starts.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl RunStarts for InMemoryRunStarts {
    async fn begin(
        &self,
        tenant_id: &TenantId,
        run: Uuid,
        attempt: Uuid,
        said: &StartSaid,
    ) -> Result<(), RepositoryError> {
        let kept = Kept {
            tenant_id: tenant_id.clone(),
            attempt,
            said: said.clone(),
            told_at: Utc::now(),
        };
        self.starts().insert(run, kept);
        Ok(())
    }

    async fn tell(
        &self,
        run: Uuid,
        attempt: Uuid,
        said: &StartSaid,
    ) -> Result<bool, RepositoryError> {
        let mut starts = self.starts();
        let Some(kept) = starts.get_mut(&run).filter(|kept| kept.attempt == attempt) else {
            return Ok(false);
        };
        kept.said = said.clone();
        kept.told_at = Utc::now();
        Ok(true)
    }

    async fn end(&self, run: Uuid, attempt: Uuid) -> Result<bool, RepositoryError> {
        let mut starts = self.starts();
        let own = starts.get(&run).is_some_and(|kept| kept.attempt == attempt);
        if own {
            starts.remove(&run);
        }
        Ok(own)
    }

    async fn find(
        &self,
        tenant_id: &TenantId,
        runs: &[Uuid],
    ) -> Result<Vec<(Uuid, StartSaid)>, RepositoryError> {
        Ok(self
            .starts()
            .iter()
            .filter(|(run, kept)| kept.tenant_id == *tenant_id && runs.contains(run))
            .map(|(run, kept)| (*run, kept.said.clone()))
            .collect())
    }

    async fn take_silent(
        &self,
        before: DateTime<Utc>,
    ) -> Result<Vec<(TenantId, Uuid)>, RepositoryError> {
        let mut silent = Vec::new();
        self.starts().retain(|run, kept| {
            let alive = kept.told_at >= before;
            if !alive {
                silent.push((kept.tenant_id.clone(), *run));
            }
            alive
        });
        Ok(silent)
    }
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # PostgreSQL stores of runs' holds on repositories and of git steps' locks
//!
//! Production [`RunHoldStore`] over `git_repo_run_holds` (migration 172),
//! `git_repo_bindings` and the records of runs, and [`GitStepLocks`] over
//! `git_step_locks`. A hold is taken, and a refresh begun, under a lock of
//! the binding's row, so the two never pass each other and two nodes never
//! both take one (AEGIS ADR-136, fourth Update of 2026-12-31).

use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::postgres::PgPool;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use crate::domain::git_repo::GitRepoBindingId;
use crate::domain::repository::RepositoryError;
use crate::domain::run_hold::{GitStepLocks, RefreshClaim, RunHold, RunHoldStore, Taken};
use crate::domain::shared_kernel::VolumeId;

/// The run that holds the binding $1 and is not $2: its hold's run is on
/// record and has not ended, or is not on record and took the hold within
/// the last $3 seconds. It is named after its workflow or its agent, and
/// began when its record says, or when it took the hold.
const HOLDER_SQL: &str = r#"
    SELECT h.run_id,
           COALESCE(wf.name, a.name) AS name,
           COALESCE(w.started_at, e.started_at, h.held_at) AS began
    FROM git_repo_run_holds h
    LEFT JOIN executions e ON e.id = h.run_id
    LEFT JOIN workflow_executions w ON w.id = h.run_id
    LEFT JOIN workflows wf ON wf.id = w.workflow_id
    LEFT JOIN agents a ON a.id = e.agent_id
    WHERE h.binding_id = $1
      AND h.run_id IS DISTINCT FROM $2
      AND CASE
          WHEN e.id IS NULL AND w.id IS NULL
              THEN h.held_at > now() - make_interval(secs => $3)
          ELSE COALESCE(w.status, e.status)
              NOT IN ('completed', 'failed', 'cancelled', 'timed_out')
      END
    ORDER BY h.held_at
    LIMIT 1
"#;

fn db(error: sqlx::Error) -> RepositoryError {
    RepositoryError::Database(error.to_string())
}

async fn holder_in<'e, E>(
    executor: E,
    binding: Uuid,
    except: Option<Uuid>,
    unrecorded: Duration,
) -> Result<Option<RunHold>, RepositoryError>
where
    E: sqlx::Executor<'e, Database = Postgres>,
{
    let row: Option<(Uuid, Option<String>, DateTime<Utc>)> = sqlx::query_as(HOLDER_SQL)
        .bind(binding)
        .bind(except)
        .bind(unrecorded.as_secs_f64())
        .fetch_optional(executor)
        .await
        .map_err(db)?;
    Ok(row.map(|(run, name, began)| RunHold { run, name, began }))
}

/// The binding's status, its row locked until the transaction ends: against
/// another taking, the start of a refresh, and a removal.
async fn locked_status(
    tx: &mut Transaction<'_, Postgres>,
    binding: Uuid,
) -> Result<Option<String>, RepositoryError> {
    sqlx::query_scalar("SELECT status FROM git_repo_bindings WHERE id = $1 FOR NO KEY UPDATE")
        .bind(binding)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db)
}

pub struct PostgresRunHoldStore {
    pool: PgPool,
    /// How long a hold counts whose run is not on record.
    unrecorded: Duration,
}

impl PostgresRunHoldStore {
    pub fn new(pool: PgPool, unrecorded: Duration) -> Self {
        Self { pool, unrecorded }
    }
}

#[async_trait]
impl RunHoldStore for PostgresRunHoldStore {
    async fn take(&self, binding: &GitRepoBindingId, run: Uuid) -> Result<Taken, RepositoryError> {
        // An early return drops the transaction, which rolls it back.
        let mut tx = self.pool.begin().await.map_err(db)?;
        let Some(status) = locked_status(&mut tx, binding.0).await? else {
            return Ok(Taken::Gone);
        };
        if let Some(hold) = holder_in(&mut *tx, binding.0, Some(run), self.unrecorded).await? {
            return Ok(Taken::ByAnother(hold));
        }
        let renewed: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM git_repo_run_holds \
             WHERE binding_id = $1 AND run_id = $2)",
        )
        .bind(binding.0)
        .bind(run)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        if !renewed && matches!(status.as_str(), "Cloning" | "Refreshing") {
            return Ok(Taken::Busy(status.to_lowercase()));
        }
        // What is left of other runs holds nothing: each has ended or lapsed.
        sqlx::query("DELETE FROM git_repo_run_holds WHERE binding_id = $1 AND run_id <> $2")
            .bind(binding.0)
            .bind(run)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        sqlx::query(
            "INSERT INTO git_repo_run_holds (binding_id, run_id) VALUES ($1, $2) \
             ON CONFLICT (binding_id, run_id) DO UPDATE SET held_at = now()",
        )
        .bind(binding.0)
        .bind(run)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(if renewed { Taken::Renewed } else { Taken::New })
    }

    async fn holder(
        &self,
        binding: &GitRepoBindingId,
        except: Option<Uuid>,
    ) -> Result<Option<RunHold>, RepositoryError> {
        holder_in(&self.pool, binding.0, except, self.unrecorded).await
    }

    async fn release_run(&self, run: Uuid) -> Result<u64, RepositoryError> {
        let released = sqlx::query("DELETE FROM git_repo_run_holds WHERE run_id = $1")
            .bind(run)
            .execute(&self.pool)
            .await
            .map_err(db)?;
        Ok(released.rows_affected())
    }

    async fn release(
        &self,
        run: Uuid,
        bindings: &[GitRepoBindingId],
    ) -> Result<(), RepositoryError> {
        let bindings: Vec<Uuid> = bindings.iter().map(|id| id.0).collect();
        sqlx::query("DELETE FROM git_repo_run_holds WHERE run_id = $1 AND binding_id = ANY($2)")
            .bind(run)
            .bind(&bindings)
            .execute(&self.pool)
            .await
            .map_err(db)?;
        Ok(())
    }

    async fn begin_refresh(
        &self,
        binding: &GitRepoBindingId,
        retried: bool,
    ) -> Result<RefreshClaim, RepositoryError> {
        // An early return drops the transaction, which rolls it back.
        let mut tx = self.pool.begin().await.map_err(db)?;
        let Some(status) = locked_status(&mut tx, binding.0).await? else {
            return Ok(RefreshClaim::Gone);
        };
        let going = if retried {
            status != "Refreshing"
        } else {
            matches!(status.as_str(), "Cloning" | "Refreshing")
        };
        if going {
            return Ok(RefreshClaim::Going);
        }
        if let Some(hold) = holder_in(&mut *tx, binding.0, None, self.unrecorded).await? {
            return Ok(RefreshClaim::ByRun(hold));
        }
        if !retried {
            sqlx::query(
                "UPDATE git_repo_bindings \
                 SET status = 'Refreshing', status_error = NULL, updated_at = now() \
                 WHERE id = $1",
            )
            .bind(binding.0)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        }
        tx.commit().await.map_err(db)?;
        Ok(RefreshClaim::Begun)
    }
}

pub struct PostgresGitStepLocks {
    pool: PgPool,
}

impl PostgresGitStepLocks {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl GitStepLocks for PostgresGitStepLocks {
    async fn take(
        &self,
        volume: VolumeId,
        holder: Uuid,
        lapse: Duration,
    ) -> Result<bool, RepositoryError> {
        // One statement, judged by the database's clock: a row is taken over
        // only once it has lapsed.
        let taken: Option<Uuid> = sqlx::query_scalar(
            "INSERT INTO git_step_locks (volume_id, holder, lapses_at) \
             VALUES ($1, $2, now() + make_interval(secs => $3)) \
             ON CONFLICT (volume_id) DO UPDATE \
             SET holder = EXCLUDED.holder, taken_at = now(), lapses_at = EXCLUDED.lapses_at \
             WHERE git_step_locks.lapses_at < now() \
             RETURNING holder",
        )
        .bind(volume.0)
        .bind(holder)
        .bind(lapse.as_secs_f64())
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        Ok(taken.is_some())
    }

    async fn release(&self, volume: VolumeId, holder: Uuid) -> Result<(), RepositoryError> {
        sqlx::query("DELETE FROM git_step_locks WHERE volume_id = $1 AND holder = $2")
            .bind(volume.0)
            .bind(holder)
            .execute(&self.pool)
            .await
            .map_err(db)?;
        Ok(())
    }
}

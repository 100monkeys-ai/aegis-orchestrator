// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The work that mounts a volume, in PostgreSQL (AEGIS ADR-032, Update of
//! 2026-12-23; table `volume_mounts`). Every time is the database's own.

use crate::domain::execution::ExecutionId;
use crate::domain::repository::RepositoryError;
use crate::domain::volume::{TenantId, VolumeId};
use crate::domain::volume_mount::{
    DeleteStart, MountKind, MountRefused, MountingWork, RecordedMount, VolumeHeld, VolumeHolder,
    VolumeMountRepository, MOUNT_GRACE,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::postgres::{PgConnection, PgPool, PgRow};
use sqlx::Row;
use uuid::Uuid;

/// Each mount with the work it names: an execution, a run or a harness child.
const MOUNTS_AND_WORK: &str = "volume_mounts m \
     LEFT JOIN executions e ON e.id = m.execution_id \
     LEFT JOIN workflow_executions w ON w.id = m.execution_id \
     LEFT JOIN harness_executions h ON h.id = m.execution_id";

/// Whether a row of [`MOUNTS_AND_WORK`] counts: its time has not passed and
/// its work has not ended. Work with no limit that is on no record has ended:
/// a run is recorded before its first step starts.
const COUNTS: &str = "(m.counts_until IS NULL OR m.counts_until > now()) \
     AND NOT COALESCE(e.status IN ('completed', 'failed', 'cancelled'), false) \
     AND NOT COALESCE(w.status IN ('completed', 'failed', 'cancelled', 'timed_out'), false) \
     AND NOT COALESCE(h.state <> 'running', false) \
     AND NOT (m.counts_until IS NULL AND e.id IS NULL AND w.id IS NULL AND h.id IS NULL)";

pub struct PgVolumeMountRepository {
    pool: PgPool,
}

impl PgVolumeMountRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn database(e: sqlx::Error) -> RepositoryError {
    RepositoryError::Database(e.to_string())
}

fn recorded(rows: Vec<PgRow>) -> Result<Vec<RecordedMount>, RepositoryError> {
    rows.into_iter()
        .map(|row| {
            Ok(RecordedMount {
                id: row.try_get("id").map_err(database)?,
                volume_id: VolumeId(row.try_get("volume_id").map_err(database)?),
            })
        })
        .collect()
}

fn holder(row: PgRow) -> Result<VolumeHolder, RepositoryError> {
    let kind: String = row.try_get("kind").map_err(database)?;
    let tenant: Option<String> = row.try_get("tenant_id").map_err(database)?;
    let mounted_at: DateTime<Utc> = row.try_get("mounted_at").map_err(database)?;
    Ok(VolumeHolder {
        execution_id: ExecutionId(row.try_get("execution_id").map_err(database)?),
        kind: MountKind::from_name(&kind).ok_or_else(|| {
            RepositoryError::Serialization(format!("'{kind}' is no kind of mount"))
        })?,
        mounted_at,
        tenant_id: tenant.and_then(|slug| TenantId::from_string(&slug).ok()),
    })
}

/// The work whose mounts of `volume_id` count, if any does.
///
/// Every statement that takes a volume into deletion asks this first, in its
/// own transaction, which has locked the volume's row against
/// [`VolumeMountRepository::record`]'s `FOR SHARE`.
pub(super) async fn work_holding(
    conn: &mut PgConnection,
    volume_id: VolumeId,
) -> Result<Option<VolumeHeld>, RepositoryError> {
    let holders = sqlx::query(&format!(
        "SELECT m.execution_id, m.kind, m.mounted_at, \
                COALESCE(e.tenant_id, w.tenant_id, h.tenant_id) AS tenant_id \
         FROM {MOUNTS_AND_WORK} WHERE m.volume_id = $1 AND {COUNTS} \
         ORDER BY m.mounted_at, m.id"
    ))
    .bind(volume_id.0)
    .fetch_all(conn)
    .await
    .map_err(database)?
    .into_iter()
    .map(holder)
    .collect::<Result<Vec<_>, _>>()?;
    Ok((!holders.is_empty()).then_some(VolumeHeld { volume_id, holders }))
}

#[async_trait]
impl VolumeMountRepository for PgVolumeMountRepository {
    async fn record(
        &self,
        work: MountingWork,
        volumes: &[VolumeId],
    ) -> Result<Vec<RecordedMount>, MountRefused> {
        let mut ids: Vec<Uuid> = volumes.iter().map(|volume| volume.0).collect();
        ids.sort_unstable();
        ids.dedup();
        let counted_seconds = work
            .time_limit
            .map(|limit| limit.saturating_add(MOUNT_GRACE).as_secs() as f64);

        let mut tx = self.pool.begin().await.map_err(database)?;
        // A delete of one of them holds its row until it has counted the
        // mounts, so this waits for it and reads what it wrote.
        let found: Vec<(Uuid, String)> = sqlx::query_as(
            "SELECT id, status #>> '{}' FROM volumes WHERE id = ANY($1) ORDER BY id FOR SHARE",
        )
        .bind(&ids)
        .fetch_all(&mut *tx)
        .await
        .map_err(database)?;
        let mut mounts = Vec::with_capacity(ids.len());
        for id in ids {
            let volume_id = VolumeId(id);
            match found.iter().find(|(found_id, _)| *found_id == id) {
                None => return Err(MountRefused::Unknown(volume_id)),
                Some((_, status)) if status == "deleting" || status == "deleted" => {
                    return Err(MountRefused::BeingDeleted(volume_id));
                }
                Some(_) => {}
            }
            let mount = RecordedMount {
                id: Uuid::new_v4(),
                volume_id,
            };
            sqlx::query(
                "INSERT INTO volume_mounts (id, volume_id, execution_id, kind, counts_until) \
                 VALUES ($1, $2, $3, $4, now() + make_interval(secs => $5::double precision))",
            )
            .bind(mount.id)
            .bind(id)
            .bind(work.execution_id.0)
            .bind(work.kind.as_str())
            .bind(counted_seconds)
            .execute(&mut *tx)
            .await
            .map_err(database)?;
            mounts.push(mount);
        }
        tx.commit().await.map_err(database)?;
        Ok(mounts)
    }

    async fn remove(&self, ids: &[Uuid]) -> Result<Vec<RecordedMount>, RepositoryError> {
        let rows =
            sqlx::query("DELETE FROM volume_mounts WHERE id = ANY($1) RETURNING id, volume_id")
                .bind(ids)
                .fetch_all(&self.pool)
                .await
                .map_err(database)?;
        recorded(rows)
    }

    async fn remove_of_work(
        &self,
        execution_id: ExecutionId,
        kind: MountKind,
    ) -> Result<Vec<RecordedMount>, RepositoryError> {
        let rows = sqlx::query(
            "DELETE FROM volume_mounts WHERE execution_id = $1 AND kind = $2 \
             RETURNING id, volume_id",
        )
        .bind(execution_id.0)
        .bind(kind.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(database)?;
        recorded(rows)
    }

    async fn held(&self, volume_id: VolumeId) -> Result<Option<VolumeHeld>, RepositoryError> {
        let mut conn = self.pool.acquire().await.map_err(database)?;
        work_holding(&mut conn, volume_id).await
    }

    async fn start_delete(&self, volume_id: VolumeId) -> Result<DeleteStart, RepositoryError> {
        // An early return drops the transaction, which rolls it back.
        let mut tx = self.pool.begin().await.map_err(database)?;
        let status: Option<(String,)> =
            sqlx::query_as("SELECT status #>> '{}' FROM volumes WHERE id = $1 FOR UPDATE")
                .bind(volume_id.0)
                .fetch_optional(&mut *tx)
                .await
                .map_err(database)?;
        match status {
            None => return Ok(DeleteStart::Gone),
            Some((status,)) if status == "deleting" || status == "deleted" => {
                return Ok(DeleteStart::Gone);
            }
            Some(_) => {}
        }
        if let Some(held) = work_holding(&mut tx, volume_id).await? {
            return Ok(DeleteStart::Held(held));
        }
        sqlx::query("UPDATE volumes SET status = '\"deleting\"'::jsonb WHERE id = $1")
            .bind(volume_id.0)
            .execute(&mut *tx)
            .await
            .map_err(database)?;
        tx.commit().await.map_err(database)?;
        Ok(DeleteStart::Started)
    }

    async fn sweep(&self) -> Result<Vec<RecordedMount>, RepositoryError> {
        let rows = sqlx::query(&format!(
            "DELETE FROM volume_mounts WHERE id IN \
             (SELECT m.id FROM {MOUNTS_AND_WORK} WHERE NOT ({COUNTS})) \
             RETURNING id, volume_id"
        ))
        .fetch_all(&self.pool)
        .await
        .map_err(database)?;
        recorded(rows)
    }
}

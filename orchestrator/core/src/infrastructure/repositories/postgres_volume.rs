// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # PostgreSQL Volume Repository — ADR-025/032
//!
//! Production `VolumeRepository` implementation backed by the `volumes` table
//! in PostgreSQL via `sqlx`. Handles `StorageClass` serialisation, TTL
//! persistence for ephemeral volumes, and VolumeEvent reconstruction.
//!
//! PostgreSQL-backed `VolumeRepository` used when persistence is enabled.
//!
//! See ADR-025 (PostgreSQL Schema), ADR-032 (Unified Storage via SeaweedFS).

use crate::domain::repository::{RepositoryError, UnfinishedDeletes, VolumeRepository};
use crate::domain::volume::{
    StorageClass, TenantId, Volume, VolumeBackend, VolumeId, VolumeOwnership, VolumeStatus,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::postgres::PgPool;
use sqlx::Row;

pub struct PostgresVolumeRepository {
    pool: PgPool,
}

impl PostgresVolumeRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl VolumeRepository for PostgresVolumeRepository {
    async fn save(&self, volume: &Volume) -> Result<(), RepositoryError> {
        // Serialize complex types to JSONB
        let storage_class_json = serde_json::to_value(&volume.storage_class)
            .map_err(|e| RepositoryError::Serialization(e.to_string()))?;

        let backend_json = serde_json::to_value(&volume.backend)
            .map_err(|e| RepositoryError::Serialization(e.to_string()))?;

        let status_json = serde_json::to_value(volume.status)
            .map_err(|e| RepositoryError::Serialization(e.to_string()))?;

        let ownership_json = serde_json::to_value(&volume.ownership)
            .map_err(|e| RepositoryError::Serialization(e.to_string()))?;

        let owner_user_id = match &volume.ownership {
            VolumeOwnership::Persistent { owner } => Some(owner.as_str()),
            _ => None,
        };

        let saved = sqlx::query(
            r#"
            INSERT INTO volumes (
                id, name, tenant_id, storage_class, backend,
                size_limit_bytes, status, ownership,
                created_at, attached_at, detached_at, expires_at,
                owner_user_id, host_node_id
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
            ON CONFLICT (id) DO UPDATE SET
                name = EXCLUDED.name,
                storage_class = EXCLUDED.storage_class,
                backend = EXCLUDED.backend,
                size_limit_bytes = EXCLUDED.size_limit_bytes,
                status = EXCLUDED.status,
                ownership = EXCLUDED.ownership,
                attached_at = EXCLUDED.attached_at,
                detached_at = EXCLUDED.detached_at,
                expires_at = EXCLUDED.expires_at,
                owner_user_id = EXCLUDED.owner_user_id,
                host_node_id = EXCLUDED.host_node_id
            WHERE volumes.tenant_id = EXCLUDED.tenant_id
              -- `VolumeStatus::may_be_saved_as`
              AND (volumes.status #>> '{}' NOT IN ('deleting', 'deleted')
                   OR EXCLUDED.status #>> '{}' = 'deleted'
                   OR EXCLUDED.status = volumes.status)
            -- Note: name and tenant_id are NOT unique - multiple executions can use same logical name
            -- remote_path is unique and includes volume_id, ensuring true isolation
            "#
        )
        .bind(volume.id.0)
        .bind(&volume.name)
        .bind(volume.tenant_id.as_str())
        .bind(storage_class_json)
        .bind(backend_json)
        .bind(volume.size_limit_bytes as i64)
        .bind(status_json)
        .bind(ownership_json)
        .bind(volume.created_at)
        .bind(volume.attached_at)
        .bind(volume.detached_at)
        .bind(volume.expires_at)
        .bind(owner_user_id)
        .bind(volume.host_node_id.map(|n| n.0))
        .execute(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(format!("Failed to save volume: {e}")))?;
        // Only the saving tenant's own row is updated (ADR-056;
        // aegis-architecture ITEM-476), and a deletion only moves on.
        if saved.rows_affected() == 0 {
            let own: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM volumes WHERE id = $1 AND tenant_id = $2)",
            )
            .bind(volume.id.0)
            .bind(volume.tenant_id.as_str())
            .fetch_one(&self.pool)
            .await
            .map_err(|e| RepositoryError::Database(e.to_string()))?;
            if own {
                return Err(RepositoryError::NotFound(format!(
                    "volume {} is being deleted or is deleted; nothing was saved",
                    volume.id
                )));
            }
            return Err(RepositoryError::NotFound(format!(
                "volume {} is not tenant {}'s; nothing was saved",
                volume.id,
                volume.tenant_id.as_str()
            )));
        }

        Ok(())
    }

    async fn find_by_id(&self, id: VolumeId) -> Result<Option<Volume>, RepositoryError> {
        let row = sqlx::query(
            r#"
            SELECT 
                id, name, tenant_id, storage_class, backend,
                size_limit_bytes, status, ownership,
                created_at, attached_at, detached_at, expires_at
            FROM volumes
            WHERE id = $1
            "#,
        )
        .bind(id.0)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;

        if let Some(row) = row {
            let volume = parse_volume_row(row)?;
            Ok(Some(volume))
        } else {
            Ok(None)
        }
    }

    async fn find_by_tenant(&self, tenant_id: TenantId) -> Result<Vec<Volume>, RepositoryError> {
        let rows = sqlx::query(
            r#"
            SELECT 
                id, name, tenant_id, storage_class, backend,
                size_limit_bytes, status, ownership,
                created_at, attached_at, detached_at, expires_at
            FROM volumes
            WHERE tenant_id = $1
            ORDER BY created_at DESC
            "#,
        )
        .bind(tenant_id.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;

        let mut volumes = Vec::new();
        for row in rows {
            volumes.push(parse_volume_row(row)?);
        }
        Ok(volumes)
    }

    async fn find_expired(&self) -> Result<Vec<Volume>, RepositoryError> {
        let now = Utc::now();
        let rows = sqlx::query(
            r#"
            SELECT 
                id, name, tenant_id, storage_class, backend,
                size_limit_bytes, status, ownership,
                created_at, attached_at, detached_at, expires_at
            FROM volumes
            WHERE expires_at IS NOT NULL AND expires_at < $1
              AND status #>> '{}' NOT IN ('deleted', 'deleting')
              -- A run's volume does not expire while its run is on record and
              -- has not ended (aegis-architecture ITEM-652): between two steps
              -- nothing mounts it, and a run may wait longer than any TTL.
              -- The statuses are those `postgres_volume_mount` and
              -- `postgres_run_hold` read a run's end from. An owner that is
              -- no UUID names no run, and is not cast.
              AND NOT EXISTS (
                  SELECT 1 FROM workflow_executions w
                  WHERE w.id = CASE
                          WHEN volumes.ownership ->> 'workflow_execution_id'
                               ~ '^[0-9a-fA-F]{8}-([0-9a-fA-F]{4}-){3}[0-9a-fA-F]{12}$'
                          THEN (volumes.ownership ->> 'workflow_execution_id')::uuid END
                    AND w.status NOT IN ('completed', 'failed', 'cancelled', 'timed_out'))
            ORDER BY expires_at ASC
            "#,
        )
        .bind(now)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;

        Ok(readable_volumes(rows))
    }

    async fn find_owned_by_people(&self) -> Result<Vec<Volume>, RepositoryError> {
        let rows = sqlx::query(
            r#"
            SELECT
                id, name, tenant_id, storage_class, backend,
                size_limit_bytes, status, ownership,
                created_at, attached_at, detached_at, expires_at
            FROM volumes
            WHERE owner_user_id IS NOT NULL
              AND status #>> '{}' NOT IN ('deleted', 'deleting', 'failed')
            ORDER BY created_at ASC
            "#,
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;

        rows.into_iter().map(parse_volume_row).collect()
    }

    async fn find_deleting(&self, limit: i64) -> Result<Vec<Volume>, RepositoryError> {
        // In no fixed order, so that deletes the storage keeps refusing do not
        // hold up the ones behind them. `@>` is what the status index serves.
        let rows = sqlx::query(
            r#"
            SELECT
                id, name, tenant_id, storage_class, backend,
                size_limit_bytes, status, ownership,
                created_at, attached_at, detached_at, expires_at
            FROM volumes
            WHERE status @> '"deleting"'::jsonb
            ORDER BY random()
            LIMIT $1
            "#,
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;

        Ok(readable_volumes(rows))
    }

    async fn unfinished_deletes(&self) -> Result<UnfinishedDeletes, RepositoryError> {
        // The table's trigger keeps `deleting_since` (migration
        // `volume_deleting_since`). GREATEST leaves out the NULL of no row.
        let (count, oldest_secs): (i64, f64) = sqlx::query_as(
            r#"
            SELECT
                COUNT(*),
                GREATEST(EXTRACT(EPOCH FROM now() - MIN(deleting_since)), 0)::float8
            FROM volumes
            WHERE status @> '"deleting"'::jsonb
            "#,
        )
        .fetch_one(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;

        Ok(UnfinishedDeletes {
            count: count as u64,
            oldest: std::time::Duration::from_secs_f64(oldest_secs),
        })
    }

    async fn find_by_ownership(
        &self,
        ownership: &VolumeOwnership,
    ) -> Result<Vec<Volume>, RepositoryError> {
        // Convert ownership to JSON for comparison
        let ownership_json = serde_json::to_value(ownership)
            .map_err(|e| RepositoryError::Serialization(e.to_string()))?;

        let rows = sqlx::query(
            r#"
            SELECT 
                id, name, tenant_id, storage_class, backend,
                size_limit_bytes, status, ownership,
                created_at, attached_at, detached_at, expires_at
            FROM volumes
            WHERE ownership @> $1
              AND status #>> '{}' NOT IN ('deleted', 'deleting', 'failed')
            ORDER BY created_at DESC
            "#,
        )
        .bind(ownership_json)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;

        let mut volumes = Vec::new();
        for row in rows {
            volumes.push(parse_volume_row(row)?);
        }
        Ok(volumes)
    }

    async fn delete(&self, id: VolumeId) -> Result<(), RepositoryError> {
        let result = sqlx::query(
            r#"
            DELETE FROM volumes
            WHERE id = $1
            "#,
        )
        .bind(id.0)
        .execute(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;

        if result.rows_affected() == 0 {
            return Err(RepositoryError::NotFound(format!(
                "Volume {} not found",
                id
            )));
        }

        Ok(())
    }

    async fn find_by_owner(
        &self,
        tenant_id: &TenantId,
        owner_user_id: &str,
    ) -> Result<Vec<Volume>, RepositoryError> {
        // A volume in deletion or deleted is never user-visible (ADR-079).
        let rows = sqlx::query(
            r#"
            SELECT
                id, name, tenant_id, storage_class, backend,
                size_limit_bytes, status, ownership,
                created_at, attached_at, detached_at, expires_at
            FROM volumes
            WHERE tenant_id = $1
              AND owner_user_id = $2
              AND status #>> '{}' NOT IN ('deleted', 'deleting')
            ORDER BY created_at DESC
            "#,
        )
        .bind(tenant_id.as_str())
        .bind(owner_user_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;

        let mut volumes = Vec::new();
        for row in rows {
            volumes.push(parse_volume_row(row)?);
        }
        Ok(volumes)
    }

    async fn count_by_owner(
        &self,
        tenant_id: &TenantId,
        owner_user_id: &str,
    ) -> Result<u32, RepositoryError> {
        let row = sqlx::query(
            r#"
            SELECT COUNT(*)::BIGINT AS cnt
            FROM volumes
            WHERE tenant_id = $1
              AND owner_user_id = $2
              -- `Volume::counts_against_quota`
              AND storage_class ->> 'type' IS DISTINCT FROM 'ephemeral'
              AND status #>> '{}' NOT IN ('deleted', 'deleting')
            "#,
        )
        .bind(tenant_id.as_str())
        .bind(owner_user_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;

        let count: i64 = row.get("cnt");
        Ok(count as u32)
    }

    async fn sum_allocated_size_by_owner(
        &self,
        tenant_id: &TenantId,
        owner_user_id: &str,
    ) -> Result<u64, RepositoryError> {
        let row = sqlx::query(
            r#"
            SELECT COALESCE(SUM(size_limit_bytes), 0)::BIGINT AS total
            FROM volumes
            WHERE tenant_id = $1
              AND owner_user_id = $2
              -- `Volume::counts_against_quota`
              AND storage_class ->> 'type' IS DISTINCT FROM 'ephemeral'
              AND status #>> '{}' NOT IN ('deleted', 'deleting')
            "#,
        )
        .bind(tenant_id.as_str())
        .bind(owner_user_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;

        let total: i64 = row.get("total");
        Ok(total as u64)
    }
}

/// The volumes of `rows` for a clean-up pass: a row that cannot be read is
/// logged and left out, so that the pass reaches the others.
fn readable_volumes(rows: Vec<sqlx::postgres::PgRow>) -> Vec<Volume> {
    rows.into_iter()
        .filter_map(|row| {
            let id: uuid::Uuid = row.get("id");
            parse_volume_row(row)
                .inspect_err(|e| {
                    tracing::error!(volume_id = %id, error = %e, "a volume's row cannot be read");
                })
                .ok()
        })
        .collect()
}

/// Parse a volume from a database row
pub(super) fn parse_volume_row(row: sqlx::postgres::PgRow) -> Result<Volume, RepositoryError> {
    let id: uuid::Uuid = row.get("id");
    let name: String = row.get("name");
    let tenant_id: String = row.get("tenant_id");
    let storage_class: serde_json::Value = row.get("storage_class");
    let backend: serde_json::Value = row.get("backend");
    let size_limit_bytes: i64 = row.get("size_limit_bytes");
    let status: serde_json::Value = row.get("status");
    let ownership: serde_json::Value = row.get("ownership");
    let created_at: DateTime<Utc> = row.get("created_at");
    let attached_at: Option<DateTime<Utc>> = row.get("attached_at");
    let detached_at: Option<DateTime<Utc>> = row.get("detached_at");
    let expires_at: Option<DateTime<Utc>> = row.get("expires_at");

    let storage_class: StorageClass = serde_json::from_value(storage_class).map_err(|e| {
        RepositoryError::Serialization(format!("Failed to deserialize storage_class: {e}"))
    })?;

    let backend: VolumeBackend = serde_json::from_value(backend).map_err(|e| {
        RepositoryError::Serialization(format!("Failed to deserialize backend: {e}"))
    })?;

    let status: VolumeStatus = serde_json::from_value(status).map_err(|e| {
        RepositoryError::Serialization(format!("Failed to deserialize status: {e}"))
    })?;

    let ownership: VolumeOwnership = serde_json::from_value(ownership).map_err(|e| {
        RepositoryError::Serialization(format!("Failed to deserialize ownership: {e}"))
    })?;

    // host_node_id is nullable; read if available, otherwise None
    let host_node_id: Option<uuid::Uuid> = row.try_get("host_node_id").ok().flatten();

    Ok(Volume {
        id: VolumeId(id),
        name,
        tenant_id: TenantId::from_string(&tenant_id)
            .map_err(|e| RepositoryError::Serialization(e.to_string()))?,
        storage_class,
        backend,
        size_limit_bytes: size_limit_bytes as u64,
        status,
        ownership,
        created_at,
        attached_at,
        detached_at,
        expires_at,
        host_node_id: host_node_id.map(crate::domain::cluster::NodeId),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::execution::ExecutionId;
    use crate::infrastructure::repositories::test_db::TestDb;

    #[tokio::test]
    async fn test_save_and_load_volume_with_local_tenant() {
        let Some(db) = TestDb::migrated().await else {
            return;
        };
        let pool = db.pool.clone();

        let repository = PostgresVolumeRepository::new(pool);
        let execution_id = ExecutionId::new();
        let now = Utc::now();
        let volume = Volume {
            id: VolumeId::new(),
            name: "workspace".to_string(),
            tenant_id: TenantId::default(),
            storage_class: StorageClass::ephemeral_hours(1),
            backend: VolumeBackend::HostPath {
                path: "/aegis/volumes/local/workspace".into(),
            },
            size_limit_bytes: 1024 * 1024,
            status: VolumeStatus::Available,
            ownership: VolumeOwnership::Execution { execution_id },
            created_at: now,
            attached_at: None,
            detached_at: None,
            expires_at: Some(now + chrono::Duration::hours(1)),
            host_node_id: None,
        };

        repository
            .save(&volume)
            .await
            .expect("Failed to save volume");

        let loaded = repository
            .find_by_id(volume.id)
            .await
            .expect("Failed to load volume")
            .expect("Saved volume not found");

        assert_eq!(loaded.id, volume.id);
        assert_eq!(loaded.name, volume.name);
        assert_eq!(loaded.tenant_id, TenantId::default());
        assert_eq!(loaded.backend, volume.backend);
        assert_eq!(loaded.ownership, volume.ownership);
        db.drop().await;
    }

    #[tokio::test]
    async fn save_persistent_volume_populates_owner_user_id() {
        let Some(db) = TestDb::migrated().await else {
            return;
        };
        let pool = db.pool.clone();

        let repository = PostgresVolumeRepository::new(pool.clone());
        let now = Utc::now();
        let volume = Volume {
            id: VolumeId::new(),
            name: "persistent-vol".to_string(),
            tenant_id: TenantId::default(),
            storage_class: StorageClass::persistent(),
            backend: VolumeBackend::HostPath {
                path: "/aegis/volumes/local/persistent-vol".into(),
            },
            size_limit_bytes: 1024 * 1024,
            status: VolumeStatus::Available,
            ownership: VolumeOwnership::Persistent {
                owner: "user-123".to_string(),
            },
            created_at: now,
            attached_at: None,
            detached_at: None,
            expires_at: None,
            host_node_id: None,
        };

        repository
            .save(&volume)
            .await
            .expect("Failed to save persistent volume");

        let row = sqlx::query("SELECT owner_user_id FROM volumes WHERE id = $1")
            .bind(volume.id.0)
            .fetch_one(&pool)
            .await
            .expect("Failed to query owner_user_id");

        let owner_user_id: Option<String> = row.get("owner_user_id");
        assert_eq!(
            owner_user_id.as_deref(),
            Some("user-123"),
            "Persistent volume must have owner_user_id populated"
        );

        let ids = |volumes: Vec<Volume>| volumes.into_iter().map(|v| v.id).collect::<Vec<_>>();
        let found = repository.find_owned_by_people().await.unwrap();
        assert!(ids(found).contains(&volume.id));
        let deleting = Volume {
            status: VolumeStatus::Deleting,
            ..volume.clone()
        };
        repository.save(&deleting).await.unwrap();
        let found = repository.find_owned_by_people().await.unwrap();
        assert!(!ids(found).contains(&volume.id), "it is being deleted");
        db.drop().await;
    }

    /// A person's volume `name`, `Available`, as it is before it is stored.
    fn persons_volume(name: &str) -> Volume {
        let mut volume = Volume::new(
            name.to_string(),
            TenantId::default(),
            StorageClass::persistent(),
            VolumeBackend::HostPath {
                path: format!("/aegis/volumes/local/{name}").into(),
            },
            1024 * 1024,
            VolumeOwnership::persistent("user-372"),
        )
        .unwrap();
        volume.mark_available().unwrap();
        volume
    }

    /// `VolumeStatus::may_be_saved_as`, held by the store: a save that would
    /// not move the status on is an error with a sentence of its own.
    #[tokio::test]
    async fn the_status_of_a_volume_in_deletion_only_moves_on() {
        let Some(db) = TestDb::migrated().await else {
            return;
        };
        let repository = PostgresVolumeRepository::new(db.pool.clone());
        let available = persons_volume("first");
        repository.save(&available).await.unwrap();

        let mut other = db.pool.begin().await.unwrap();
        sqlx::query("UPDATE volumes SET status = '\"deleting\"'::jsonb WHERE id = $1")
            .bind(available.id.0)
            .execute(&mut *other)
            .await
            .unwrap();
        other.commit().await.unwrap();
        let refused = repository.save(&available).await.unwrap_err().to_string();
        assert!(refused.contains("is being deleted"), "{refused}");
        let deleting = repository.find_by_id(available.id).await.unwrap().unwrap();
        assert_eq!(deleting.status, VolumeStatus::Deleting);

        let mut deleted = deleting.clone();
        deleted.mark_deleted().unwrap();
        repository.save(&deleted).await.unwrap();
        for earlier in [&available, &deleting] {
            assert!(repository.save(earlier).await.is_err(), "{earlier:?}");
            let stored = repository.find_by_id(earlier.id).await.unwrap().unwrap();
            assert_eq!(stored.status, VolumeStatus::Deleted);
        }
        db.drop().await;
    }

    /// A rename whose save waits for a transaction that sets the volume to
    /// `deleting` answers that there is no such volume.
    #[tokio::test]
    async fn a_rename_beside_a_deletion_finds_no_volume() {
        use crate::application::user_volume_service::{UserVolumeError, UserVolumeService};
        use crate::application::volume_manager::StandardVolumeService;
        use crate::domain::volume::StorageTierLimits;
        use crate::infrastructure::event_bus::EventBus;
        use crate::infrastructure::storage::TestStorageProvider;
        use std::sync::Arc;
        use std::time::Duration;

        let Some(db) = TestDb::migrated_direct().await else {
            return;
        };
        let repository = Arc::new(PostgresVolumeRepository::new(db.pool.clone()));
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let volumes = StandardVolumeService::new(
            repository.clone(),
            Arc::new(TestStorageProvider::new()),
            event_bus.clone(),
            "http://localhost:8888".to_string(),
            "seaweedfs",
        )
        .unwrap();
        let people = UserVolumeService::new(
            repository.clone(),
            Arc::new(volumes),
            event_bus,
            StorageTierLimits::default(),
        );
        let volume = persons_volume("first");
        let id = volume.id;
        repository.save(&volume).await.unwrap();

        let mut other = db.pool.begin().await.unwrap();
        sqlx::query("UPDATE volumes SET status = '\"deleting\"'::jsonb WHERE id = $1")
            .bind(id.0)
            .execute(&mut *other)
            .await
            .unwrap();
        let rename =
            tokio::spawn(async move { people.rename_volume(&id, "user-372", "second").await });
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let waiting: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM pg_stat_activity \
                     WHERE datname = current_database() AND wait_event_type = 'Lock'",
                )
                .fetch_one(&db.pool)
                .await
                .unwrap();
                if waiting > 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the rename's save waits for the other transaction");
        other.commit().await.unwrap();

        let answer = rename.await.unwrap();
        assert!(
            matches!(answer, Err(UserVolumeError::NotFound(_))),
            "{answer:?}"
        );
        let volume = repository.find_by_id(id).await.unwrap().unwrap();
        assert_eq!(volume.status, VolumeStatus::Deleting);
        assert_eq!(volume.name, "first");
        db.drop().await;
    }

    /// An expired volume whose row cannot be read is left out, and the others
    /// are found.
    #[tokio::test]
    async fn find_expired_leaves_out_a_row_it_cannot_read() {
        let Some(db) = TestDb::migrated().await else {
            return;
        };
        let repository = PostgresVolumeRepository::new(db.pool.clone());
        let expired = |name: &str| Volume {
            expires_at: Some(Utc::now() - chrono::Duration::hours(1)),
            ..persons_volume(name)
        };
        let (unreadable, good) = (expired("unreadable"), expired("good"));
        repository.save(&unreadable).await.unwrap();
        repository.save(&good).await.unwrap();
        sqlx::query("UPDATE volumes SET backend = '{\"type\": \"unknown\"}'::jsonb WHERE id = $1")
            .bind(unreadable.id.0)
            .execute(&db.pool)
            .await
            .unwrap();

        let found = repository.find_expired().await.unwrap();
        assert_eq!(found.iter().map(|v| v.id).collect::<Vec<_>>(), [good.id]);
        db.drop().await;
    }

    /// A volume saved again under a new name is read back under it, by its id
    /// and in its owner's list, and is still one volume.
    #[tokio::test]
    async fn a_second_save_stores_the_name() {
        let Some(db) = TestDb::migrated().await else {
            return;
        };
        let repository = PostgresVolumeRepository::new(db.pool.clone());
        let mut volume = Volume {
            id: VolumeId::new(),
            name: "first".to_string(),
            tenant_id: TenantId::default(),
            storage_class: StorageClass::persistent(),
            backend: VolumeBackend::HostPath {
                path: "/aegis/volumes/local/first".into(),
            },
            size_limit_bytes: 1024 * 1024,
            status: VolumeStatus::Available,
            ownership: VolumeOwnership::Persistent {
                owner: "user-477".to_string(),
            },
            created_at: Utc::now(),
            attached_at: None,
            detached_at: None,
            expires_at: None,
            host_node_id: None,
        };
        repository.save(&volume).await.expect("saved");

        volume.name = "second".to_string();
        repository.save(&volume).await.expect("saved again");

        let loaded = repository.find_by_id(volume.id).await.unwrap().unwrap();
        assert_eq!(loaded.name, "second");
        assert_eq!(loaded.backend, volume.backend, "its files stay in place");
        let names: Vec<String> = repository
            .find_by_owner(&volume.tenant_id, "user-477")
            .await
            .unwrap()
            .into_iter()
            .map(|v| v.name)
            .collect();
        assert_eq!(names, ["second"]);
        db.drop().await;
    }

    /// A volume in deletion is found again to be finished, and is neither
    /// listed nor counted (DEC-79 clause 6; aegis-architecture ITEM-372).
    #[tokio::test]
    async fn a_volume_in_deletion_is_found_to_finish_and_is_not_listed_or_counted() {
        let Some(db) = TestDb::migrated().await else {
            return;
        };
        let repository = PostgresVolumeRepository::new(db.pool.clone());
        let tenant = TenantId::default();
        let mut volume = Volume {
            id: VolumeId::new(),
            name: "going-vol".to_string(),
            tenant_id: tenant.clone(),
            storage_class: StorageClass::persistent(),
            backend: VolumeBackend::HostPath {
                path: "/aegis/volumes/local/going-vol".into(),
            },
            size_limit_bytes: 1024 * 1024,
            status: VolumeStatus::Available,
            ownership: VolumeOwnership::Persistent {
                owner: "user-372".to_string(),
            },
            created_at: Utc::now(),
            attached_at: None,
            detached_at: None,
            expires_at: None,
            host_node_id: None,
        };
        repository.save(&volume).await.unwrap();
        assert!(repository.find_deleting(10).await.unwrap().is_empty());
        assert_eq!(
            repository
                .count_by_owner(&tenant, "user-372")
                .await
                .unwrap(),
            1
        );

        volume.mark_deleting().unwrap();
        repository.save(&volume).await.unwrap();

        let found = repository.find_deleting(10).await.unwrap();
        assert_eq!(found.iter().map(|v| v.id).collect::<Vec<_>>(), [volume.id]);
        assert!(repository
            .find_by_owner(&tenant, "user-372")
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            repository
                .count_by_owner(&tenant, "user-372")
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            repository
                .sum_allocated_size_by_owner(&tenant, "user-372")
                .await
                .unwrap(),
            0
        );

        volume.mark_deleted().unwrap();
        repository.save(&volume).await.unwrap();
        assert!(repository.find_deleting(10).await.unwrap().is_empty());
        db.drop().await;
    }

    /// Another transaction sets the volume to `deleting` in SQL, beside its
    /// own changes. Until it commits the clean-up leaves the volume alone;
    /// after it, the clean-up removes the files and finishes the delete.
    #[tokio::test]
    async fn a_volume_another_transaction_set_to_deleting_is_finished_by_the_clean_up() {
        use crate::application::volume_manager::{StandardVolumeService, VolumeService};
        use crate::infrastructure::event_bus::EventBus;
        use crate::infrastructure::storage::TestStorageProvider;
        use std::sync::Arc;

        let Some(db) = TestDb::migrated().await else {
            return;
        };
        let repository = Arc::new(PostgresVolumeRepository::new(db.pool.clone()));
        let storage = Arc::new(TestStorageProvider::new());
        let service = StandardVolumeService::new(
            repository.clone(),
            storage.clone(),
            Arc::new(EventBus::with_default_capacity()),
            "http://localhost:8888".to_string(),
            "seaweedfs",
        )
        .unwrap();
        let id = service
            .create_volume(
                "set-elsewhere".to_string(),
                TenantId::default(),
                StorageClass::persistent(),
                1,
                VolumeOwnership::Persistent {
                    owner: "user-372".to_string(),
                },
            )
            .await
            .unwrap();

        let mut other = db.pool.begin().await.unwrap();
        sqlx::query("UPDATE volumes SET status = '\"deleting\"'::jsonb WHERE id = $1")
            .bind(id.0)
            .execute(&mut *other)
            .await
            .unwrap();
        assert_eq!(service.cleanup_expired_volumes().await.unwrap(), 0);
        assert_eq!(storage.directories.lock().await.len(), 1);
        other.commit().await.unwrap();

        assert_eq!(service.cleanup_expired_volumes().await.unwrap(), 1);
        assert!(storage.directories.lock().await.is_empty());
        let volume = repository.find_by_id(id).await.unwrap().unwrap();
        assert_eq!(volume.status, VolumeStatus::Deleted);
        db.drop().await;
    }

    /// Of two volumes in deletion, one has a row that cannot be read: a pass
    /// finishes the other, and leaves that one as it is.
    #[tokio::test]
    async fn a_pass_finishes_a_delete_beside_a_row_it_cannot_read() {
        use crate::application::volume_manager::{StandardVolumeService, VolumeService};
        use crate::infrastructure::event_bus::EventBus;
        use crate::infrastructure::storage::TestStorageProvider;
        use std::sync::Arc;

        let Some(db) = TestDb::migrated().await else {
            return;
        };
        let repository = Arc::new(PostgresVolumeRepository::new(db.pool.clone()));
        let storage = Arc::new(TestStorageProvider::new());
        let service = StandardVolumeService::new(
            repository.clone(),
            storage.clone(),
            Arc::new(EventBus::with_default_capacity()),
            "http://localhost:8888".to_string(),
            "seaweedfs",
        )
        .unwrap();
        let mut ids = Vec::new();
        for name in ["unreadable", "good"] {
            let id = service
                .create_volume(
                    name.to_string(),
                    TenantId::default(),
                    StorageClass::persistent(),
                    1,
                    VolumeOwnership::persistent("user-372"),
                )
                .await
                .unwrap();
            let mut volume = repository.find_by_id(id).await.unwrap().unwrap();
            volume.mark_deleting().unwrap();
            repository.save(&volume).await.unwrap();
            ids.push(id);
        }
        let (unreadable, good) = (ids[0], ids[1]);
        sqlx::query("UPDATE volumes SET backend = '{\"type\": \"unknown\"}'::jsonb WHERE id = $1")
            .bind(unreadable.0)
            .execute(&db.pool)
            .await
            .unwrap();

        assert_eq!(service.cleanup_expired_volumes().await.unwrap(), 1);
        let volume = repository.find_by_id(good).await.unwrap().unwrap();
        assert_eq!(volume.status, VolumeStatus::Deleted);
        assert_eq!(storage.directories.lock().await.len(), 1);
        let status: String =
            sqlx::query_scalar("SELECT status #>> '{}' FROM volumes WHERE id = $1")
                .bind(unreadable.0)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(status, "deleting");
        db.drop().await;
    }

    /// Of a person's kept volume and one that is removed after a time, both
    /// are listed, and the kept one alone is counted and summed.
    #[tokio::test]
    async fn an_ephemeral_volume_of_a_person_is_listed_and_not_counted() {
        let Some(db) = TestDb::migrated().await else {
            return;
        };
        let repository = PostgresVolumeRepository::new(db.pool.clone());
        let tenant = TenantId::default();
        repository.save(&persons_volume("kept")).await.unwrap();
        let storage_class = StorageClass::ephemeral_hours(24);
        let ephemeral = Volume {
            expires_at: storage_class.calculate_expiry(Utc::now()),
            storage_class,
            ..persons_volume("canvas-ephemeral")
        };
        repository.save(&ephemeral).await.unwrap();

        let listed = repository.find_by_owner(&tenant, "user-372").await.unwrap();
        assert_eq!(listed.len(), 2, "{listed:?}");
        let count = repository.count_by_owner(&tenant, "user-372").await;
        assert_eq!(count.unwrap(), 1);
        let sum = repository
            .sum_allocated_size_by_owner(&tenant, "user-372")
            .await;
        assert_eq!(sum.unwrap(), 1024 * 1024);
        db.drop().await;
    }

    #[tokio::test]
    async fn save_execution_volume_owner_user_id_is_null() {
        let Some(db) = TestDb::migrated().await else {
            return;
        };
        let pool = db.pool.clone();

        let repository = PostgresVolumeRepository::new(pool.clone());
        let execution_id = ExecutionId::new();
        let now = Utc::now();
        let volume = Volume {
            id: VolumeId::new(),
            name: "exec-vol".to_string(),
            tenant_id: TenantId::default(),
            storage_class: StorageClass::ephemeral_hours(1),
            backend: VolumeBackend::HostPath {
                path: "/aegis/volumes/local/exec-vol".into(),
            },
            size_limit_bytes: 1024 * 1024,
            status: VolumeStatus::Available,
            ownership: VolumeOwnership::Execution { execution_id },
            created_at: now,
            attached_at: None,
            detached_at: None,
            expires_at: Some(now + chrono::Duration::hours(1)),
            host_node_id: None,
        };

        repository
            .save(&volume)
            .await
            .expect("Failed to save execution volume");

        let row = sqlx::query("SELECT owner_user_id FROM volumes WHERE id = $1")
            .bind(volume.id.0)
            .fetch_one(&pool)
            .await
            .expect("Failed to query owner_user_id");

        let owner_user_id: Option<String> = row.get("owner_user_id");
        assert!(
            owner_user_id.is_none(),
            "Execution volume must have NULL owner_user_id, got: {owner_user_id:?}"
        );
        let found = repository.find_owned_by_people().await.unwrap();
        assert!(
            found.iter().all(|v| v.id != volume.id),
            "an execution's volume is listed as a person's"
        );
        db.drop().await;
    }
}

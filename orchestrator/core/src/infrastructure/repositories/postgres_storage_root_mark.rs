// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The id of each node's volumes' root, in PostgreSQL (AEGIS ADR-047, Update
//! of 2026-12-31; table `storage_root_marks`).

use crate::domain::repository::RepositoryError;
use crate::infrastructure::storage::root_mark::StorageRootMarks;
use async_trait::async_trait;
use sqlx::postgres::PgPool;
use uuid::Uuid;

pub struct PgStorageRootMarks {
    pool: PgPool,
}

impl PgStorageRootMarks {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn database(e: sqlx::Error) -> RepositoryError {
    RepositoryError::Database(e.to_string())
}

#[async_trait]
impl StorageRootMarks for PgStorageRootMarks {
    async fn recorded(
        &self,
        node_id: &str,
        mount_point: &str,
    ) -> Result<Option<Uuid>, RepositoryError> {
        let found: Option<(Uuid,)> = sqlx::query_as(
            "SELECT root_id FROM storage_root_marks WHERE node_id = $1 AND mount_point = $2",
        )
        .bind(node_id)
        .bind(mount_point)
        .fetch_optional(&self.pool)
        .await
        .map_err(database)?;
        Ok(found.map(|(root_id,)| root_id))
    }

    async fn record(
        &self,
        node_id: &str,
        mount_point: &str,
        root_id: Uuid,
    ) -> Result<(), RepositoryError> {
        sqlx::query(
            "INSERT INTO storage_root_marks (node_id, mount_point, root_id) \
             VALUES ($1, $2, $3) \
             ON CONFLICT (node_id, mount_point) \
             DO UPDATE SET root_id = EXCLUDED.root_id, recorded_at = now()",
        )
        .bind(node_id)
        .bind(mount_point)
        .bind(root_id)
        .execute(&self.pool)
        .await
        .map_err(database)?;
        Ok(())
    }
}

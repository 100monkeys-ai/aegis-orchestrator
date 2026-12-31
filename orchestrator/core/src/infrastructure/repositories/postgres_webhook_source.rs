// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! PostgreSQL store of webhook sources (ADR-157 D4; migrations 068, 183).

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row};
use uuid::Uuid;

use super::postgres_vault_delete_queue as vault_deletes;
use crate::application::webhook_source_service::secret_path;
use crate::domain::repository::RepositoryError;
use crate::domain::shared_kernel::TenantId;
use crate::domain::webhook_source::{WebhookSource, WebhookSourceRepository, WebhookSourceSpec};

pub const INSERT_SQL: &str = "INSERT INTO webhook_sources \
     (tenant_id, name, spec, owner, created_by, secret_id, created_at) \
     VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT (tenant_id, name) DO NOTHING";
/// Over the row as it was read: a new owner always comes with a new
/// `secret_id`, so an equal one is the same registration and owner.
pub const UPDATE_SQL: &str = "UPDATE webhook_sources \
     SET spec = $3, owner = $4, created_by = $5, secret_id = $6 \
     WHERE tenant_id = $1 AND name = $2 AND secret_id IS NOT DISTINCT FROM $7";
pub const DELETE_SQL: &str = "DELETE FROM webhook_sources \
     WHERE tenant_id = $1 AND name = $2 AND secret_id IS NOT DISTINCT FROM $3";

pub struct PgWebhookSourceRepository {
    pool: PgPool,
}

impl PgWebhookSourceRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn db(e: sqlx::Error) -> RepositoryError {
    RepositoryError::Database(e.to_string())
}

fn row_to_source(r: &sqlx::postgres::PgRow) -> Result<WebhookSource, RepositoryError> {
    let tenant: String = r.get("tenant_id");
    let spec: serde_json::Value = r.get("spec");
    let owner: serde_json::Value = r.get("owner");
    Ok(WebhookSource {
        tenant_id: TenantId::from_string(&tenant)
            .map_err(|e| RepositoryError::Serialization(e.to_string()))?,
        name: r.get("name"),
        spec: serde_json::from_value::<WebhookSourceSpec>(spec)
            .map_err(|e| RepositoryError::Serialization(e.to_string()))?,
        owner: serde_json::from_value(owner)
            .map_err(|e| RepositoryError::Serialization(e.to_string()))?,
        created_by: r.get("created_by"),
        created_at: r.get("created_at"),
        secret_id: r.get("secret_id"),
    })
}

#[async_trait]
impl WebhookSourceRepository for PgWebhookSourceRepository {
    async fn prepare_secret(
        &self,
        tenant: &TenantId,
        name: &str,
        secret_id: Uuid,
        due: DateTime<Utc>,
    ) -> Result<(), RepositoryError> {
        let at = secret_path(tenant, name, Some(secret_id));
        let mut conn = self.pool.acquire().await.map_err(db)?;
        vault_deletes::enqueue_from(&mut conn, &at.effective_mount(), at.path(), due)
            .await
            .map_err(db)?;
        Ok(())
    }

    async fn save(
        &self,
        source: &WebhookSource,
        read: Option<&WebhookSource>,
    ) -> Result<bool, RepositoryError> {
        let (tenant, name) = (&source.tenant_id, source.name.as_str());
        let spec = serde_json::to_value(&source.spec)
            .map_err(|e| RepositoryError::Serialization(e.to_string()))?;
        let owner = serde_json::to_value(&source.owner)
            .map_err(|e| RepositoryError::Serialization(e.to_string()))?;
        let mut tx = self.pool.begin().await.map_err(db)?;
        let row = sqlx::query(match read {
            Some(_) => UPDATE_SQL,
            None => INSERT_SQL,
        })
        .bind(tenant.as_str())
        .bind(name)
        .bind(spec)
        .bind(owner)
        .bind(&source.created_by)
        .bind(source.secret_id);
        let row = match read {
            Some(read) => row.bind(read.secret_id),
            None => row.bind(source.created_at),
        };
        let stored = row.execute(&mut *tx).await.map_err(db)?;
        if stored.rows_affected() == 0 {
            return Ok(false);
        }
        if read.map(|r| r.secret_id) != Some(source.secret_id) {
            let new = secret_path(tenant, name, source.secret_id);
            let kept = vault_deletes::take_back(&mut tx, &new.effective_mount(), new.path())
                .await
                .map_err(db)?;
            if !kept {
                return Ok(false);
            }
            if let Some(read) = read {
                let old = secret_path(tenant, name, read.secret_id);
                vault_deletes::enqueue_late(&mut tx, &old.effective_mount(), old.path(), false)
                    .await
                    .map_err(db)?;
            }
        }
        tx.commit().await.map_err(db)?;
        Ok(true)
    }

    async fn get(
        &self,
        tenant: &TenantId,
        name: &str,
    ) -> Result<Option<WebhookSource>, RepositoryError> {
        let row = sqlx::query(
            "SELECT tenant_id, name, spec, owner, created_by, created_at, secret_id FROM webhook_sources WHERE tenant_id = $1 AND name = $2",
        )
        .bind(tenant.as_str())
        .bind(name)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.as_ref().map(row_to_source).transpose()
    }

    async fn list(&self, tenant: &TenantId) -> Result<Vec<WebhookSource>, RepositoryError> {
        let rows = sqlx::query(
            "SELECT tenant_id, name, spec, owner, created_by, created_at, secret_id FROM webhook_sources WHERE tenant_id = $1 ORDER BY name",
        )
        .bind(tenant.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(row_to_source).collect()
    }

    async fn delete(&self, source: &WebhookSource) -> Result<bool, RepositoryError> {
        // The source's secret is owed in the same transaction (migration 077).
        let mut tx = self.pool.begin().await.map_err(db)?;
        let done = sqlx::query(DELETE_SQL)
            .bind(source.tenant_id.as_str())
            .bind(&source.name)
            .bind(source.secret_id)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        let deleted = done.rows_affected() > 0;
        if deleted {
            // Nothing new is ever stored at the place, so it is looked at
            // again for a write that was under way.
            let at = secret_path(&source.tenant_id, &source.name, source.secret_id);
            vault_deletes::enqueue_late(&mut tx, &at.effective_mount(), at.path(), false)
                .await
                .map_err(db)?;
        }
        tx.commit().await.map_err(db)?;
        Ok(deleted)
    }

    async fn tenants_for(&self, name: &str) -> Result<Vec<TenantId>, RepositoryError> {
        let rows =
            sqlx::query("SELECT tenant_id FROM webhook_sources WHERE name = $1 ORDER BY tenant_id")
                .bind(name)
                .fetch_all(&self.pool)
                .await
                .map_err(db)?;
        rows.iter()
            .map(|r| {
                TenantId::from_string(&r.get::<String, _>("tenant_id"))
                    .map_err(|e| RepositoryError::Serialization(e.to_string()))
            })
            .collect()
    }
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Publish bindings and a run's archive renders in PostgreSQL (AEGIS
//! ADR-174 D6, Update of 2026-12-22)
//!
//! Bindings live in `publish_bindings`, renders in `run_archive_renders`
//! (migration 109; `images`, migration 199). Every change of a binding locks the row it replaces,
//! writes the record and appends its `admin_audit_log` row with the whole
//! record before and after, in one transaction: neither is written without
//! the other. A put moves the binding's `revision` on by one.

use async_trait::async_trait;
use sqlx::postgres::{PgPool, PgRow};
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

use crate::domain::publish_binding::{
    PublishAuditRow, PublishBindingRecord, PublishBindingRepository, PublishBindingSpec,
    RunArchiveRenders, PUBLISH_BINDING_DELETED_ACTION, PUBLISH_BINDING_PUT_ACTION,
};
use crate::domain::repository::RepositoryError;
use crate::domain::shared_kernel::TenantId;
use crate::domain::workload_identity::{RegistryChange, RegistryStatus};

const COLUMNS: &str = "id, tenant_id, name, instance_id, workspace_id, tree_id, registry, \
     destination_prefix, images, vault_path, status, revision, created_by, created_at, updated_at";

fn corrupt(what: &str) -> RepositoryError {
    RepositoryError::Serialization(format!("a stored publish binding's {what} is malformed"))
}

fn from_row(row: &PgRow) -> Result<PublishBindingRecord, RepositoryError> {
    let tenant: String = row.try_get("tenant_id")?;
    let status: String = row.try_get("status")?;
    Ok(PublishBindingRecord {
        id: row.try_get("id")?,
        tenant_id: TenantId::new(tenant).map_err(|_| corrupt("tenant"))?,
        spec: PublishBindingSpec {
            name: row.try_get("name")?,
            instance_id: row.try_get("instance_id")?,
            workspace_id: row.try_get("workspace_id")?,
            tree_id: row.try_get("tree_id")?,
            registry: row.try_get("registry")?,
            images: row.try_get("images")?,
            // Null when the binding names its images.
            destination_prefix: row
                .try_get::<Option<String>, _>("destination_prefix")?
                .unwrap_or_default(),
            vault_path: row.try_get("vault_path")?,
            status: RegistryStatus::parse(&status).ok_or_else(|| corrupt("status"))?,
        },
        revision: row.try_get("revision")?,
        created_by: row.try_get("created_by")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

/// The folder column: null for a binding that names its images, never an
/// empty text, which would be a folder that holds everything.
fn folder(spec: &PublishBindingSpec) -> Option<&str> {
    Some(spec.destination_prefix.as_str()).filter(|p| !p.is_empty())
}

async fn append_audit(
    tx: &mut Transaction<'_, Postgres>,
    row: &PublishAuditRow,
) -> Result<(), RepositoryError> {
    sqlx::query(
        "INSERT INTO admin_audit_log (actor_id, action, target_resource, before_state, \
         after_state) VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(&row.actor_id)
    .bind(row.action)
    .bind(&row.target_resource)
    .bind(&row.before_state)
    .bind(&row.after_state)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub struct PostgresPublishBindingRepository {
    pool: PgPool,
}

impl PostgresPublishBindingRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl PublishBindingRepository for PostgresPublishBindingRepository {
    async fn list(&self, tenant: &TenantId) -> Result<Vec<PublishBindingRecord>, RepositoryError> {
        sqlx::query(&format!(
            "SELECT {COLUMNS} FROM publish_bindings WHERE tenant_id = $1 ORDER BY name"
        ))
        .bind(tenant.as_str())
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(from_row)
        .collect()
    }

    async fn find(
        &self,
        tenant: &TenantId,
        name: &str,
    ) -> Result<Option<PublishBindingRecord>, RepositoryError> {
        sqlx::query(&format!(
            "SELECT {COLUMNS} FROM publish_bindings WHERE tenant_id = $1 AND name = $2"
        ))
        .bind(tenant.as_str())
        .bind(name)
        .fetch_optional(&self.pool)
        .await?
        .as_ref()
        .map(from_row)
        .transpose()
    }

    async fn put(
        &self,
        tenant: &TenantId,
        spec: &PublishBindingSpec,
        actor: &str,
    ) -> Result<RegistryChange<PublishBindingRecord>, RepositoryError> {
        let mut tx = self.pool.begin().await?;
        let before = sqlx::query(&format!(
            "SELECT {COLUMNS} FROM publish_bindings WHERE tenant_id = $1 AND name = $2 FOR UPDATE"
        ))
        .bind(tenant.as_str())
        .bind(&spec.name)
        .fetch_optional(&mut *tx)
        .await?
        .as_ref()
        .map(from_row)
        .transpose()?;
        let row = match &before {
            Some(old) => {
                sqlx::query(&format!(
                    "UPDATE publish_bindings SET instance_id = $2, workspace_id = $3, \
                     tree_id = $4, registry = $5, destination_prefix = $6, vault_path = $7, \
                     status = $8, images = $9, revision = revision + 1, updated_at = now() \
                     WHERE id = $1 RETURNING {COLUMNS}"
                ))
                .bind(old.id)
                .bind(spec.instance_id)
                .bind(spec.workspace_id)
                .bind(spec.tree_id)
                .bind(&spec.registry)
                .bind(folder(spec))
                .bind(&spec.vault_path)
                .bind(spec.status.as_str())
                .bind(&spec.images)
                .fetch_one(&mut *tx)
                .await?
            }
            None => {
                sqlx::query(&format!(
                    "INSERT INTO publish_bindings (id, tenant_id, name, instance_id, \
                     workspace_id, tree_id, registry, destination_prefix, vault_path, status, \
                     revision, created_by, images) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 1, $11, $12) \
                     RETURNING {COLUMNS}"
                ))
                .bind(Uuid::new_v4())
                .bind(tenant.as_str())
                .bind(&spec.name)
                .bind(spec.instance_id)
                .bind(spec.workspace_id)
                .bind(spec.tree_id)
                .bind(&spec.registry)
                .bind(folder(spec))
                .bind(&spec.vault_path)
                .bind(spec.status.as_str())
                .bind(actor)
                .bind(&spec.images)
                .fetch_one(&mut *tx)
                .await?
            }
        };
        let change = RegistryChange {
            before,
            after: Some(from_row(&row)?),
        };
        append_audit(
            &mut tx,
            &PublishAuditRow::of(actor, PUBLISH_BINDING_PUT_ACTION, &change),
        )
        .await?;
        tx.commit().await?;
        Ok(change)
    }

    async fn delete(
        &self,
        tenant: &TenantId,
        name: &str,
        actor: &str,
    ) -> Result<Option<RegistryChange<PublishBindingRecord>>, RepositoryError> {
        let mut tx = self.pool.begin().await?;
        let Some(row) = sqlx::query(&format!(
            "DELETE FROM publish_bindings WHERE tenant_id = $1 AND name = $2 RETURNING {COLUMNS}"
        ))
        .bind(tenant.as_str())
        .bind(name)
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(None);
        };
        let change = RegistryChange {
            before: Some(from_row(&row)?),
            after: None,
        };
        append_audit(
            &mut tx,
            &PublishAuditRow::of(actor, PUBLISH_BINDING_DELETED_ACTION, &change),
        )
        .await?;
        tx.commit().await?;
        Ok(Some(change))
    }
}

pub struct PostgresRunArchiveRenders {
    pool: PgPool,
}

impl PostgresRunArchiveRenders {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl RunArchiveRenders for PostgresRunArchiveRenders {
    async fn record(
        &self,
        tenant: &TenantId,
        run: Uuid,
        tree: &str,
        cut: &str,
        commit: &str,
    ) -> Result<(), RepositoryError> {
        sqlx::query(
            "INSERT INTO run_archive_renders (tenant_id, execution_id, tree, cut, commit_sha) \
             VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT (tenant_id, execution_id, tree, cut) \
             DO UPDATE SET commit_sha = EXCLUDED.commit_sha, rendered_at = now()",
        )
        .bind(tenant.as_str())
        .bind(run)
        .bind(tree)
        .bind(cut)
        .bind(commit)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn commits(&self, tenant: &TenantId, run: Uuid) -> Result<Vec<String>, RepositoryError> {
        let rows = sqlx::query(
            "SELECT DISTINCT commit_sha FROM run_archive_renders \
             WHERE tenant_id = $1 AND execution_id = $2 ORDER BY commit_sha",
        )
        .bind(tenant.as_str())
        .bind(run)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| row.try_get::<String, _>("commit_sha").map_err(Into::into))
            .collect()
    }
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # PostgreSQL Tenant Repository — ADR-056
//!
//! Production `TenantRepository` implementation backed by the `tenants` table
//! in PostgreSQL via `sqlx`.

use crate::domain::repository::{RepositoryError, TenantRepository};
use crate::domain::tenancy::{Tenant, TenantStatus};
use crate::domain::tenant::TenantId;
use async_trait::async_trait;
use sqlx::postgres::PgPool;
use sqlx::Row;

pub struct PostgresTenantRepository {
    pool: PgPool,
}

/// What an operator's suspension of a tenant, or its lifting, did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuspensionChange {
    Changed,
    /// The tenant had that status already; nothing was written.
    Unchanged,
    /// The tenant is unknown or deleted.
    NoSuchTenant,
}

impl PostgresTenantRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The tenants that are not deleted, in the order of their slugs: `limit`
    /// of them from `offset` on. The page an operator reads (AEGIS ADR-073
    /// §6); a suspended tenant is in it, as it is in `find_by_slug`.
    pub async fn list_not_deleted(
        &self,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<Tenant>, RepositoryError> {
        let rows = sqlx::query(
            r#"
            SELECT slug, display_name, status, keycloak_realm, openbao_namespace,
                   created_at, updated_at, deleted_at
            FROM tenants
            WHERE status != 'deleted'
            ORDER BY slug
            LIMIT $1 OFFSET $2
            "#,
        )
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;

        rows.iter().map(row_to_tenant).collect()
    }

    /// Suspend `slug` for `reason`, or make it active again when there is
    /// none (AEGIS ADR-073 §6). The change and its `admin_audit_log` row,
    /// which names the operator `by`, are written in one transaction.
    pub async fn set_suspended(
        &self,
        slug: &TenantId,
        by: &str,
        reason: Option<&str>,
    ) -> Result<SuspensionChange, RepositoryError> {
        let (action, to) = match reason {
            Some(_) => ("tenant.suspend", status_to_str(&TenantStatus::Suspended)),
            None => ("tenant.resume", status_to_str(&TenantStatus::Active)),
        };
        let failed = |e: sqlx::Error| {
            RepositoryError::Database(format!("Failed to change a tenant's suspension: {e}"))
        };
        let mut tx = self.pool.begin().await.map_err(failed)?;
        let held: Option<String> = sqlx::query_scalar(
            "SELECT status FROM tenants WHERE slug = $1 AND status != 'deleted' FOR UPDATE",
        )
        .bind(slug.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(failed)?;
        let Some(held) = held else {
            return Ok(SuspensionChange::NoSuchTenant);
        };
        if held == to {
            return Ok(SuspensionChange::Unchanged);
        }
        sqlx::query("UPDATE tenants SET status = $2, updated_at = NOW() WHERE slug = $1")
            .bind(slug.as_str())
            .bind(to)
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        let mut after = serde_json::json!({ "status": to });
        if let Some(reason) = reason {
            after["reason"] = serde_json::json!(reason);
        }
        crate::infrastructure::admin_audit::append_admin_audit(
            &mut tx,
            by,
            action,
            &format!("tenant:{slug}"),
            Some(serde_json::json!({ "status": held })),
            Some(after),
        )
        .await
        .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(SuspensionChange::Changed)
    }
}

fn parse_status(s: &str) -> TenantStatus {
    match s {
        "active" => TenantStatus::Active,
        "suspended" => TenantStatus::Suspended,
        "deleted" => TenantStatus::Deleted,
        _ => TenantStatus::Active,
    }
}

fn status_to_str(status: &TenantStatus) -> &'static str {
    match status {
        TenantStatus::Active => "active",
        TenantStatus::Suspended => "suspended",
        TenantStatus::Deleted => "deleted",
    }
}

fn row_to_tenant(row: &sqlx::postgres::PgRow) -> Result<Tenant, RepositoryError> {
    let slug_str: String = row.get("slug");
    let slug = TenantId::from_string(&slug_str)
        .map_err(|e| RepositoryError::Serialization(format!("Invalid tenant slug: {e}")))?;

    let display_name: String = row.get("display_name");
    let status_str: String = row.get("status");
    let keycloak_realm: String = row.get("keycloak_realm");
    let openbao_namespace: String = row.get("openbao_namespace");
    let created_at: chrono::DateTime<chrono::Utc> = row.get("created_at");
    let updated_at: chrono::DateTime<chrono::Utc> = row.get("updated_at");
    let deleted_at: Option<chrono::DateTime<chrono::Utc>> = row.get("deleted_at");

    Ok(Tenant {
        slug,
        display_name,
        status: parse_status(&status_str),
        keycloak_realm,
        openbao_namespace,
        created_at,
        updated_at,
        deleted_at,
    })
}

#[async_trait]
impl TenantRepository for PostgresTenantRepository {
    async fn find_by_slug(&self, slug: &TenantId) -> Result<Option<Tenant>, RepositoryError> {
        let row = sqlx::query(
            r#"
            SELECT slug, display_name, status, keycloak_realm, openbao_namespace,
                   created_at, updated_at, deleted_at
            FROM tenants
            WHERE slug = $1 AND status != 'deleted'
            "#,
        )
        .bind(slug.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;

        match row {
            Some(ref r) => Ok(Some(row_to_tenant(r)?)),
            None => Ok(None),
        }
    }

    async fn status_of(&self, slug: &TenantId) -> Result<Option<TenantStatus>, RepositoryError> {
        let status: Option<String> =
            sqlx::query_scalar("SELECT status::text FROM tenants WHERE slug = $1")
                .bind(slug.as_str())
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| RepositoryError::Database(e.to_string()))?;
        Ok(status.as_deref().map(parse_status))
    }

    async fn find_all_active(&self) -> Result<Vec<Tenant>, RepositoryError> {
        let rows = sqlx::query(
            r#"
            SELECT slug, display_name, status, keycloak_realm, openbao_namespace,
                   created_at, updated_at, deleted_at
            FROM tenants
            WHERE status = 'active'
            ORDER BY slug
            "#,
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;

        rows.iter().map(row_to_tenant).collect()
    }

    async fn insert(&self, tenant: &Tenant) -> Result<(), RepositoryError> {
        sqlx::query(
            r#"
            INSERT INTO tenants (
                slug, display_name, status, keycloak_realm, openbao_namespace,
                created_at, updated_at, deleted_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
            "#,
        )
        .bind(tenant.slug.as_str())
        .bind(&tenant.display_name)
        .bind(status_to_str(&tenant.status))
        .bind(&tenant.keycloak_realm)
        .bind(&tenant.openbao_namespace)
        .bind(tenant.created_at)
        .bind(tenant.updated_at)
        .bind(tenant.deleted_at)
        .execute(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(format!("Failed to insert tenant: {e}")))?;

        Ok(())
    }

    async fn update_status(
        &self,
        slug: &TenantId,
        status: &TenantStatus,
    ) -> Result<(), RepositoryError> {
        let deleted_at = if matches!(status, TenantStatus::Deleted) {
            Some(chrono::Utc::now())
        } else {
            None
        };

        let failed = |e: sqlx::Error| {
            RepositoryError::Database(format!("Failed to update tenant status: {e}"))
        };
        let mut tx = self.pool.begin().await.map_err(failed)?;
        sqlx::query(
            r#"
            UPDATE tenants
            SET status = $2, updated_at = NOW(), deleted_at = COALESCE($3, deleted_at)
            WHERE slug = $1
            "#,
        )
        .bind(slug.as_str())
        .bind(status_to_str(status))
        .bind(deleted_at)
        .execute(&mut *tx)
        .await
        .map_err(failed)?;
        // Its secrets stay while it can be restored: their removal is owed by
        // the erase (`tenant_erasure`).
        if matches!(status, TenantStatus::Deleted) {
            // DEC-97 clause 7 (CLAUSE-1041; aegis-architecture ITEM-12): a
            // deleted tenant's edges are revoked in the same transaction,
            // marked Revoked with their rows kept and every token of each
            // blacklisted until it expires. Every edge envelope and a held
            // stream's re-check refuse a revoked edge (ADR-117 §C), and the
            // edge store enrols nothing under a deleted tenant.
            crate::infrastructure::edge::postgres_repo::revoke_tenant_edges(
                &mut tx,
                slug.as_str(),
                chrono::Utc::now() + crate::application::cluster::node_token::NODE_TOKEN_TTL,
            )
            .await
            .map_err(failed)?;
        }
        tx.commit().await.map_err(failed)?;

        Ok(())
    }
}

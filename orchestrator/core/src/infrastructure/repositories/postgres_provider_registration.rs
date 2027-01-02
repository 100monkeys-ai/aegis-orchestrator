// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! PostgreSQL store of provider registrations (AEGIS ADR-157 D11, the
//! Update of 2026-12-07; migrations 074, 175, 230 and 232). The tables keep
//! every version themselves.

use async_trait::async_trait;
use sqlx::{PgPool, Row};

use crate::domain::provider_registration::{
    KindMapping, ProviderRegistration, ProviderRegistrationRepository, ProviderRegistrationSpec,
};
use crate::domain::repository::RepositoryError;
use crate::domain::shared_kernel::TenantId;

/// Of a registration's row and of a kept version's alike. `updated_by` is
/// answered only for the write it was stored with: a later one that did not say
/// whose it was leaves the last writer unknown.
const SELECT_COLUMNS: &str =
    "id, tenant_id, name, server, connection, rights, description, kinds, version, created_by, \
     created_at, updated_at, \
     provider_registration_sha256(name, server, connection, rights, kinds) AS sha256, \
     CASE WHEN updated_by_at = updated_at THEN updated_by END AS updated_by";

pub struct PgProviderRegistrationRepository {
    pool: PgPool,
}

impl PgProviderRegistrationRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn db(e: sqlx::Error) -> RepositoryError {
    RepositoryError::Database(e.to_string())
}

fn row_to_registration(r: &sqlx::postgres::PgRow) -> Result<ProviderRegistration, RepositoryError> {
    let tenant: Option<String> = r.get("tenant_id");
    let kinds: serde_json::Value = r.get("kinds");
    let kinds: Vec<KindMapping> =
        serde_json::from_value(kinds).map_err(|e| RepositoryError::Serialization(e.to_string()))?;
    let rights: Option<serde_json::Value> = r.get("rights");
    let rights = rights
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| RepositoryError::Serialization(e.to_string()))?;
    Ok(ProviderRegistration {
        id: r.get("id"),
        tenant_id: tenant
            .map(|t| TenantId::from_string(&t))
            .transpose()
            .map_err(|e| RepositoryError::Serialization(e.to_string()))?,
        spec: ProviderRegistrationSpec {
            name: r.get("name"),
            server: r.get("server"),
            connection: r.get("connection"),
            rights,
            description: r.get("description"),
            kinds,
        },
        version: r.get("version"),
        sha256: r.get("sha256"),
        created_by: r.get("created_by"),
        updated_by: r.get("updated_by"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    })
}

#[async_trait]
impl ProviderRegistrationRepository for PgProviderRegistrationRepository {
    async fn list(&self, tenant: &TenantId) -> Result<Vec<ProviderRegistration>, RepositoryError> {
        let rows = sqlx::query(&format!(
            "SELECT {SELECT_COLUMNS} FROM provider_registrations \
             WHERE tenant_id IS NULL OR tenant_id = $1 \
             ORDER BY tenant_id IS NOT NULL, name"
        ))
        .bind(tenant.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(row_to_registration).collect()
    }

    async fn get(
        &self,
        tenant: &TenantId,
        name: &str,
    ) -> Result<Option<ProviderRegistration>, RepositoryError> {
        let row = sqlx::query(&format!(
            "SELECT {SELECT_COLUMNS} FROM provider_registrations \
             WHERE name = $2 AND (tenant_id IS NULL OR tenant_id = $1) \
             ORDER BY tenant_id IS NULL LIMIT 1"
        ))
        .bind(tenant.as_str())
        .bind(name)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.as_ref().map(row_to_registration).transpose()
    }

    async fn get_version(
        &self,
        tenant: &TenantId,
        id: uuid::Uuid,
        version: i32,
    ) -> Result<Option<ProviderRegistration>, RepositoryError> {
        let row = sqlx::query(&format!(
            "SELECT {SELECT_COLUMNS} FROM provider_registration_versions \
             WHERE id = $2 AND version = $3 AND (tenant_id IS NULL OR tenant_id = $1) \
             AND EXISTS (SELECT 1 FROM provider_registrations AS r WHERE r.id = $2)"
        ))
        .bind(tenant.as_str())
        .bind(id)
        .bind(version)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.as_ref().map(row_to_registration).transpose()
    }

    async fn upsert(
        &self,
        tenant: &TenantId,
        spec: &ProviderRegistrationSpec,
        actor: &str,
    ) -> Result<ProviderRegistration, RepositoryError> {
        let kinds = serde_json::to_value(&spec.kinds)
            .map_err(|e| RepositoryError::Serialization(e.to_string()))?;
        let rights = spec
            .rights
            .as_ref()
            .map(serde_json::to_value)
            .transpose()
            .map_err(|e| RepositoryError::Serialization(e.to_string()))?;
        let row = sqlx::query(&format!(
            "INSERT INTO provider_registrations \
             (id, tenant_id, name, server, description, kinds, created_by, updated_by, updated_by_at, \
              connection, rights) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $7, now(), $8, $9) \
             ON CONFLICT (tenant_id, name) WHERE tenant_id IS NOT NULL DO UPDATE SET \
             server = EXCLUDED.server, description = EXCLUDED.description, \
             kinds = EXCLUDED.kinds, connection = EXCLUDED.connection, \
             rights = EXCLUDED.rights, updated_at = now(), \
             version = provider_registrations.version + 1, \
             updated_by = EXCLUDED.updated_by, updated_by_at = now() \
             RETURNING {SELECT_COLUMNS}"
        ))
        .bind(uuid::Uuid::new_v4())
        .bind(tenant.as_str())
        .bind(&spec.name)
        .bind(&spec.server)
        .bind(&spec.description)
        .bind(kinds)
        .bind(actor)
        .bind(&spec.connection)
        .bind(rights)
        .fetch_one(&self.pool)
        .await
        .map_err(db)?;
        row_to_registration(&row)
    }

    async fn remove(&self, tenant: &TenantId, name: &str) -> Result<bool, RepositoryError> {
        let done =
            sqlx::query("DELETE FROM provider_registrations WHERE tenant_id = $1 AND name = $2")
                .bind(tenant.as_str())
                .bind(name)
                .execute(&self.pool)
                .await
                .map_err(db)?;
        Ok(done.rows_affected() > 0)
    }
}

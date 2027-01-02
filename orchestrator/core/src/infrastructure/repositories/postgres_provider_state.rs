// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! PostgreSQL store of provider states (ADR-157 D11; migrations 067 and 232).

use async_trait::async_trait;
use sqlx::{PgPool, Row};

use crate::domain::provider_registration::RegistrationPin;
use crate::domain::provider_state::{
    ProviderState, ProviderStateManifest, ProviderStateRepository, ProviderStateStatus,
};
use crate::domain::repository::RepositoryError;
use crate::domain::shared_kernel::TenantId;

pub const ARCHIVE_ACTIVE_SQL: &str = "UPDATE provider_states SET status = 'archived' \
     WHERE tenant_id = $1 AND name = $2 AND status = 'active'";
pub const NEXT_VERSION_SQL: &str =
    "SELECT COALESCE(MAX(version), 0) + 1 FROM provider_states WHERE tenant_id = $1 AND name = $2";
pub const INSERT_SQL: &str = "INSERT INTO provider_states \
     (id, tenant_id, name, version, status, manifest_yaml, spec, created_by, created_at, \
      registration_id, registration_version, registration_sha256) \
     VALUES ($1, $2, $3, $4, 'active', $5, $6, $7, now(), $8, $9, $10) \
     RETURNING created_at";
const SELECT_COLUMNS: &str =
    "id, tenant_id, name, version, status, manifest_yaml, created_by, created_at, \
     registration_id, registration_version, registration_sha256";

pub struct PgProviderStateRepository {
    pool: PgPool,
}

impl PgProviderStateRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn db(e: sqlx::Error) -> RepositoryError {
    RepositoryError::Database(e.to_string())
}

fn row_to_state(r: &sqlx::postgres::PgRow) -> Result<ProviderState, RepositoryError> {
    let yaml: String = r.get("manifest_yaml");
    let manifest: ProviderStateManifest =
        ProviderStateManifest::from_yaml(&yaml).map_err(RepositoryError::Serialization)?;
    let tenant: String = r.get("tenant_id");
    let pinned: (Option<uuid::Uuid>, Option<i32>, Option<String>) = (
        r.get("registration_id"),
        r.get("registration_version"),
        r.get("registration_sha256"),
    );
    let registration = match pinned {
        (Some(id), Some(version), Some(sha256)) => Some(RegistrationPin {
            id,
            version,
            sha256,
        }),
        _ => None,
    };
    Ok(ProviderState {
        id: r.get("id"),
        tenant_id: TenantId::from_string(&tenant)
            .map_err(|e| RepositoryError::Serialization(e.to_string()))?,
        name: r.get("name"),
        version: r.get("version"),
        status: if r.get::<String, _>("status") == "active" {
            ProviderStateStatus::Active
        } else {
            ProviderStateStatus::Archived
        },
        manifest_yaml: yaml,
        manifest,
        registration,
        created_by: r.get("created_by"),
        created_at: r.get("created_at"),
    })
}

#[async_trait]
impl ProviderStateRepository for PgProviderStateRepository {
    async fn save_version(
        &self,
        tenant: &TenantId,
        manifest_yaml: &str,
        manifest: &ProviderStateManifest,
        registration: &RegistrationPin,
        created_by: &str,
    ) -> Result<ProviderState, RepositoryError> {
        let name = &manifest.metadata.name;
        let spec = serde_json::to_value(&manifest.spec)
            .map_err(|e| RepositoryError::Serialization(e.to_string()))?;
        let mut tx = self.pool.begin().await.map_err(db)?;
        sqlx::query(ARCHIVE_ACTIVE_SQL)
            .bind(tenant.as_str())
            .bind(name)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        let version: i32 = sqlx::query_scalar(NEXT_VERSION_SQL)
            .bind(tenant.as_str())
            .bind(name)
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
        let id = uuid::Uuid::new_v4();
        let created_at: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(INSERT_SQL)
            .bind(id)
            .bind(tenant.as_str())
            .bind(name)
            .bind(version)
            .bind(manifest_yaml)
            .bind(spec)
            .bind(created_by)
            .bind(registration.id)
            .bind(registration.version)
            .bind(&registration.sha256)
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(ProviderState {
            id,
            tenant_id: tenant.clone(),
            name: name.clone(),
            version,
            status: ProviderStateStatus::Active,
            manifest_yaml: manifest_yaml.to_string(),
            manifest: manifest.clone(),
            registration: Some(registration.clone()),
            created_by: created_by.to_string(),
            created_at,
        })
    }

    async fn get_active(
        &self,
        tenant: &TenantId,
        name: &str,
    ) -> Result<Option<ProviderState>, RepositoryError> {
        let row = sqlx::query(&format!(
            "SELECT {SELECT_COLUMNS} FROM provider_states WHERE tenant_id = $1 AND name = $2 AND status = 'active'"
        ))
        .bind(tenant.as_str())
        .bind(name)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.as_ref().map(row_to_state).transpose()
    }

    async fn get_version(
        &self,
        tenant: &TenantId,
        name: &str,
        version: i32,
    ) -> Result<Option<ProviderState>, RepositoryError> {
        let row = sqlx::query(&format!(
            "SELECT {SELECT_COLUMNS} FROM provider_states WHERE tenant_id = $1 AND name = $2 AND version = $3"
        ))
        .bind(tenant.as_str())
        .bind(name)
        .bind(version)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        row.as_ref().map(row_to_state).transpose()
    }

    async fn list_versions(
        &self,
        tenant: &TenantId,
        name: &str,
    ) -> Result<Vec<crate::domain::state_versions::StateVersion>, RepositoryError> {
        let rows = sqlx::query(
            "SELECT version, status, manifest_yaml, created_by, created_at FROM provider_states \
             WHERE tenant_id = $1 AND name = $2 ORDER BY version DESC",
        )
        .bind(tenant.as_str())
        .bind(name)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        Ok(rows
            .iter()
            .map(|r| crate::domain::state_versions::StateVersion {
                version: r.get("version"),
                status: if r.get::<String, _>("status") == "active" {
                    ProviderStateStatus::Active
                } else {
                    ProviderStateStatus::Archived
                },
                manifest_yaml: r.get("manifest_yaml"),
                created_by: r.get("created_by"),
                created_at: r.get("created_at"),
            })
            .collect())
    }

    async fn list_active(&self, tenant: &TenantId) -> Result<Vec<ProviderState>, RepositoryError> {
        let rows = sqlx::query(&format!(
            "SELECT {SELECT_COLUMNS} FROM provider_states WHERE tenant_id = $1 AND status = 'active' ORDER BY name"
        ))
        .bind(tenant.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.iter().map(row_to_state).collect()
    }

    async fn archive(&self, tenant: &TenantId, name: &str) -> Result<bool, RepositoryError> {
        let done = sqlx::query(ARCHIVE_ACTIVE_SQL)
            .bind(tenant.as_str())
            .bind(name)
            .execute(&self.pool)
            .await
            .map_err(db)?;
        Ok(done.rows_affected() > 0)
    }

    async fn record_apply(
        &self,
        tenant: &TenantId,
        person: &str,
        name: &str,
        version: i32,
        calls_sha256: &str,
    ) -> Result<(), RepositoryError> {
        sqlx::query(
            "INSERT INTO provider_state_applies \
             (tenant_id, person_sub, state_name, version, calls_sha256) \
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
        )
        .bind(tenant.as_str())
        .bind(person)
        .bind(name)
        .bind(version)
        .bind(calls_sha256)
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(())
    }

    async fn was_applied(
        &self,
        tenant: &TenantId,
        person: &str,
        name: &str,
        version: i32,
        calls_sha256: &str,
    ) -> Result<bool, RepositoryError> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM provider_state_applies WHERE tenant_id = $1 \
             AND person_sub = $2 AND state_name = $3 AND version = $4 AND calls_sha256 = $5)",
        )
        .bind(tenant.as_str())
        .bind(person)
        .bind(name)
        .bind(version)
        .bind(calls_sha256)
        .fetch_one(&self.pool)
        .await
        .map_err(db)
    }
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The workload identity registry in PostgreSQL (AEGIS ADR-164 W1, W2)
//!
//! Issuers and bindings live in `workload_identity_issuers` and
//! `workload_identity_bindings` (migration 091). Every change locks the row
//! it replaces, writes the record and appends its `admin_audit_log` row with
//! the whole record before and after, in one transaction: neither is
//! written without the other. A binding put moves its `revision` on by one.
//! An issuer with bindings is not deleted (the foreign key RESTRICTs it).

use std::collections::BTreeMap;

use async_trait::async_trait;
use sqlx::postgres::{PgPool, PgRow};
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

use crate::domain::repository::RepositoryError;
use crate::domain::shared_kernel::TenantId;
use crate::domain::workload_identity::{
    Binding, BindingSpec, IdentityAuditAction, IdentityAuditRow, Issuer, IssuerKind, IssuerSpec,
    RegistryChange, RegistryStatus, WorkloadIdentityRepository,
};

const ISSUER_COLUMNS: &str = "id, tenant_id, name, issuer, jwks_url, kind, audience, algorithms, \
     max_token_lifetime_seconds, run_url_template, status, created_by, created_at, updated_at";

const BINDING_COLUMNS: &str = "id, issuer_id, tenant_id, name, claim_matches, \
     allow_pull_request_refs, profile_id, security_context, vault_paths, token_ttl_seconds, \
     status, revision, created_by, created_at, updated_at";

pub struct PostgresWorkloadIdentityRepository {
    pool: PgPool,
}

impl PostgresWorkloadIdentityRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn corrupt(what: &str) -> RepositoryError {
    RepositoryError::Serialization(format!("a stored workload identity {what} is malformed"))
}

fn as_u32(v: i32) -> u32 {
    u32::try_from(v).unwrap_or_default()
}

fn issuer_from_row(row: &PgRow) -> Result<Issuer, RepositoryError> {
    let tenant: String = row.try_get("tenant_id")?;
    let kind: String = row.try_get("kind")?;
    let status: String = row.try_get("status")?;
    Ok(Issuer {
        id: row.try_get("id")?,
        tenant_id: TenantId::new(tenant).map_err(|_| corrupt("tenant"))?,
        spec: IssuerSpec {
            name: row.try_get("name")?,
            issuer: row.try_get("issuer")?,
            jwks_url: row.try_get("jwks_url")?,
            kind: IssuerKind::parse(&kind).ok_or_else(|| corrupt("kind"))?,
            audience: row.try_get("audience")?,
            algorithms: row.try_get("algorithms")?,
            max_token_lifetime_seconds: as_u32(row.try_get("max_token_lifetime_seconds")?),
            run_url_template: row.try_get("run_url_template")?,
            status: RegistryStatus::parse(&status).ok_or_else(|| corrupt("status"))?,
        },
        created_by: row.try_get("created_by")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn binding_from_row(row: &PgRow) -> Result<Binding, RepositoryError> {
    let tenant: String = row.try_get("tenant_id")?;
    let status: String = row.try_get("status")?;
    let claims: serde_json::Value = row.try_get("claim_matches")?;
    let claim_matches: BTreeMap<String, String> =
        serde_json::from_value(claims).map_err(|_| corrupt("claim match"))?;
    Ok(Binding {
        id: row.try_get("id")?,
        issuer_id: row.try_get("issuer_id")?,
        tenant_id: TenantId::new(tenant).map_err(|_| corrupt("tenant"))?,
        spec: BindingSpec {
            name: row.try_get("name")?,
            claim_matches,
            allow_pull_request_refs: row.try_get("allow_pull_request_refs")?,
            profile: row.try_get("profile_id")?,
            security_context: row.try_get("security_context")?,
            vault_paths: row.try_get("vault_paths")?,
            token_ttl_seconds: as_u32(row.try_get("token_ttl_seconds")?),
            status: RegistryStatus::parse(&status).ok_or_else(|| corrupt("status"))?,
        },
        revision: row.try_get("revision")?,
        created_by: row.try_get("created_by")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

async fn append_audit(
    tx: &mut Transaction<'_, Postgres>,
    row: &IdentityAuditRow,
) -> Result<(), RepositoryError> {
    sqlx::query(
        "INSERT INTO admin_audit_log (actor_id, action, target_resource, before_state, \
         after_state) VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(&row.actor_id)
    .bind(row.action.as_str())
    .bind(&row.target_resource)
    .bind(&row.before_state)
    .bind(&row.after_state)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

fn i32_of(v: u32) -> i32 {
    i32::try_from(v).unwrap_or(i32::MAX)
}

#[async_trait]
impl WorkloadIdentityRepository for PostgresWorkloadIdentityRepository {
    async fn list_issuers(&self, tenant: &TenantId) -> Result<Vec<Issuer>, RepositoryError> {
        sqlx::query(&format!(
            "SELECT {ISSUER_COLUMNS} FROM workload_identity_issuers WHERE tenant_id = $1 \
             ORDER BY name, issuer"
        ))
        .bind(tenant.as_str())
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(issuer_from_row)
        .collect()
    }

    async fn list_bindings(&self, tenant: &TenantId) -> Result<Vec<Binding>, RepositoryError> {
        sqlx::query(&format!(
            "SELECT {BINDING_COLUMNS} FROM workload_identity_bindings WHERE tenant_id = $1 \
             ORDER BY issuer_id, name"
        ))
        .bind(tenant.as_str())
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(binding_from_row)
        .collect()
    }

    async fn find_issuer(
        &self,
        tenant: &TenantId,
        issuer: &str,
    ) -> Result<Option<Issuer>, RepositoryError> {
        sqlx::query(&format!(
            "SELECT {ISSUER_COLUMNS} FROM workload_identity_issuers \
             WHERE tenant_id = $1 AND issuer = $2"
        ))
        .bind(tenant.as_str())
        .bind(issuer)
        .fetch_optional(&self.pool)
        .await?
        .as_ref()
        .map(issuer_from_row)
        .transpose()
    }

    async fn find_binding(
        &self,
        tenant: &TenantId,
        issuer_id: Uuid,
        name: &str,
    ) -> Result<Option<Binding>, RepositoryError> {
        sqlx::query(&format!(
            "SELECT {BINDING_COLUMNS} FROM workload_identity_bindings \
             WHERE tenant_id = $1 AND issuer_id = $2 AND name = $3"
        ))
        .bind(tenant.as_str())
        .bind(issuer_id)
        .bind(name)
        .fetch_optional(&self.pool)
        .await?
        .as_ref()
        .map(binding_from_row)
        .transpose()
    }

    async fn find_binding_by_id(
        &self,
        tenant: &TenantId,
        id: Uuid,
    ) -> Result<Option<Binding>, RepositoryError> {
        sqlx::query(&format!(
            "SELECT {BINDING_COLUMNS} FROM workload_identity_bindings \
             WHERE tenant_id = $1 AND id = $2"
        ))
        .bind(tenant.as_str())
        .bind(id)
        .fetch_optional(&self.pool)
        .await?
        .as_ref()
        .map(binding_from_row)
        .transpose()
    }

    async fn put_issuer(
        &self,
        tenant: &TenantId,
        spec: &IssuerSpec,
        actor: &str,
    ) -> Result<RegistryChange<Issuer>, RepositoryError> {
        let mut tx = self.pool.begin().await?;
        let before = sqlx::query(&format!(
            "SELECT {ISSUER_COLUMNS} FROM workload_identity_issuers \
             WHERE tenant_id = $1 AND issuer = $2 FOR UPDATE"
        ))
        .bind(tenant.as_str())
        .bind(&spec.issuer)
        .fetch_optional(&mut *tx)
        .await?
        .as_ref()
        .map(issuer_from_row)
        .transpose()?;
        let row = match &before {
            Some(old) => {
                sqlx::query(&format!(
                    "UPDATE workload_identity_issuers SET name = $2, jwks_url = $3, kind = $4, \
                     audience = $5, algorithms = $6, max_token_lifetime_seconds = $7, \
                     run_url_template = $8, status = $9, updated_at = now() \
                     WHERE id = $1 RETURNING {ISSUER_COLUMNS}"
                ))
                .bind(old.id)
                .bind(&spec.name)
                .bind(&spec.jwks_url)
                .bind(spec.kind.as_str())
                .bind(&spec.audience)
                .bind(&spec.algorithms)
                .bind(i32_of(spec.max_token_lifetime_seconds))
                .bind(&spec.run_url_template)
                .bind(spec.status.as_str())
                .fetch_one(&mut *tx)
                .await?
            }
            None => {
                sqlx::query(&format!(
                    "INSERT INTO workload_identity_issuers (id, tenant_id, name, issuer, \
                     jwks_url, kind, audience, algorithms, max_token_lifetime_seconds, \
                     run_url_template, status, created_by) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) \
                     RETURNING {ISSUER_COLUMNS}"
                ))
                .bind(Uuid::new_v4())
                .bind(tenant.as_str())
                .bind(&spec.name)
                .bind(&spec.issuer)
                .bind(&spec.jwks_url)
                .bind(spec.kind.as_str())
                .bind(&spec.audience)
                .bind(&spec.algorithms)
                .bind(i32_of(spec.max_token_lifetime_seconds))
                .bind(&spec.run_url_template)
                .bind(spec.status.as_str())
                .bind(actor)
                .fetch_one(&mut *tx)
                .await?
            }
        };
        let change = RegistryChange {
            before,
            after: Some(issuer_from_row(&row)?),
        };
        append_audit(
            &mut tx,
            &IdentityAuditRow::of_issuer(actor, IdentityAuditAction::IssuerPut, &change),
        )
        .await?;
        tx.commit().await?;
        Ok(change)
    }

    async fn delete_issuer(
        &self,
        tenant: &TenantId,
        issuer: &str,
        actor: &str,
    ) -> Result<Option<RegistryChange<Issuer>>, RepositoryError> {
        let mut tx = self.pool.begin().await?;
        let Some(row) = sqlx::query(&format!(
            "DELETE FROM workload_identity_issuers WHERE tenant_id = $1 AND issuer = $2 \
             RETURNING {ISSUER_COLUMNS}"
        ))
        .bind(tenant.as_str())
        .bind(issuer)
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(None);
        };
        let change = RegistryChange {
            before: Some(issuer_from_row(&row)?),
            after: None,
        };
        append_audit(
            &mut tx,
            &IdentityAuditRow::of_issuer(actor, IdentityAuditAction::IssuerDeleted, &change),
        )
        .await?;
        tx.commit().await?;
        Ok(Some(change))
    }

    async fn put_binding(
        &self,
        tenant: &TenantId,
        issuer_id: Uuid,
        spec: &BindingSpec,
        actor: &str,
    ) -> Result<RegistryChange<Binding>, RepositoryError> {
        let mut tx = self.pool.begin().await?;
        // The issuer is held while its binding changes, so it is not
        // deleted beneath it, and it must be the tenant's own.
        let owned = sqlx::query(
            "SELECT 1 FROM workload_identity_issuers WHERE id = $1 AND tenant_id = $2 FOR SHARE",
        )
        .bind(issuer_id)
        .bind(tenant.as_str())
        .fetch_optional(&mut *tx)
        .await?;
        if owned.is_none() {
            return Err(RepositoryError::NotFound(format!("issuer {issuer_id}")));
        }
        let before = sqlx::query(&format!(
            "SELECT {BINDING_COLUMNS} FROM workload_identity_bindings \
             WHERE issuer_id = $1 AND name = $2 FOR UPDATE"
        ))
        .bind(issuer_id)
        .bind(&spec.name)
        .fetch_optional(&mut *tx)
        .await?
        .as_ref()
        .map(binding_from_row)
        .transpose()?;
        let claims = serde_json::to_value(&spec.claim_matches)
            .map_err(|e| RepositoryError::Serialization(e.to_string()))?;
        let row = match &before {
            Some(old) => {
                sqlx::query(&format!(
                    "UPDATE workload_identity_bindings SET claim_matches = $2, \
                     allow_pull_request_refs = $3, profile_id = $4, security_context = $5, \
                     vault_paths = $6, token_ttl_seconds = $7, status = $8, \
                     revision = revision + 1, updated_at = now() \
                     WHERE id = $1 RETURNING {BINDING_COLUMNS}"
                ))
                .bind(old.id)
                .bind(&claims)
                .bind(spec.allow_pull_request_refs)
                .bind(spec.profile)
                .bind(&spec.security_context)
                .bind(&spec.vault_paths)
                .bind(i32_of(spec.token_ttl_seconds))
                .bind(spec.status.as_str())
                .fetch_one(&mut *tx)
                .await?
            }
            None => {
                sqlx::query(&format!(
                    "INSERT INTO workload_identity_bindings (id, issuer_id, tenant_id, name, \
                     claim_matches, allow_pull_request_refs, profile_id, security_context, \
                     vault_paths, token_ttl_seconds, status, revision, created_by) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, 1, $12) \
                     RETURNING {BINDING_COLUMNS}"
                ))
                .bind(Uuid::new_v4())
                .bind(issuer_id)
                .bind(tenant.as_str())
                .bind(&spec.name)
                .bind(&claims)
                .bind(spec.allow_pull_request_refs)
                .bind(spec.profile)
                .bind(&spec.security_context)
                .bind(&spec.vault_paths)
                .bind(i32_of(spec.token_ttl_seconds))
                .bind(spec.status.as_str())
                .bind(actor)
                .fetch_one(&mut *tx)
                .await?
            }
        };
        let change = RegistryChange {
            before,
            after: Some(binding_from_row(&row)?),
        };
        append_audit(
            &mut tx,
            &IdentityAuditRow::of_binding(actor, IdentityAuditAction::BindingPut, &change),
        )
        .await?;
        tx.commit().await?;
        Ok(change)
    }

    async fn delete_binding(
        &self,
        tenant: &TenantId,
        issuer_id: Uuid,
        name: &str,
        actor: &str,
    ) -> Result<Option<RegistryChange<Binding>>, RepositoryError> {
        let mut tx = self.pool.begin().await?;
        let Some(row) = sqlx::query(&format!(
            "DELETE FROM workload_identity_bindings \
             WHERE tenant_id = $1 AND issuer_id = $2 AND name = $3 RETURNING {BINDING_COLUMNS}"
        ))
        .bind(tenant.as_str())
        .bind(issuer_id)
        .bind(name)
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(None);
        };
        let change = RegistryChange {
            before: Some(binding_from_row(&row)?),
            after: None,
        };
        append_audit(
            &mut tx,
            &IdentityAuditRow::of_binding(actor, IdentityAuditAction::BindingDeleted, &change),
        )
        .await?;
        tx.commit().await?;
        Ok(Some(change))
    }
}

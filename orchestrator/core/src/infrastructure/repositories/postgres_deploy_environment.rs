// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Deploy environments and their runs' entries in PostgreSQL (Carbon
//! Forge ADR-0217 D3.9; AEGIS ADR-164 V1)
//!
//! Environments live in `deploy_environments`, entries in
//! `deploy_environment_entries` (migration 113). Every change of an
//! environment locks the row it replaces, writes the record and appends its
//! `admin_audit_log` row with the whole record before and after, in one
//! transaction. A put moves the environment's `revision` on by one.

use async_trait::async_trait;
use sqlx::postgres::{PgPool, PgRow};
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

use crate::domain::deploy_environment::{
    EntryStatus, EnvironmentAuditRow, EnvironmentEntry, EnvironmentRecord, EnvironmentRepository,
    EnvironmentSpec, CARD_CLAIM_SECONDS, ENVIRONMENT_DELETED_ACTION, ENVIRONMENT_PUT_ACTION,
};
use crate::domain::repository::RepositoryError;
use crate::domain::shared_kernel::TenantId;
use crate::domain::workload_identity::{RegistryChange, RegistryStatus};

const COLUMNS: &str = "id, tenant_id, name, reviewers, prevent_self_review, wait_minutes, \
     deploys_from, secret_paths, status, revision, created_by, created_at, updated_at";

const ENTRY_COLUMNS: &str = "tenant_id, execution_id, environment, environment_id, \
     environment_revision, state_name, requested_at, ready_at, approval_id, status, \
     reviewed_by, settled_at";

fn corrupt(what: &str) -> RepositoryError {
    RepositoryError::Serialization(format!("a stored environment's {what} is malformed"))
}

fn from_row(row: &PgRow) -> Result<EnvironmentRecord, RepositoryError> {
    let tenant: String = row.try_get("tenant_id")?;
    let status: String = row.try_get("status")?;
    let wait_minutes: i32 = row.try_get("wait_minutes")?;
    Ok(EnvironmentRecord {
        id: row.try_get("id")?,
        tenant_id: TenantId::new(tenant).map_err(|_| corrupt("tenant"))?,
        spec: EnvironmentSpec {
            name: row.try_get("name")?,
            reviewers: row.try_get("reviewers")?,
            prevent_self_review: row.try_get("prevent_self_review")?,
            wait_minutes: u32::try_from(wait_minutes).map_err(|_| corrupt("wait timer"))?,
            deploys_from: row.try_get("deploys_from")?,
            secret_paths: row.try_get("secret_paths")?,
            status: RegistryStatus::parse(&status).ok_or_else(|| corrupt("status"))?,
        },
        revision: row.try_get("revision")?,
        created_by: row.try_get("created_by")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn entry_from_row(row: &PgRow) -> Result<EnvironmentEntry, RepositoryError> {
    let tenant: String = row.try_get("tenant_id")?;
    let status: String = row.try_get("status")?;
    Ok(EnvironmentEntry {
        tenant_id: TenantId::new(tenant).map_err(|_| corrupt("entry's tenant"))?,
        execution_id: row.try_get("execution_id")?,
        environment: row.try_get("environment")?,
        environment_id: row.try_get("environment_id")?,
        revision: row.try_get("environment_revision")?,
        state_name: row.try_get("state_name")?,
        requested_at: row.try_get("requested_at")?,
        ready_at: row.try_get("ready_at")?,
        approval_id: row.try_get("approval_id")?,
        status: EntryStatus::parse(&status).ok_or_else(|| corrupt("entry's status"))?,
        reviewed_by: row.try_get("reviewed_by")?,
        settled_at: row.try_get("settled_at")?,
    })
}

async fn append_audit(
    tx: &mut Transaction<'_, Postgres>,
    row: &EnvironmentAuditRow,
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

pub struct PostgresEnvironmentRepository {
    pool: PgPool,
}

impl PostgresEnvironmentRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl EnvironmentRepository for PostgresEnvironmentRepository {
    async fn list(&self, tenant: &TenantId) -> Result<Vec<EnvironmentRecord>, RepositoryError> {
        sqlx::query(&format!(
            "SELECT {COLUMNS} FROM deploy_environments WHERE tenant_id = $1 ORDER BY name"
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
    ) -> Result<Option<EnvironmentRecord>, RepositoryError> {
        sqlx::query(&format!(
            "SELECT {COLUMNS} FROM deploy_environments WHERE tenant_id = $1 AND name = $2"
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
        spec: &EnvironmentSpec,
        actor: &str,
    ) -> Result<RegistryChange<EnvironmentRecord>, RepositoryError> {
        let wait_minutes =
            i32::try_from(spec.wait_minutes).map_err(|_| corrupt("new wait timer"))?;
        let mut tx = self.pool.begin().await?;
        let before = sqlx::query(&format!(
            "SELECT {COLUMNS} FROM deploy_environments \
             WHERE tenant_id = $1 AND name = $2 FOR UPDATE"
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
                    "UPDATE deploy_environments SET reviewers = $2, prevent_self_review = $3, \
                     wait_minutes = $4, deploys_from = $5, secret_paths = $6, status = $7, \
                     revision = revision + 1, updated_at = now() \
                     WHERE id = $1 RETURNING {COLUMNS}"
                ))
                .bind(old.id)
                .bind(&spec.reviewers)
                .bind(spec.prevent_self_review)
                .bind(wait_minutes)
                .bind(&spec.deploys_from)
                .bind(&spec.secret_paths)
                .bind(spec.status.as_str())
                .fetch_one(&mut *tx)
                .await?
            }
            None => {
                sqlx::query(&format!(
                    "INSERT INTO deploy_environments (id, tenant_id, name, reviewers, \
                     prevent_self_review, wait_minutes, deploys_from, secret_paths, status, \
                     revision, created_by) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 1, $10) \
                     RETURNING {COLUMNS}"
                ))
                .bind(Uuid::new_v4())
                .bind(tenant.as_str())
                .bind(&spec.name)
                .bind(&spec.reviewers)
                .bind(spec.prevent_self_review)
                .bind(wait_minutes)
                .bind(&spec.deploys_from)
                .bind(&spec.secret_paths)
                .bind(spec.status.as_str())
                .bind(actor)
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
            &EnvironmentAuditRow::of(actor, ENVIRONMENT_PUT_ACTION, &change),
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
    ) -> Result<Option<RegistryChange<EnvironmentRecord>>, RepositoryError> {
        let mut tx = self.pool.begin().await?;
        let Some(row) = sqlx::query(&format!(
            "DELETE FROM deploy_environments WHERE tenant_id = $1 AND name = $2 \
             RETURNING {COLUMNS}"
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
            &EnvironmentAuditRow::of(actor, ENVIRONMENT_DELETED_ACTION, &change),
        )
        .await?;
        tx.commit().await?;
        Ok(Some(change))
    }

    async fn arrive(
        &self,
        arriving: &EnvironmentEntry,
    ) -> Result<(EnvironmentEntry, bool), RepositoryError> {
        // The row comes back only to the caller who raises the card: the one
        // who made the entry, or who took over a card nobody raised.
        let raising = sqlx::query(&format!(
            "INSERT INTO deploy_environment_entries AS e (tenant_id, execution_id, environment, \
             environment_id, environment_revision, state_name, requested_at, ready_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
             ON CONFLICT (tenant_id, execution_id, environment) \
             DO UPDATE SET card_claimed_at = now() \
             WHERE e.status = 'waiting' AND e.approval_id IS NULL \
             AND e.card_claimed_at <= now() - make_interval(secs => $9) \
             RETURNING {ENTRY_COLUMNS}"
        ))
        .bind(arriving.tenant_id.as_str())
        .bind(arriving.execution_id)
        .bind(&arriving.environment)
        .bind(arriving.environment_id)
        .bind(arriving.revision)
        .bind(&arriving.state_name)
        .bind(arriving.requested_at)
        .bind(arriving.ready_at)
        .bind(CARD_CLAIM_SECONDS as f64)
        .fetch_optional(&self.pool)
        .await?;
        if let Some(row) = raising {
            return Ok((entry_from_row(&row)?, true));
        }
        let entry = self
            .entry(
                &arriving.tenant_id,
                arriving.execution_id,
                &arriving.environment,
            )
            .await?
            .ok_or_else(|| corrupt("entry"))?;
        Ok((entry, false))
    }

    async fn entry(
        &self,
        tenant: &TenantId,
        run: Uuid,
        environment: &str,
    ) -> Result<Option<EnvironmentEntry>, RepositoryError> {
        sqlx::query(&format!(
            "SELECT {ENTRY_COLUMNS} FROM deploy_environment_entries \
             WHERE tenant_id = $1 AND execution_id = $2 AND environment = $3"
        ))
        .bind(tenant.as_str())
        .bind(run)
        .bind(environment)
        .fetch_optional(&self.pool)
        .await?
        .as_ref()
        .map(entry_from_row)
        .transpose()
    }

    async fn card_raised(
        &self,
        tenant: &TenantId,
        run: Uuid,
        environment: &str,
        approval: Uuid,
    ) -> Result<(), RepositoryError> {
        sqlx::query(
            "UPDATE deploy_environment_entries SET approval_id = $4 \
             WHERE tenant_id = $1 AND execution_id = $2 AND environment = $3 \
             AND status = 'waiting'",
        )
        .bind(tenant.as_str())
        .bind(run)
        .bind(environment)
        .bind(approval)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn settle(
        &self,
        tenant: &TenantId,
        run: Uuid,
        environment: &str,
        status: EntryStatus,
        reviewed_by: Option<&str>,
    ) -> Result<Option<EnvironmentEntry>, RepositoryError> {
        sqlx::query(
            "UPDATE deploy_environment_entries \
             SET status = $4, reviewed_by = $5, settled_at = now() \
             WHERE tenant_id = $1 AND execution_id = $2 AND environment = $3 \
             AND status = 'waiting'",
        )
        .bind(tenant.as_str())
        .bind(run)
        .bind(environment)
        .bind(status.as_str())
        .bind(reviewed_by)
        .execute(&self.pool)
        .await?;
        self.entry(tenant, run, environment).await
    }

    async fn history(
        &self,
        tenant: &TenantId,
        environment: &str,
        limit: i64,
    ) -> Result<Vec<EnvironmentEntry>, RepositoryError> {
        sqlx::query(&format!(
            "SELECT {ENTRY_COLUMNS} FROM deploy_environment_entries \
             WHERE tenant_id = $1 AND environment = $2 AND status = 'entered' \
             ORDER BY settled_at DESC LIMIT $3"
        ))
        .bind(tenant.as_str())
        .bind(environment)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(entry_from_row)
        .collect()
    }
}

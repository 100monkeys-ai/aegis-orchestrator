// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The records that own vault entries, read from PostgreSQL for the orphan
//! reconciliation ([`crate::application::vault_orphans`]).

use async_trait::async_trait;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::application::vault_orphans::{RunState, VaultOwners};

/// The organisation tenants: every tenant row that is not a person's
/// (`u-…`) or a team's (`t-…`), whose secrets live in the realm's mount.
pub const ORGANISATION_TENANTS_SQL: &str = "SELECT slug FROM tenants \
     WHERE slug NOT LIKE 'u-%' AND slug NOT LIKE 't-%' ORDER BY slug";
pub const BINDING_EXISTS_SQL: &str =
    "SELECT EXISTS (SELECT 1 FROM credential_bindings WHERE id = $1)";
pub const RUN_STATUS_SQL: &str = "SELECT status FROM workflow_executions WHERE id = $1";
pub const WEBHOOK_SOURCE_EXISTS_SQL: &str =
    "SELECT EXISTS (SELECT 1 FROM webhook_sources WHERE tenant_id = $1 AND name = $2 \
     AND secret_id IS NOT DISTINCT FROM $3)";

pub struct PgVaultOwners {
    pool: PgPool,
}

impl PgVaultOwners {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl VaultOwners for PgVaultOwners {
    async fn organisation_tenants(&self) -> anyhow::Result<Vec<String>> {
        Ok(sqlx::query(ORGANISATION_TENANTS_SQL)
            .fetch_all(&self.pool)
            .await?
            .iter()
            .map(|r| r.get::<String, _>("slug"))
            .collect())
    }

    async fn credential_binding_exists(&self, id: Uuid) -> anyhow::Result<bool> {
        Ok(sqlx::query_scalar(BINDING_EXISTS_SQL)
            .bind(id)
            .fetch_one(&self.pool)
            .await?)
    }

    async fn run_state(&self, id: Uuid) -> anyhow::Result<RunState> {
        let status: Option<String> = sqlx::query_scalar(RUN_STATUS_SQL)
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(match status.as_deref() {
            None => RunState::Missing,
            Some("completed" | "failed" | "cancelled") => RunState::Finished,
            Some(_) => RunState::Unfinished,
        })
    }

    async fn webhook_source_exists(
        &self,
        tenant: &str,
        name: &str,
        secret_id: Option<Uuid>,
    ) -> anyhow::Result<bool> {
        Ok(sqlx::query_scalar(WEBHOOK_SOURCE_EXISTS_SQL)
            .bind(tenant)
            .bind(name)
            .bind(secret_id)
            .fetch_one(&self.pool)
            .await?)
    }
}

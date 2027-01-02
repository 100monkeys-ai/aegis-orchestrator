// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A person closes their account, and can take it back
//!
//! Closing marks the person's own tenant deleted, which revokes its edges, and
//! ends the person's API keys and connected clients. What the tenant holds,
//! its secrets included, is erased when its time to be restored is over
//! ([`tenant_erasure`](super::tenant_erasure)).
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure
//! - **Purpose:** The state of a person's own tenant while their account closes

use std::sync::Arc;

use anyhow::Context;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::PgPool;

use crate::domain::repository::TenantRepository;
use crate::domain::tenancy::TenantStatus;
use crate::domain::tenant::TenantId;

/// How a person's own tenant stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountState {
    Open,
    Suspended,
    /// Closed at this time, and not erased yet or erased.
    Closed(DateTime<Utc>),
}

#[async_trait]
pub trait AccountTenants: Send + Sync {
    /// `None` when the person has no tenant.
    async fn state(&self, tenant: &TenantId) -> anyhow::Result<Option<AccountState>>;
    /// Close the account of `sub`, whose own tenant is `tenant`.
    async fn close(&self, tenant: &TenantId, sub: &str) -> anyhow::Result<()>;
    /// Open the account again when it closed after `closed_after`. False when
    /// it did not.
    async fn reopen(&self, tenant: &TenantId, closed_after: DateTime<Utc>) -> anyhow::Result<bool>;
}

pub struct PgAccountTenants {
    pool: PgPool,
    tenants: Arc<dyn TenantRepository>,
}

impl PgAccountTenants {
    pub fn new(pool: PgPool, tenants: Arc<dyn TenantRepository>) -> Self {
        Self { pool, tenants }
    }
}

#[async_trait]
impl AccountTenants for PgAccountTenants {
    async fn state(&self, tenant: &TenantId) -> anyhow::Result<Option<AccountState>> {
        let row: Option<(String, Option<DateTime<Utc>>, DateTime<Utc>)> = sqlx::query_as(
            "SELECT status::text, deleted_at, updated_at FROM tenants WHERE slug = $1",
        )
        .bind(tenant.as_str())
        .fetch_optional(&self.pool)
        .await
        .context("the account's tenant could not be read")?;
        Ok(
            row.map(|(status, deleted_at, updated_at)| match status.as_str() {
                "deleted" => AccountState::Closed(deleted_at.unwrap_or(updated_at)),
                "suspended" => AccountState::Suspended,
                _ => AccountState::Open,
            }),
        )
    }

    async fn close(&self, tenant: &TenantId, sub: &str) -> anyhow::Result<()> {
        // What acts for the person without them goes first: a close that
        // stops here is asked for again.
        let mut tx = self.pool.begin().await?;
        sqlx::query("UPDATE api_keys SET status = 'revoked' WHERE user_id = $1")
            .bind(sub)
            .execute(&mut *tx)
            .await
            .context("the person's API keys could not be revoked")?;
        sqlx::query(
            "UPDATE mcp_connections SET revoked_at = NOW() \
             WHERE user_id = $1 AND revoked_at IS NULL",
        )
        .bind(sub)
        .execute(&mut *tx)
        .await
        .context("the person's connected clients could not be revoked")?;
        tx.commit().await?;
        self.tenants
            .update_status(tenant, &TenantStatus::Deleted)
            .await
            .context("the account's tenant could not be closed")
    }

    async fn reopen(&self, tenant: &TenantId, closed_after: DateTime<Utc>) -> anyhow::Result<bool> {
        let opened = sqlx::query(
            "UPDATE tenants SET status = 'active', deleted_at = NULL, updated_at = NOW() \
             WHERE slug = $1 AND status = 'deleted' AND deleted_at > $2",
        )
        .bind(tenant.as_str())
        .bind(closed_after)
        .execute(&self.pool)
        .await
        .context("the account's tenant could not be opened again")?;
        Ok(opened.rows_affected() == 1)
    }
}

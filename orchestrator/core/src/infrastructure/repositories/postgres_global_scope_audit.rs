// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The global-write audit sinks (AEGIS security-audits/020)
//!
//! [`PostgresGlobalScopeAuditSink`] appends a [`GlobalScopeAuditRow`] to
//! `admin_audit_log` (migration 003), `before_state` null;
//! [`InMemoryGlobalScopeAuditSink`] keeps the rows in process, for tests and
//! for a daemon run without a database.

use async_trait::async_trait;
use sqlx::postgres::PgPool;
use tokio::sync::RwLock;

use crate::domain::global_scope::{GlobalScopeAuditRow, GlobalScopeAuditSink};

/// Appends global-write audit rows to `admin_audit_log`.
pub struct PostgresGlobalScopeAuditSink {
    pool: PgPool,
}

impl PostgresGlobalScopeAuditSink {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl GlobalScopeAuditSink for PostgresGlobalScopeAuditSink {
    async fn append(&self, row: &GlobalScopeAuditRow) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO admin_audit_log (actor_id, action, target_resource, before_state, after_state) \
             VALUES ($1, $2, $3, NULL, $4)",
        )
        .bind(&row.actor_id)
        .bind(row.action.as_str())
        .bind(&row.target_resource)
        .bind(&row.after_state)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

/// Keeps global-write audit rows in process.
#[derive(Default)]
pub struct InMemoryGlobalScopeAuditSink {
    rows: RwLock<Vec<GlobalScopeAuditRow>>,
}

impl InMemoryGlobalScopeAuditSink {
    pub fn new() -> Self {
        Self::default()
    }

    /// The rows appended so far, in order.
    pub async fn rows(&self) -> Vec<GlobalScopeAuditRow> {
        self.rows.read().await.clone()
    }
}

#[async_trait]
impl GlobalScopeAuditSink for InMemoryGlobalScopeAuditSink {
    async fn append(&self, row: &GlobalScopeAuditRow) -> anyhow::Result<()> {
        self.rows.write().await.push(row.clone());
        Ok(())
    }
}

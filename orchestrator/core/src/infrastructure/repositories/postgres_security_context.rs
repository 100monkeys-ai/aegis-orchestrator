// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Security contexts in PostgreSQL (AEGIS DEC-168 C2)
//!
//! The orchestrator's one store of security contexts, the table
//! `security_contexts`, shared by every node of the database.
//!
//! - **Globals** (`tenant_id` null) are `config` rows, the contexts of
//!   `spec.security_contexts` in the configuration file and the global
//!   configuration layer, which
//!   [`PostgresSecurityContextRepository::sync_config`] writes at start and
//!   removes once no longer declared, or `builtin` rows. The
//!   [`SecurityContextRepository`] methods read and write globals only.
//! - **A tenant's own contexts** (`source = api`) are read by that tenant
//!   alone ([`SecurityContextRepository::find_for_tenant`]) and are never
//!   touched by the sync. Their name may not start with a reserved global
//!   prefix nor equal a global's name (DEC-168 Q1), and a global that takes
//!   the name later is the one used, so a tenant's context never stands in
//!   for a global one.
//! - **A context this node could not read** is closed in this node's memory
//!   ([`PostgresSecurityContextRepository::closing`]). It is asked first, and
//!   refused with its reason; its row stays, because the other nodes use it.
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure
//! - **Purpose:** The PostgreSQL implementation of the security context
//!   repository

use std::collections::{BTreeMap, HashMap};

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::{postgres::PgRow, PgPool, Row};
use uuid::Uuid;

use crate::domain::node_config::{ClosedContext, SharedContexts};
use crate::domain::security_context::repository::SecurityContextRepository;
use crate::domain::security_context::{Capability, SecurityContext, SecurityContextMetadata};
use crate::domain::shared_kernel::TenantId;

/// The global name prefixes a tenant's own context may not take (DEC-168
/// C2 "Names", Q1).
pub const RESERVED_GLOBAL_PREFIXES: [&str; 3] = ["zaru-", "aegis-system-", "aegis-tenant-"];

const COLUMNS: &str =
    "name, description, capabilities, deny_list, created_at, updated_at, version";

/// Where a context row came from (DEC-168 C2 "Sources").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextSource {
    Builtin,
    Config,
    Api,
}

impl ContextSource {
    fn parse(value: &str) -> Result<Self> {
        match value {
            "builtin" => Ok(Self::Builtin),
            "config" => Ok(Self::Config),
            "api" => Ok(Self::Api),
            other => Err(anyhow!("unknown security context source '{other}'")),
        }
    }
}

/// What one start's sync did, each list by name.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ConfigSyncReport {
    /// Declared contexts written: new, or with a changed definition.
    pub written: Vec<String>,
    /// Contexts removed because the configuration no longer declares them.
    pub removed: Vec<String>,
}

pub struct PostgresSecurityContextRepository {
    pool: PgPool,
    closed: HashMap<String, ClosedContext>,
}

impl PostgresSecurityContextRepository {
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            closed: HashMap::new(),
        }
    }

    /// Close the contexts this node could not read: a lookup of such a name
    /// is refused with the [`ClosedContext`] itself, whatever the table
    /// holds, and the sync keeps its row.
    pub fn closing(mut self, closed: Vec<ClosedContext>) -> Self {
        self.closed
            .extend(closed.into_iter().map(|c| (c.name.clone(), c)));
        self
    }

    fn refuse_closed(&self, name: &str) -> Result<()> {
        match self.closed.get(name) {
            Some(closed) => Err(closed.clone().into()),
            None => Ok(()),
        }
    }

    /// The contexts of `rows` that are not closed on this node.
    fn open_contexts(&self, rows: &[PgRow]) -> Result<Vec<SecurityContext>> {
        let mut contexts = rows
            .iter()
            .map(row_to_context)
            .collect::<Result<Vec<_>>>()?;
        contexts.retain(|context| !self.closed.contains_key(&context.name));
        Ok(contexts)
    }

    /// Make the global `config` rows equal to `declared`, in one
    /// transaction: write each declared context (its `version` moves only
    /// when its definition changed) and remove every `config` row that is
    /// neither declared nor closed on this node. Built-in rows and tenants'
    /// rows are never touched.
    ///
    /// `shared` says how much of the set this start could read: a set read
    /// in part removes nothing, one not read at all changes nothing.
    pub async fn sync_config(
        &self,
        declared: &[SecurityContext],
        shared: SharedContexts,
    ) -> Result<ConfigSyncReport> {
        let mut report = ConfigSyncReport::default();
        if shared == SharedContexts::Unread {
            return Ok(report);
        }
        // By name: of two with one name the last counts, as in memory.
        let declared: BTreeMap<&str, &SecurityContext> = declared
            .iter()
            .map(|context| (context.name.as_str(), context))
            .collect();

        let mut tx = self.pool.begin().await?;
        // One start at a time, so two nodes' sets never mix. Reads go on.
        sqlx::query("LOCK TABLE security_contexts IN SHARE ROW EXCLUSIVE MODE")
            .execute(&mut *tx)
            .await?;
        for context in declared.values() {
            let written: Option<String> = sqlx::query_scalar(
                "INSERT INTO security_contexts \
                     (id, tenant_id, name, description, capabilities, deny_list, source) \
                 VALUES ($1, NULL, $2, $3, $4, $5, 'config') \
                 ON CONFLICT (name) WHERE tenant_id IS NULL DO UPDATE SET \
                     description = EXCLUDED.description, \
                     capabilities = EXCLUDED.capabilities, \
                     deny_list = EXCLUDED.deny_list, \
                     source = 'config', \
                     updated_at = now(), \
                     version = security_contexts.version + 1 \
                 WHERE security_contexts.description IS DISTINCT FROM EXCLUDED.description \
                    OR security_contexts.capabilities IS DISTINCT FROM EXCLUDED.capabilities \
                    OR security_contexts.deny_list IS DISTINCT FROM EXCLUDED.deny_list \
                    OR security_contexts.source IS DISTINCT FROM 'config' \
                 RETURNING name",
            )
            .bind(Uuid::new_v4())
            .bind(&context.name)
            .bind(&context.description)
            .bind(serde_json::to_value(&context.capabilities)?)
            .bind(serde_json::to_value(&context.deny_list)?)
            .fetch_optional(&mut *tx)
            .await
            .with_context(|| format!("write security context '{}'", context.name))?;
            report.written.extend(written);
        }
        if shared == SharedContexts::Whole {
            let kept: Vec<String> = declared
                .keys()
                .map(|name| name.to_string())
                .chain(self.closed.keys().cloned())
                .collect();
            report.removed = sqlx::query_scalar(
                "DELETE FROM security_contexts \
                 WHERE tenant_id IS NULL AND source = 'config' AND NOT (name = ANY($1)) \
                 RETURNING name",
            )
            .bind(&kept)
            .fetch_all(&mut *tx)
            .await
            .context("remove undeclared security contexts")?;
            report.removed.sort();
        }
        tx.commit().await?;
        Ok(report)
    }

    /// Write a tenant's own context (`source = api`), one for each name.
    /// Refused when its name takes a reserved global prefix or is a
    /// global's, one closed on this node included (DEC-168 Q1).
    pub async fn save_tenant_context(
        &self,
        tenant: &TenantId,
        context: SecurityContext,
    ) -> Result<()> {
        if let Some(prefix) = RESERVED_GLOBAL_PREFIXES
            .iter()
            .find(|prefix| context.name.starts_with(**prefix))
        {
            return Err(anyhow!(
                "a tenant's security context may not use the reserved prefix '{prefix}'"
            ));
        }
        let mut tx = self.pool.begin().await?;
        let global: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM security_contexts \
             WHERE tenant_id IS NULL AND name = $1)",
        )
        .bind(&context.name)
        .fetch_one(&mut *tx)
        .await?;
        if global || self.closed.contains_key(&context.name) {
            return Err(anyhow!(
                "a tenant's security context may not take the global name '{}'",
                context.name
            ));
        }
        sqlx::query(
            "INSERT INTO security_contexts \
                 (id, tenant_id, name, description, capabilities, deny_list, source) \
             VALUES ($1, $2, $3, $4, $5, $6, 'api') \
             ON CONFLICT (tenant_id, name) WHERE tenant_id IS NOT NULL DO UPDATE SET \
                 description = EXCLUDED.description, \
                 capabilities = EXCLUDED.capabilities, \
                 deny_list = EXCLUDED.deny_list, \
                 updated_at = now(), \
                 version = security_contexts.version + 1",
        )
        .bind(Uuid::new_v4())
        .bind(tenant.as_str())
        .bind(&context.name)
        .bind(&context.description)
        .bind(serde_json::to_value(&context.capabilities)?)
        .bind(serde_json::to_value(&context.deny_list)?)
        .execute(&mut *tx)
        .await
        .with_context(|| format!("save tenant security context '{}'", context.name))?;
        tx.commit().await?;
        Ok(())
    }

    /// The source of the row `name` has in `tenant` (`None`: the global).
    pub async fn source_of(
        &self,
        tenant: Option<&TenantId>,
        name: &str,
    ) -> Result<Option<ContextSource>> {
        let source: Option<String> = sqlx::query_scalar(
            "SELECT source FROM security_contexts \
             WHERE tenant_id IS NOT DISTINCT FROM $1 AND name = $2",
        )
        .bind(tenant.map(TenantId::as_str))
        .bind(name)
        .fetch_optional(&self.pool)
        .await?;
        source.as_deref().map(ContextSource::parse).transpose()
    }
}

fn row_to_context(row: &PgRow) -> Result<SecurityContext> {
    let capabilities: Vec<Capability> =
        serde_json::from_value(row.try_get::<serde_json::Value, _>("capabilities")?)
            .context("a stored security context's capabilities")?;
    let deny_list: Vec<String> =
        serde_json::from_value(row.try_get::<serde_json::Value, _>("deny_list")?)
            .context("a stored security context's deny list")?;
    let version: i32 = row.try_get("version")?;
    Ok(SecurityContext {
        name: row.try_get("name")?,
        description: row.try_get("description")?,
        capabilities,
        deny_list,
        metadata: SecurityContextMetadata {
            created_at: row.try_get::<DateTime<Utc>, _>("created_at")?,
            updated_at: row.try_get::<DateTime<Utc>, _>("updated_at")?,
            version: u32::try_from(version).unwrap_or(1),
        },
    })
}

#[async_trait]
impl SecurityContextRepository for PostgresSecurityContextRepository {
    /// The global context `name` names; a tenant's own is never returned
    /// here.
    async fn find_by_name(&self, name: &str) -> Result<Option<SecurityContext>> {
        self.refuse_closed(name)?;
        let row = sqlx::query(&format!(
            "SELECT {COLUMNS} FROM security_contexts WHERE tenant_id IS NULL AND name = $1"
        ))
        .bind(name)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(row_to_context).transpose()
    }

    /// Write a global `config` context by name; its `version` moves on an
    /// update.
    async fn save(&self, context: SecurityContext) -> Result<()> {
        sqlx::query(
            "INSERT INTO security_contexts \
                 (id, tenant_id, name, description, capabilities, deny_list, source) \
             VALUES ($1, NULL, $2, $3, $4, $5, 'config') \
             ON CONFLICT (name) WHERE tenant_id IS NULL DO UPDATE SET \
                 description = EXCLUDED.description, \
                 capabilities = EXCLUDED.capabilities, \
                 deny_list = EXCLUDED.deny_list, \
                 updated_at = now(), \
                 version = security_contexts.version + 1",
        )
        .bind(Uuid::new_v4())
        .bind(&context.name)
        .bind(&context.description)
        .bind(serde_json::to_value(&context.capabilities)?)
        .bind(serde_json::to_value(&context.deny_list)?)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The global contexts, by name.
    async fn list_all(&self) -> Result<Vec<SecurityContext>> {
        let rows = sqlx::query(&format!(
            "SELECT {COLUMNS} FROM security_contexts WHERE tenant_id IS NULL ORDER BY name"
        ))
        .fetch_all(&self.pool)
        .await?;
        self.open_contexts(&rows)
    }

    /// Delete the global context `name` names.
    async fn delete(&self, name: &str) -> Result<bool> {
        let deleted =
            sqlx::query("DELETE FROM security_contexts WHERE tenant_id IS NULL AND name = $1")
                .bind(name)
                .execute(&self.pool)
                .await?;
        Ok(deleted.rows_affected() > 0)
    }

    /// The global of this name, else the tenant's own.
    async fn find_for_tenant(
        &self,
        tenant: &TenantId,
        name: &str,
    ) -> Result<Option<SecurityContext>> {
        self.refuse_closed(name)?;
        let row = sqlx::query(&format!(
            "SELECT {COLUMNS} FROM security_contexts \
             WHERE name = $2 AND (tenant_id = $1 OR tenant_id IS NULL) \
             ORDER BY tenant_id NULLS FIRST LIMIT 1"
        ))
        .bind(tenant.as_str())
        .bind(name)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(row_to_context).transpose()
    }

    /// The globals and the tenant's own, by name, one for each name.
    async fn list_for_tenant(&self, tenant: &TenantId) -> Result<Vec<SecurityContext>> {
        let rows = sqlx::query(&format!(
            "SELECT DISTINCT ON (name) {COLUMNS} FROM security_contexts \
             WHERE tenant_id = $1 OR tenant_id IS NULL \
             ORDER BY name, tenant_id NULLS FIRST"
        ))
        .bind(tenant.as_str())
        .fetch_all(&self.pool)
        .await?;
        self.open_contexts(&rows)
    }
}

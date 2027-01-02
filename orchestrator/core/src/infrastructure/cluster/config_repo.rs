// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # PostgreSQL Config Layer Repository (ADR-060)
//!
//! Implements `ConfigLayerRepository` with hierarchical merge semantics.

use crate::domain::cluster::{
    ConfigLayerRepository, ConfigScope, ConfigSnapshot, ConfigType, MergedConfig, NodeId,
};
use crate::domain::node_config_versions::merge_layer;
use crate::infrastructure::admin_audit::append_admin_audit;
use async_trait::async_trait;
use sha2::{Digest, Sha256};
use sqlx::postgres::PgPool;
use sqlx::Row;
use std::sync::Arc;

pub struct PgConfigLayerRepository {
    pool: Arc<PgPool>,
}

impl PgConfigLayerRepository {
    pub fn new(pool: Arc<PgPool>) -> Self {
        Self { pool }
    }

    fn compute_version(payload: &serde_json::Value) -> String {
        let serialized = serde_json::to_string(payload).unwrap_or_default();
        let hash = Sha256::digest(serialized.as_bytes());
        hex::encode(hash)
    }

    fn scope_to_str(scope: &ConfigScope) -> &'static str {
        match scope {
            ConfigScope::Global => "global",
            ConfigScope::Tenant => "tenant",
            ConfigScope::Node => "node",
        }
    }

    fn str_to_scope(s: &str) -> ConfigScope {
        match s {
            "global" => ConfigScope::Global,
            "tenant" => ConfigScope::Tenant,
            "node" => ConfigScope::Node,
            _ => ConfigScope::Global,
        }
    }

    fn type_to_str(ct: &ConfigType) -> &'static str {
        match ct {
            ConfigType::AegisConfig => "aegis-config",
            ConfigType::RuntimeRegistry => "runtime-registry",
        }
    }

    fn str_to_type(s: &str) -> ConfigType {
        match s {
            "aegis-config" => ConfigType::AegisConfig,
            "runtime-registry" => ConfigType::RuntimeRegistry,
            _ => ConfigType::AegisConfig,
        }
    }
}

#[async_trait]
impl ConfigLayerRepository for PgConfigLayerRepository {
    async fn get_layer(
        &self,
        scope: &ConfigScope,
        scope_key: &str,
        config_type: &ConfigType,
    ) -> anyhow::Result<Option<ConfigSnapshot>> {
        let row = sqlx::query(
            r#"
            SELECT scope, scope_key, config_type, config_payload, config_version, updated_at
            FROM config_layers
            WHERE scope = $1 AND scope_key = $2 AND config_type = $3
            "#,
        )
        .bind(Self::scope_to_str(scope))
        .bind(scope_key)
        .bind(Self::type_to_str(config_type))
        .fetch_optional(self.pool.as_ref())
        .await?;

        Ok(row.map(|r| {
            let scope_str: String = r.get("scope");
            let type_str: String = r.get("config_type");
            ConfigSnapshot {
                scope: Self::str_to_scope(&scope_str),
                scope_key: r.get("scope_key"),
                config_type: Self::str_to_type(&type_str),
                payload: r.get("config_payload"),
                version: r.get("config_version"),
                updated_at: r.get("updated_at"),
            }
        }))
    }

    async fn upsert_layer(
        &self,
        scope: &ConfigScope,
        scope_key: &str,
        config_type: &ConfigType,
        payload: serde_json::Value,
    ) -> anyhow::Result<ConfigSnapshot> {
        let version = Self::compute_version(&payload);
        let row = sqlx::query(
            r#"
            INSERT INTO config_layers (scope, scope_key, config_type, config_payload, config_version, updated_at)
            VALUES ($1, $2, $3, $4, $5, NOW())
            ON CONFLICT (scope, scope_key, config_type) DO UPDATE SET
                config_payload = EXCLUDED.config_payload,
                config_version = EXCLUDED.config_version,
                updated_at = NOW()
            RETURNING scope, scope_key, config_type, config_payload, config_version, updated_at
            "#,
        )
        .bind(Self::scope_to_str(scope))
        .bind(scope_key)
        .bind(Self::type_to_str(config_type))
        .bind(&payload)
        .bind(&version)
        .fetch_one(self.pool.as_ref())
        .await?;

        let scope_str: String = row.get("scope");
        let type_str: String = row.get("config_type");
        Ok(ConfigSnapshot {
            scope: Self::str_to_scope(&scope_str),
            scope_key: row.get("scope_key"),
            config_type: Self::str_to_type(&type_str),
            payload: row.get("config_payload"),
            version: row.get("config_version"),
            updated_at: row.get("updated_at"),
        })
    }

    async fn get_merged_config(
        &self,
        node_id: &NodeId,
        tenant_id: Option<&str>,
        config_type: &ConfigType,
    ) -> anyhow::Result<MergedConfig> {
        let mut merged = serde_json::Value::Object(serde_json::Map::new());

        if let Some(global) = self
            .get_layer(&ConfigScope::Global, "", config_type)
            .await?
        {
            merge_layer(&mut merged, &global.payload);
        }
        if let Some(tid) = tenant_id {
            if let Some(tenant) = self
                .get_layer(&ConfigScope::Tenant, tid, config_type)
                .await?
            {
                merge_layer(&mut merged, &tenant.payload);
            }
        }
        if let Some(node) = self
            .get_layer(&ConfigScope::Node, &node_id.to_string(), config_type)
            .await?
        {
            merge_layer(&mut merged, &node.payload);
        }

        let version = Self::compute_version(&merged);
        Ok(MergedConfig {
            payload: merged,
            version,
        })
    }

    async fn list_layers(&self, config_type: &ConfigType) -> anyhow::Result<Vec<ConfigSnapshot>> {
        let rows = sqlx::query(
            r#"
            SELECT scope, scope_key, config_type, config_payload, config_version, updated_at
            FROM config_layers
            WHERE config_type = $1
            ORDER BY scope, scope_key
            "#,
        )
        .bind(Self::type_to_str(config_type))
        .fetch_all(self.pool.as_ref())
        .await?;

        Ok(rows
            .iter()
            .map(|r| {
                let scope_str: String = r.get("scope");
                let type_str: String = r.get("config_type");
                ConfigSnapshot {
                    scope: Self::str_to_scope(&scope_str),
                    scope_key: r.get("scope_key"),
                    config_type: Self::str_to_type(&type_str),
                    payload: r.get("config_payload"),
                    version: r.get("config_version"),
                    updated_at: r.get("updated_at"),
                }
            })
            .collect())
    }

    async fn delete_layer(
        &self,
        scope: &ConfigScope,
        scope_key: &str,
        config_type: &ConfigType,
    ) -> anyhow::Result<bool> {
        let result = sqlx::query(
            r#"
            DELETE FROM config_layers
            WHERE scope = $1 AND scope_key = $2 AND config_type = $3
            "#,
        )
        .bind(Self::scope_to_str(scope))
        .bind(scope_key)
        .bind(Self::type_to_str(config_type))
        .execute(self.pool.as_ref())
        .await?;

        Ok(result.rows_affected() > 0)
    }
}

impl PgConfigLayerRepository {
    /// Store a layer for `actor`, an operator, in the place of its version
    /// `over`, or as the first when `over` is `None`. Answers `None`, with
    /// nothing stored, when that is not the version held.
    ///
    /// The change's `admin_audit_log` row is written in the same transaction
    /// (AEGIS ADR-073, clause 10), so neither is kept without the other. The
    /// row holds each version and the names of the fields that differ, never
    /// a value: a layer may hold a credential, and every operator role reads
    /// the log.
    pub async fn replace_layer_as(
        &self,
        scope: &ConfigScope,
        scope_key: &str,
        config_type: &ConfigType,
        payload: serde_json::Value,
        over: Option<&str>,
        actor: &str,
    ) -> anyhow::Result<Option<ConfigSnapshot>> {
        let version = Self::compute_version(&payload);
        let mut tx = self.pool.begin().await?;
        let held = sqlx::query(
            r#"
            SELECT config_payload, config_version
            FROM config_layers
            WHERE scope = $1 AND scope_key = $2 AND config_type = $3
            FOR UPDATE
            "#,
        )
        .bind(Self::scope_to_str(scope))
        .bind(scope_key)
        .bind(Self::type_to_str(config_type))
        .fetch_optional(&mut *tx)
        .await?;
        let before: Option<(serde_json::Value, String)> =
            held.map(|row| (row.get("config_payload"), row.get("config_version")));
        if before.as_ref().map(|(_, version)| version.as_str()) != over {
            return Ok(None);
        }
        // A layer that is held is locked. One that is not can still be made by
        // another transaction first; with no version to replace, the update
        // then changes no row.
        let stored = sqlx::query(
            r#"
            INSERT INTO config_layers (scope, scope_key, config_type, config_payload, config_version, updated_at)
            VALUES ($1, $2, $3, $4, $5, NOW())
            ON CONFLICT (scope, scope_key, config_type) DO UPDATE SET
                config_payload = EXCLUDED.config_payload,
                config_version = EXCLUDED.config_version,
                updated_at = NOW()
            WHERE config_layers.config_version = $6
            RETURNING scope, scope_key, config_type, config_payload, config_version, updated_at
            "#,
        )
        .bind(Self::scope_to_str(scope))
        .bind(scope_key)
        .bind(Self::type_to_str(config_type))
        .bind(&payload)
        .bind(&version)
        .bind(over)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = stored else {
            return Ok(None);
        };
        let changed = changed_fields(before.as_ref().map(|(held, _)| held), &payload);
        append_admin_audit(
            &mut tx,
            actor,
            "config_layer.put",
            &format!(
                "config_layer:{}:{}:{}",
                Self::type_to_str(config_type),
                Self::scope_to_str(scope),
                scope_key
            ),
            before
                .as_ref()
                .map(|(_, held)| serde_json::json!({ "version": held })),
            Some(serde_json::json!({ "version": version, "changed_fields": changed })),
        )
        .await?;
        tx.commit().await?;

        let scope_str: String = row.get("scope");
        let type_str: String = row.get("config_type");
        Ok(Some(ConfigSnapshot {
            scope: Self::str_to_scope(&scope_str),
            scope_key: row.get("scope_key"),
            config_type: Self::str_to_type(&type_str),
            payload: row.get("config_payload"),
            version: row.get("config_version"),
            updated_at: row.get("updated_at"),
        }))
    }
}

/// The most fields one audit row names.
const AUDITED_FIELDS: usize = 200;

/// The fields that differ between a layer as it was held (`None` when none
/// was) and as it is stored now, each by its dotted path, in order. A field
/// that is an object on both sides is named by the fields within it that
/// differ; any other is named itself.
fn changed_fields(before: Option<&serde_json::Value>, after: &serde_json::Value) -> Vec<String> {
    let none = serde_json::Value::Object(serde_json::Map::new());
    let mut fields = Vec::new();
    collect_changed("", before.unwrap_or(&none), after, &mut fields);
    fields.truncate(AUDITED_FIELDS);
    fields
}

fn collect_changed(
    path: &str,
    before: &serde_json::Value,
    after: &serde_json::Value,
    fields: &mut Vec<String>,
) {
    match (before, after) {
        (serde_json::Value::Object(before), serde_json::Value::Object(after)) => {
            let names: std::collections::BTreeSet<&String> =
                before.keys().chain(after.keys()).collect();
            for name in names {
                let at = if path.is_empty() {
                    name.clone()
                } else {
                    format!("{path}.{name}")
                };
                collect_changed(
                    &at,
                    before.get(name).unwrap_or(&serde_json::Value::Null),
                    after.get(name).unwrap_or(&serde_json::Value::Null),
                    fields,
                );
            }
        }
        (before, after) if before != after => fields.push(path.to_string()),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::changed_fields;
    use serde_json::json;

    /// The audit row of a layer's change names the fields that changed and
    /// holds none of their values.
    #[test]
    fn a_change_is_named_by_its_fields() {
        let before = json!({
            "llm": { "api_key": "sk-old", "model": "a" },
            "deploy_builtins": true,
            "gone": 1,
        });
        let after = json!({
            "llm": { "api_key": "sk-new", "model": "a" },
            "deploy_builtins": true,
            "added": { "x": 1 },
        });
        assert_eq!(
            changed_fields(Some(&before), &after),
            ["added", "gone", "llm.api_key"]
        );
        assert_eq!(
            changed_fields(None, &json!({ "a": 1, "b": { "c": 2 } })),
            ["a", "b"]
        );
        assert!(changed_fields(Some(&after), &after).is_empty());
    }
}

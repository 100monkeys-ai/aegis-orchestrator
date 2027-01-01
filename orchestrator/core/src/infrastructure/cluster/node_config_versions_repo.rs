// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # PostgreSQL store of the versions of a node's configuration (ADR-061)
//!
//! A version is made when somebody asks for the node's standing and what is
//! stored for it differs from its newest version, so every way a layer can be
//! written is covered. The node's registry row is locked meanwhile: two that
//! ask at once make one version.

use async_trait::async_trait;
use serde_json::Value;
use sqlx::postgres::{PgConnection, PgPool};
use sqlx::Row;

use crate::domain::cluster::{ConfigType, NodeId};
use crate::domain::node_config_versions::{
    merge_layer, ConfigVersion, NodeConfigSnapshot, NodeConfigStanding, NodeConfigVersions,
};

pub struct PgNodeConfigVersions {
    pool: PgPool,
}

impl PgNodeConfigVersions {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

/// Lock the node's registry row and answer the version the node runs; the
/// outer `None` when the registry does not hold the node.
async fn lock_node(
    conn: &mut PgConnection,
    node_id: &NodeId,
) -> anyhow::Result<Option<Option<ConfigVersion>>> {
    let row = sqlx::query(
        "SELECT current_config_version FROM registered_nodes WHERE node_id = $1 FOR UPDATE",
    )
    .bind(node_id.0)
    .fetch_optional(conn)
    .await?;
    Ok(row.map(|row| {
        row.get::<Option<String>, _>("current_config_version")
            .and_then(|version| ConfigVersion::parse(&version))
    }))
}

/// What is stored for the node, merged: the `aegis-config` and the
/// `runtime-registry`. Both are read in one statement, so that no change
/// falls between them. The layers are those a node applies when it starts,
/// the global one and its own; a tenant's is applied by none.
async fn stored(conn: &mut PgConnection, node_id: &NodeId) -> anyhow::Result<(Value, Value)> {
    let rows = sqlx::query(
        r#"
        SELECT config_type, config_payload
        FROM config_layers
        WHERE (scope = 'global' AND scope_key = '')
           OR (scope = 'node' AND scope_key = $1)
        ORDER BY CASE scope WHEN 'global' THEN 0 ELSE 1 END
        "#,
    )
    .bind(node_id.to_string())
    .fetch_all(conn)
    .await?;
    let mut aegis_config = Value::Object(Default::default());
    let mut runtime_registry = Value::Object(Default::default());
    for row in &rows {
        let kind: String = row.get("config_type");
        let merged = if kind == ConfigType::RuntimeRegistry.to_string() {
            &mut runtime_registry
        } else {
            &mut aegis_config
        };
        merge_layer(merged, &row.get::<Value, _>("config_payload"));
    }
    Ok((aegis_config, runtime_registry))
}

/// Keep the newest version and the one the node runs, and no other.
async fn forget_the_rest(
    conn: &mut PgConnection,
    node_id: &NodeId,
    running: Option<ConfigVersion>,
) -> anyhow::Result<()> {
    sqlx::query(
        r#"
        DELETE FROM node_config_versions
        WHERE node_id = $1
          AND version IS DISTINCT FROM $2
          AND version < (SELECT MAX(version) FROM node_config_versions WHERE node_id = $1)
        "#,
    )
    .bind(node_id.0)
    .bind(running.map(ConfigVersion::number))
    .execute(conn)
    .await?;
    Ok(())
}

#[async_trait]
impl NodeConfigVersions for PgNodeConfigVersions {
    async fn standing(&self, node_id: &NodeId) -> anyhow::Result<Option<NodeConfigStanding>> {
        let mut tx = self.pool.begin().await?;
        let Some(acknowledged) = lock_node(&mut tx, node_id).await? else {
            return Ok(None);
        };
        let (aegis_config, runtime_registry) = stored(&mut tx, node_id).await?;
        let newest = sqlx::query(
            r#"
            SELECT version, aegis_config, runtime_registry, assigned_at,
                   distributed_at IS NOT NULL AS distributed
            FROM node_config_versions
            WHERE node_id = $1
            ORDER BY version DESC
            LIMIT 1
            "#,
        )
        .bind(node_id.0)
        .fetch_optional(&mut *tx)
        .await?;

        let mut version = ConfigVersion::FIRST;
        if let Some(row) = newest {
            let held = ConfigVersion::new(row.get("version"))
                .ok_or_else(|| anyhow::anyhow!("a stored configuration version is not positive"))?;
            if row.get::<Value, _>("aegis_config") == aegis_config
                && row.get::<Value, _>("runtime_registry") == runtime_registry
            {
                tx.commit().await?;
                return Ok(Some(NodeConfigStanding {
                    assigned: NodeConfigSnapshot {
                        version: held,
                        aegis_config,
                        runtime_registry,
                        assigned_at: row.get("assigned_at"),
                    },
                    distributed: row.get("distributed"),
                    acknowledged,
                }));
            }
            version = held.next();
        }
        let assigned_at = sqlx::query_scalar(
            r#"
            INSERT INTO node_config_versions (node_id, version, aegis_config, runtime_registry)
            VALUES ($1, $2, $3, $4)
            RETURNING assigned_at
            "#,
        )
        .bind(node_id.0)
        .bind(version.number())
        .bind(&aegis_config)
        .bind(&runtime_registry)
        .fetch_one(&mut *tx)
        .await?;
        forget_the_rest(&mut tx, node_id, acknowledged).await?;
        tx.commit().await?;
        Ok(Some(NodeConfigStanding {
            assigned: NodeConfigSnapshot {
                version,
                aegis_config,
                runtime_registry,
                assigned_at,
            },
            distributed: false,
            acknowledged,
        }))
    }

    async fn record_distributed(
        &self,
        node_id: &NodeId,
        version: ConfigVersion,
    ) -> anyhow::Result<()> {
        sqlx::query(
            r#"
            UPDATE node_config_versions SET distributed_at = NOW()
            WHERE node_id = $1 AND version = $2
            "#,
        )
        .bind(node_id.0)
        .bind(version.number())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn acknowledge(&self, node_id: &NodeId, version: ConfigVersion) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin().await?;
        if lock_node(&mut tx, node_id).await?.is_none() {
            return Ok(false);
        }
        let recorded = sqlx::query(
            r#"
            UPDATE registered_nodes SET current_config_version = $3
            WHERE node_id = $1
              AND EXISTS (
                  SELECT 1 FROM node_config_versions WHERE node_id = $1 AND version = $2
              )
            "#,
        )
        .bind(node_id.0)
        .bind(version.number())
        .bind(version.to_string())
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        if recorded {
            forget_the_rest(&mut tx, node_id, Some(version)).await?;
        }
        tx.commit().await?;
        Ok(recorded)
    }
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # PostgreSQL Node Registry Repository (ADR-061)
//!
//! Implements [`NodeRegistryRepository`] — the bounded-context-separated
//! repository for node configuration assignment and registry queries.
//! Operates against the dedicated `registered_nodes` table (separated from
//! transient `cluster_nodes` peer state), the node-scoped `config_layers`
//! rows, and `node_runtime_registry_assignments`.

use crate::domain::cluster::{
    ConfigScope, ConfigType, NodeConfigAssignment, NodeHardware, NodeId, NodeRegistryRepository,
    RegisteredNode, RegistryStatus, RuntimeRegistryAssignment,
};
use crate::infrastructure::cluster::postgres_repo::parse_role_str;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::postgres::PgPool;
use sqlx::Row;
use std::collections::HashMap;

pub struct PgNodeRegistryRepository {
    pool: PgPool,
}

impl PgNodeRegistryRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl NodeRegistryRepository for PgNodeRegistryRepository {
    async fn find_registered_node(
        &self,
        node_id: &NodeId,
    ) -> anyhow::Result<Option<RegisteredNode>> {
        let row = sqlx::query(
            r#"
            SELECT node_id, hostname, role, software_version, metadata,
                   registry_status, current_config_version,
                   registered_at, decommissioned_at, region, hardware, tags
            FROM registered_nodes
            WHERE node_id = $1
            "#,
        )
        .bind(node_id.0)
        .fetch_optional(&self.pool)
        .await?;

        row.map(|r| row_to_registered_node(&r)).transpose()
    }

    async fn list_registered_nodes(&self) -> anyhow::Result<Vec<RegisteredNode>> {
        let rows = sqlx::query(
            r#"
            SELECT node_id, hostname, role, software_version, metadata,
                   registry_status, current_config_version,
                   registered_at, decommissioned_at, region, hardware, tags
            FROM registered_nodes
            ORDER BY registered_at
            "#,
        )
        .fetch_all(&self.pool)
        .await?;

        rows.iter().map(row_to_registered_node).collect()
    }

    async fn upsert_registered_node(&self, node: &RegisteredNode) -> anyhow::Result<()> {
        let metadata_json = serde_json::to_value(&node.metadata)?;
        let hardware = node
            .hardware
            .as_ref()
            .map(serde_json::to_value)
            .transpose()?;
        sqlx::query(
            r#"
            INSERT INTO registered_nodes (
                node_id, hostname, role, software_version, metadata,
                registry_status, current_config_version,
                registered_at, decommissioned_at, region, hardware, tags
            ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
            ON CONFLICT (node_id) DO UPDATE SET
                hostname = COALESCE(NULLIF(EXCLUDED.hostname, ''), registered_nodes.hostname),
                role = EXCLUDED.role,
                software_version = COALESCE(
                    NULLIF(EXCLUDED.software_version, ''), registered_nodes.software_version
                ),
                metadata = registered_nodes.metadata || EXCLUDED.metadata,
                current_config_version = COALESCE(
                    EXCLUDED.current_config_version, registered_nodes.current_config_version
                ),
                region = COALESCE(EXCLUDED.region, registered_nodes.region),
                hardware = COALESCE(EXCLUDED.hardware, registered_nodes.hardware),
                tags = CASE
                    WHEN EXCLUDED.tags = '{}' THEN registered_nodes.tags
                    ELSE EXCLUDED.tags
                END
            "#,
        )
        .bind(node.node_id.0)
        .bind(&node.hostname)
        .bind(format!("{:?}", node.role).to_lowercase())
        .bind(&node.software_version)
        .bind(metadata_json)
        .bind(status_str(node.registry_status))
        .bind(&node.config_version)
        .bind(node.registered_at)
        .bind(node.decommissioned_at)
        .bind(&node.region)
        .bind(hardware)
        .bind(&node.tags)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn set_decommissioned(
        &self,
        node_id: &NodeId,
        decommissioned: bool,
        operator: &str,
    ) -> anyhow::Result<Option<RegisteredNode>> {
        let mut tx = self.pool.begin().await?;
        let Some(row) = sqlx::query(
            r#"
            SELECT node_id, hostname, role, software_version, metadata,
                   registry_status, current_config_version,
                   registered_at, decommissioned_at, region, hardware, tags
            FROM registered_nodes
            WHERE node_id = $1
            FOR UPDATE
            "#,
        )
        .bind(node_id.0)
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(None);
        };
        let before = row_to_registered_node(&row)?;
        let already = if decommissioned {
            before.registry_status == RegistryStatus::Decommissioned
        } else {
            !before.is_out()
        };
        if already {
            return Ok(Some(before));
        }
        let mut after = before.clone();
        let action = if decommissioned {
            after.decommission()?;
            "cluster.node.decommission"
        } else {
            after.recommission()?;
            "cluster.node.recommission"
        };
        let standing = |node: &RegisteredNode| {
            serde_json::json!({
                "registry_status": node.registry_status,
                "decommissioned_at": node.decommissioned_at,
            })
        };
        sqlx::query(
            r#"
            UPDATE registered_nodes
            SET registry_status = $2, decommissioned_at = $3
            WHERE node_id = $1
            "#,
        )
        .bind(node_id.0)
        .bind(status_str(after.registry_status))
        .bind(after.decommissioned_at)
        .execute(&mut *tx)
        .await?;
        // Either way the node is given work again only once it is approved.
        sqlx::query("UPDATE cluster_nodes SET status = 'unhealthy' WHERE node_id = $1")
            .bind(node_id.0)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO admin_audit_log (actor_id, action, target_resource, before_state, \
             after_state) VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(operator)
        .bind(action)
        .bind(format!("node/{}", node_id.0))
        .bind(standing(&before))
        .bind(standing(&after))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(after))
    }

    async fn assign_config(&self, assignment: &NodeConfigAssignment) -> anyhow::Result<()> {
        sqlx::query(
            r#"
            INSERT INTO config_layers (scope, scope_key, config_type, config_payload, config_version, updated_at)
            VALUES ($1, $2, $3, '{}'::jsonb, '', $4)
            ON CONFLICT (scope, scope_key, config_type) DO UPDATE SET
                updated_at = EXCLUDED.updated_at
            "#,
        )
        .bind(assignment.scope.to_string())
        .bind(assignment.node_id.0.to_string())
        .bind(assignment.config_type.to_string())
        .bind(assignment.assigned_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn get_config_assignments(
        &self,
        node_id: &NodeId,
    ) -> anyhow::Result<Vec<NodeConfigAssignment>> {
        let rows = sqlx::query(
            r#"
            SELECT scope, config_type, updated_at
            FROM config_layers
            WHERE scope = 'node' AND scope_key = $1
            "#,
        )
        .bind(node_id.0.to_string())
        .fetch_all(&self.pool)
        .await?;

        let mut assignments = Vec::with_capacity(rows.len());
        for row in &rows {
            let scope_str: String = row.get("scope");
            let config_type_str: String = row.get("config_type");
            let updated_at: DateTime<Utc> = row.get("updated_at");

            let scope = match scope_str.as_str() {
                "global" => ConfigScope::Global,
                "tenant" => ConfigScope::Tenant,
                "node" => ConfigScope::Node,
                _ => continue,
            };
            let config_type = match config_type_str.as_str() {
                "aegis-config" => ConfigType::AegisConfig,
                "runtime-registry" => ConfigType::RuntimeRegistry,
                _ => continue,
            };

            assignments.push(NodeConfigAssignment {
                node_id: *node_id,
                config_type,
                scope,
                assigned_at: updated_at,
            });
        }
        Ok(assignments)
    }

    async fn assign_runtime_registry(
        &self,
        assignment: &RuntimeRegistryAssignment,
    ) -> anyhow::Result<()> {
        // Never in `config_layers`: the node's runtime-registry row there is
        // its runtime catalogue (ADR-060), which a name must not replace.
        sqlx::query(
            r#"
            INSERT INTO node_runtime_registry_assignments (node_id, registry_name, assigned_at)
            VALUES ($1, $2, $3)
            ON CONFLICT (node_id) DO UPDATE SET
                registry_name = EXCLUDED.registry_name,
                assigned_at = EXCLUDED.assigned_at
            "#,
        )
        .bind(assignment.node_id.0)
        .bind(&assignment.registry_name)
        .bind(assignment.assigned_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn get_runtime_registry_assignments(
        &self,
        node_id: &NodeId,
    ) -> anyhow::Result<Vec<RuntimeRegistryAssignment>> {
        let rows = sqlx::query(
            r#"
            SELECT registry_name, assigned_at
            FROM node_runtime_registry_assignments
            WHERE node_id = $1
            "#,
        )
        .bind(node_id.0)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows
            .iter()
            .map(|row| RuntimeRegistryAssignment {
                node_id: *node_id,
                registry_name: row.get("registry_name"),
                assigned_at: row.get("assigned_at"),
            })
            .collect())
    }
}

/// A status as `registered_nodes` stores it.
pub(super) fn status_str(status: RegistryStatus) -> &'static str {
    match status {
        RegistryStatus::Pending => "pending",
        RegistryStatus::Active => "active",
        RegistryStatus::Rejected => "rejected",
        RegistryStatus::Decommissioned => "decommissioned",
    }
}

/// A status that is none of these is an error, never an approval.
pub(super) fn parse_status(stored: &str) -> anyhow::Result<RegistryStatus> {
    match stored {
        "pending" => Ok(RegistryStatus::Pending),
        "active" => Ok(RegistryStatus::Active),
        "rejected" => Ok(RegistryStatus::Rejected),
        "decommissioned" => Ok(RegistryStatus::Decommissioned),
        other => Err(anyhow::anyhow!(
            "unknown RegistryStatus serialization in database: {other:?} \
             (expected one of: pending, active, rejected, decommissioned)"
        )),
    }
}

pub(super) fn row_to_registered_node(r: &sqlx::postgres::PgRow) -> anyhow::Result<RegisteredNode> {
    let role_str: String = r.get("role");
    let stored_status: String = r.get("registry_status");
    let hostname: String = r.get("hostname");
    let software_version: String = r.get("software_version");
    let metadata_json: serde_json::Value = r.get("metadata");
    let config_version: Option<String> = r.get("current_config_version");
    let decommissioned_at: Option<DateTime<Utc>> = r.get("decommissioned_at");
    let hardware: Option<NodeHardware> = r
        .get::<Option<serde_json::Value>, _>("hardware")
        .map(serde_json::from_value)
        .transpose()?;

    let metadata: HashMap<String, String> = metadata_json
        .as_object()
        .map(|obj| {
            obj.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default();

    let registry_status = parse_status(&stored_status)?;

    Ok(RegisteredNode {
        node_id: NodeId(r.get("node_id")),
        hostname,
        role: parse_role_str(&role_str)?,
        registry_status,
        software_version,
        metadata,
        config_version,
        registered_at: r.get("registered_at"),
        decommissioned_at,
        region: r.get("region"),
        hardware,
        tags: r.get("tags"),
    })
}

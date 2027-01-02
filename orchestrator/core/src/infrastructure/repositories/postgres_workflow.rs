// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! PostgreSQL Workflow Repository
//!
//! Provides PostgreSQL-backed persistence for workflow definitions with versioning
//! and content-addressable storage via SHA-256 hashing.
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure
//! - **Purpose:** Store and retrieve workflow FSM definitions
//! - **Integration:** Domain WorkflowRepository → PostgreSQL workflows table
//!
//! # Schema
//!
//! The `workflows` table stores:
//! - Workflow metadata (ID, name, version, description)
//! - Complete FSM definition (JSONB)
//! - YAML source representation
//! - Temporal workflow mapping (for execution engine integration)
//! - Content hash (SHA-256 for deduplication)
//!
//! # Features
//!
//! - **Version Management**: Multiple versions of the same workflow
//! - **Content Hashing**: SHA-256 based deduplication
//! - **Multi-Format Storage**: YAML source + JSON definition + Temporal mapping
//! - **Definition Storage**: Workflows can be versioned and updated as needed
//!
//! # Usage
//!
//! ```ignore
//! use sqlx::PgPool;
//! use repositories::PostgresWorkflowRepository;
//!
//! let pool = PgPool::connect(&database_url).await?;
//! let repo = PostgresWorkflowRepository::new_with_pool(pool);
//!
//! // Save workflow definition
//! repo.save(&workflow).await?;
//!
//! // Retrieve by ID
//! let workflow = repo.find_by_id(workflow_id).await?;
//! ```

use crate::domain::repository::{
    EphemeralWorkflowVersion, RepositoryError, StatusFilter, WorkflowListing, WorkflowRepository,
};
use crate::domain::tenant::TenantId;
use crate::domain::workflow::{Workflow, WorkflowId, WorkflowScope, WorkflowStatus};
use crate::infrastructure::workflow_parser::WorkflowParser;
use anyhow::Result;
use async_trait::async_trait;
use sqlx::postgres::PgPool;
use sqlx::Row;

use sha2::{Digest, Sha256};
use std::fmt::Write;

pub struct PostgresWorkflowRepository {
    pool: PgPool,
}

impl PostgresWorkflowRepository {
    pub fn new_with_pool(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Recursively canonicalize a JSON value by sorting all object keys.
    fn canonicalize_json(value: &serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::Object(map) => {
                let mut entries: Vec<(&String, &serde_json::Value)> = map.iter().collect();
                entries.sort_by_key(|(k, _)| (*k).clone());

                let mut sorted_map = serde_json::Map::with_capacity(entries.len());
                for (key, val) in entries {
                    sorted_map.insert(key.clone(), Self::canonicalize_json(val));
                }

                serde_json::Value::Object(sorted_map)
            }
            serde_json::Value::Array(arr) => {
                serde_json::Value::Array(arr.iter().map(Self::canonicalize_json).collect())
            }
            _ => value.clone(),
        }
    }

    fn compute_hash(json: &serde_json::Value) -> String {
        let mut hasher = Sha256::new();
        let canonical = Self::canonicalize_json(json);
        hasher.update(canonical.to_string().as_bytes());
        let result = hasher.finalize();
        let mut hex_string = String::new();
        for byte in result {
            let _ = write!(hex_string, "{byte:02x}");
        }
        hex_string
    }
}

/// The columns every workflow read selects: the aggregate's JSON, and the
/// columns that win over it (AEGIS ADR-148: `status` is the
/// column's, never the JSON's). So are `tenant_id` and `scope`: a scope
/// change writes the columns alone, and the JSON goes on naming the tenant
/// the workflow was registered by.
const WORKFLOW_COLUMNS: &str = "domain_json, updated_at, status, tenant_id, scope";

/// A workflow from a row of [`WORKFLOW_COLUMNS`].
fn workflow_of_row(row: &sqlx::postgres::PgRow) -> Result<Workflow, RepositoryError> {
    let domain_json: serde_json::Value = row
        .try_get("domain_json")
        .map_err(|e| RepositoryError::Database(e.to_string()))?;
    let workflow: Workflow = serde_json::from_value(domain_json)
        .map_err(|e| RepositoryError::Serialization(e.to_string()))?;
    let updated_at: Option<chrono::DateTime<chrono::Utc>> = row.try_get("updated_at").ok();
    let status = row
        .try_get::<String, _>("status")
        .ok()
        .and_then(|s| WorkflowStatus::from_db_str(&s))
        .unwrap_or_default();
    let tenant_id: String = row
        .try_get("tenant_id")
        .map_err(|e| RepositoryError::Database(e.to_string()))?;
    let tenant_id = TenantId::from_string(&tenant_id)
        .map_err(|e| RepositoryError::Serialization(format!("Invalid tenant_id in row: {e}")))?;
    let scope: String = row
        .try_get("scope")
        .map_err(|e| RepositoryError::Database(e.to_string()))?;
    let scope = scope
        .parse::<WorkflowScope>()
        .map_err(|e| RepositoryError::Serialization(e.to_string()))?;
    Ok(Workflow {
        tenant_id,
        scope,
        updated_at,
        status,
        ..workflow
    })
}

fn workflows_of_rows(rows: &[sqlx::postgres::PgRow]) -> Result<Vec<Workflow>, RepositoryError> {
    rows.iter().map(workflow_of_row).collect()
}

impl PostgresWorkflowRepository {
    async fn fetch_one(
        &self,
        sql: &str,
        binds: &[&str],
    ) -> Result<Option<Workflow>, RepositoryError> {
        let mut query = sqlx::query(sql);
        for bind in binds {
            query = query.bind(*bind);
        }
        let row = query
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| RepositoryError::Database(e.to_string()))?;
        row.as_ref().map(workflow_of_row).transpose()
    }

    async fn fetch_all(&self, sql: &str, binds: &[&str]) -> Result<Vec<Workflow>, RepositoryError> {
        let mut query = sqlx::query(sql);
        for bind in binds {
            query = query.bind(*bind);
        }
        let rows = query
            .fetch_all(&self.pool)
            .await
            .map_err(|e| RepositoryError::Database(e.to_string()))?;
        workflows_of_rows(&rows)
    }
}

#[async_trait]
impl WorkflowRepository for PostgresWorkflowRepository {
    async fn find_ephemeral_for_tenant(
        &self,
        tenant_id: &TenantId,
        name: &str,
        version: &str,
    ) -> Result<Option<EphemeralWorkflowVersion>, RepositoryError> {
        let row = sqlx::query(&format!(
            r#"
            SELECT {WORKFLOW_COLUMNS}, yaml_source, content_sha256, registered_by
            FROM workflows
            WHERE ephemeral AND tenant_id = $1 AND name = $2 AND version = $3
            "#
        ))
        .bind(tenant_id.as_str())
        .bind(name)
        .bind(version)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;
        row.as_ref()
            .map(|row| {
                let column = |name: &str| {
                    row.try_get::<String, _>(name)
                        .map_err(|e| RepositoryError::Database(e.to_string()))
                };
                Ok(EphemeralWorkflowVersion {
                    workflow: workflow_of_row(row)?,
                    source: column("yaml_source")?,
                    content_sha256: column("content_sha256")?,
                    registered_by: column("registered_by")?,
                })
            })
            .transpose()
    }

    async fn definition_id_held(
        &self,
        tenant_id: &TenantId,
        name: &str,
        version: &str,
        scope: &WorkflowScope,
    ) -> Result<Option<WorkflowId>, RepositoryError> {
        sqlx::query_scalar::<_, uuid::Uuid>(
            r#"
            SELECT workflow_id
            FROM workflow_definitions
            WHERE tenant_id = $1 AND name = $2 AND version = $3 AND scope = $4
            "#,
        )
        .bind(tenant_id.as_str())
        .bind(name)
        .bind(version)
        .bind(scope.as_db_str())
        .fetch_optional(&self.pool)
        .await
        .map(|held| held.map(WorkflowId))
        .map_err(|e| RepositoryError::Database(e.to_string()))
    }

    async fn ephemeral_name_exists(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> Result<bool, RepositoryError> {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM workflows WHERE ephemeral AND tenant_id = $1 AND name = $2)",
        )
        .bind(tenant_id.as_str())
        .bind(name)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))
    }

    async fn list_ephemeral(
        &self,
        listing: WorkflowListing<'_>,
        filter: StatusFilter,
        name: Option<&str>,
    ) -> Result<Vec<Workflow>, RepositoryError> {
        let tenant = match listing {
            WorkflowListing::All => None,
            // An ephemeral version is always its tenant's own.
            WorkflowListing::Global => return Ok(Vec::new()),
            WorkflowListing::Visible(tenant_id) | WorkflowListing::Tenant(tenant_id) => {
                Some(tenant_id.as_str())
            }
        };
        let rows = sqlx::query(&format!(
            r#"
            SELECT {WORKFLOW_COLUMNS}
            FROM workflows
            WHERE ephemeral
              AND ($1::text IS NULL OR tenant_id = $1::text)
              AND ($2::text = 'all' OR status = $2::text)
              AND ($3::text IS NULL OR name = $3::text)
            ORDER BY tenant_id ASC, name ASC, created_at DESC
            "#
        ))
        .bind(tenant)
        .bind(filter.as_db_str())
        .bind(name)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;
        workflows_of_rows(&rows)
    }

    /// One transaction: the row, unless `name@version` is held already, and
    /// the worker's definition beside it; then the version held is read
    /// back, so the first bytes stored under a version win.
    async fn save_ephemeral_for_tenant(
        &self,
        tenant_id: &TenantId,
        version: &EphemeralWorkflowVersion,
    ) -> Result<EphemeralWorkflowVersion, RepositoryError> {
        let workflow = &version.workflow;
        let name = &workflow.metadata.name;
        let number = workflow.metadata.version.clone().unwrap_or_default();
        let definition_json = serde_json::to_value(workflow)
            .map_err(|e| RepositoryError::Serialization(e.to_string()))?;
        let temporal_def =
            crate::application::temporal_mapper::TemporalWorkflowMapper::to_temporal_definition(
                workflow, tenant_id,
            )
            .map_err(|e| {
                RepositoryError::Serialization(format!("Failed to map temporal definition: {e}"))
            })?;
        let temporal_def_json = serde_json::to_value(temporal_def).map_err(|e| {
            RepositoryError::Serialization(format!("Failed to serialize temporal definition: {e}"))
        })?;
        let mut tx =
            self.pool.begin().await.map_err(|e| {
                RepositoryError::Database(format!("Failed to begin transaction: {e}"))
            })?;
        let inserted = sqlx::query(
            r#"
            INSERT INTO workflows (id, tenant_id, name, version, scope, description, yaml_source,
                                   domain_json, temporal_def_json, status, updated_at,
                                   ephemeral, content_sha256, registered_by)
            VALUES ($1, $2, $3, $4, 'tenant', $5, $6, $7, $8, 'active', NOW(), true, $9, $10)
            ON CONFLICT (tenant_id, name, version, scope) DO NOTHING
            "#,
        )
        .bind(workflow.id.0)
        .bind(tenant_id.as_str())
        .bind(name)
        .bind(&number)
        .bind(&workflow.metadata.description)
        .bind(&version.source)
        .bind(&definition_json)
        .bind(&temporal_def_json)
        .bind(&version.content_sha256)
        .bind(&version.registered_by)
        .execute(&mut *tx)
        .await
        .map_err(|e| RepositoryError::Database(format!("Failed to save to workflows: {e}")))?
        .rows_affected();
        if inserted == 1 {
            sqlx::query(
                r#"
                INSERT INTO workflow_definitions (workflow_id, tenant_id, name, version, scope, definition, definition_hash, registered_at)
                VALUES ($1, $2, $3, $4, 'tenant', $5, $6, NOW())
                ON CONFLICT (tenant_id, name, version, scope) DO UPDATE SET
                    workflow_id = EXCLUDED.workflow_id,
                    definition = EXCLUDED.definition,
                    definition_hash = EXCLUDED.definition_hash,
                    registered_at = NOW()
                "#,
            )
            .bind(workflow.id.0)
            .bind(tenant_id.as_str())
            .bind(name)
            .bind(&number)
            .bind(&temporal_def_json)
            .bind(Self::compute_hash(&temporal_def_json))
            .execute(&mut *tx)
            .await
            .map_err(|e| {
                RepositoryError::Database(format!("Failed to save to workflow_definitions: {e}"))
            })?;
        }
        tx.commit()
            .await
            .map_err(|e| RepositoryError::Database(format!("Failed to commit workflow: {e}")))?;
        self.find_ephemeral_for_tenant(tenant_id, name, &number)
            .await?
            .ok_or_else(|| {
                RepositoryError::Database(format!(
                    "the ephemeral version '{name}@{number}' was not found after it was stored"
                ))
            })
    }

    async fn save_for_tenant(
        &self,
        tenant_id: &TenantId,
        workflow: &Workflow,
    ) -> Result<(), RepositoryError> {
        self.save_registered_for_tenant(tenant_id, workflow, &[])
            .await
    }

    async fn save_registered_for_tenant(
        &self,
        tenant_id: &TenantId,
        workflow: &Workflow,
        acknowledged_open_secrets: &[String],
    ) -> Result<(), RepositoryError> {
        let version = workflow
            .metadata
            .version
            .clone()
            .unwrap_or_else(|| "0.0.1".to_string());

        let persisted_workflow_id = sqlx::query_scalar::<_, uuid::Uuid>(
            r#"
            SELECT id
            FROM workflows
            WHERE tenant_id = $1 AND name = $2 AND version = $3
              AND scope = $4
            "#,
        )
        .bind(tenant_id.as_str())
        .bind(&workflow.metadata.name)
        .bind(&version)
        .bind(workflow.scope.as_db_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(format!("Failed to load existing workflow: {e}")))?
        .map(WorkflowId)
        .unwrap_or(workflow.id);

        let mut persisted_workflow = workflow.clone();
        persisted_workflow.id = persisted_workflow_id;

        let definition_json = serde_json::to_value(&persisted_workflow)
            .map_err(|e| RepositoryError::Serialization(e.to_string()))?;

        let yaml_source = WorkflowParser::to_yaml(&persisted_workflow)
            .map_err(|e| RepositoryError::Serialization(e.to_string()))?;

        // Generate Temporal definition
        let temporal_def =
            crate::application::temporal_mapper::TemporalWorkflowMapper::to_temporal_definition(
                &persisted_workflow,
                tenant_id,
            )
            .map_err(|e| {
                RepositoryError::Serialization(format!("Failed to map temporal definition: {e}"))
            })?;
        let temporal_def_json = serde_json::to_value(temporal_def).map_err(|e| {
            RepositoryError::Serialization(format!("Failed to serialize temporal definition: {e}"))
        })?;

        let description = workflow.metadata.description.clone();

        let scope_str = workflow.scope.as_db_str();
        let status_str = workflow.status.as_db_str();

        let mut tx =
            self.pool.begin().await.map_err(|e| {
                RepositoryError::Database(format!("Failed to begin transaction: {e}"))
            })?;

        // The builtin status ADR, A9: a global name keeps one active row. An
        // active global row saved here archives the name's other active
        // global rows first, in the same transaction, so the partial unique
        // index `idx_workflows_one_active_global` holds throughout.
        if workflow.scope == WorkflowScope::Global && workflow.status == WorkflowStatus::Active {
            sqlx::query(
                r#"
                UPDATE workflows
                SET status = 'archived', updated_at = NOW()
                WHERE tenant_id = $1 AND name = $2 AND scope = 'global'
                  AND status = 'active' AND id <> $3
                "#,
            )
            .bind(tenant_id.as_str())
            .bind(&workflow.metadata.name)
            .bind(persisted_workflow.id.0)
            .execute(&mut *tx)
            .await
            .map_err(|e| {
                RepositoryError::Database(format!("Failed to archive older global rows: {e}"))
            })?;
        }

        let saved = sqlx::query(
            r#"
            INSERT INTO workflows (id, tenant_id, name, version, scope, description, yaml_source, domain_json, temporal_def_json, status, updated_at,
                                   acknowledged_open_secrets)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, NOW(), $11)
            ON CONFLICT (id) DO UPDATE SET
                description = EXCLUDED.description,
                yaml_source = EXCLUDED.yaml_source,
                domain_json = EXCLUDED.domain_json,
                temporal_def_json = EXCLUDED.temporal_def_json,
                scope = EXCLUDED.scope,
                status = EXCLUDED.status,
                updated_at = NOW(),
                acknowledged_open_secrets = EXCLUDED.acknowledged_open_secrets
            WHERE workflows.tenant_id = EXCLUDED.tenant_id
            "#
        )
        .bind(persisted_workflow.id.0)
        .bind(tenant_id.as_str())
        .bind(&workflow.metadata.name)
        .bind(&version)
        .bind(scope_str)
        .bind(&description)
        .bind(yaml_source)
        .bind(&definition_json)
        .bind(&temporal_def_json)
        .bind(status_str)
        .bind(acknowledged_open_secrets)
        .execute(&mut *tx)
        .await
        .map_err(|e| RepositoryError::Database(format!("Failed to save to workflows: {e}")))?;
        // ADR-056, defence in depth (aegis-architecture ITEM-315): the update
        // applies only to the saving tenant's own row. An id of another
        // tenant's workflow affects nothing; it is refused, and the dropped
        // transaction keeps nothing of the save.
        if saved.rows_affected() == 0 {
            return Err(RepositoryError::NotFound(format!(
                "workflow {} is not tenant {}'s; nothing was saved",
                persisted_workflow.id.0,
                tenant_id.as_str()
            )));
        }

        // Also save to shared workflow_definitions table for TypeScript worker
        let def_hash = Self::compute_hash(&temporal_def_json);

        sqlx::query(
            r#"
            INSERT INTO workflow_definitions (workflow_id, tenant_id, name, version, scope, definition, definition_hash, registered_at)
            VALUES ($1, $2, $3, $4, $5, $6, $7, NOW())
            ON CONFLICT (tenant_id, name, version, scope) DO UPDATE SET
                workflow_id = EXCLUDED.workflow_id,
                definition = EXCLUDED.definition,
                definition_hash = EXCLUDED.definition_hash,
                scope = EXCLUDED.scope,
                registered_at = NOW()
            "#
        )
        .bind(persisted_workflow.id.0)
        .bind(tenant_id.as_str())
        .bind(&workflow.metadata.name)
        .bind(&version)
        .bind(scope_str)
        .bind(&temporal_def_json)
        .bind(def_hash)
        .execute(&mut *tx)
        .await
        .map_err(|e| RepositoryError::Database(format!("Failed to save to workflow_definitions: {e}")))?;

        tx.commit()
            .await
            .map_err(|e| RepositoryError::Database(format!("Failed to commit workflow: {e}")))?;

        Ok(())
    }

    /// Any status: an archived row is read by its id (A10).
    async fn find_by_id_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: WorkflowId,
    ) -> Result<Option<Workflow>, RepositoryError> {
        let row = sqlx::query(&format!(
            r#"
            SELECT {WORKFLOW_COLUMNS}
            FROM workflows
            WHERE id = $2
              AND (tenant_id = $1 OR (scope = 'global' AND tenant_id = 'aegis-system'))
            ORDER BY CASE WHEN tenant_id = $1 THEN 0 ELSE 1 END
            LIMIT 1
            "#
        ))
        .bind(tenant_id.as_str())
        .bind(id.0)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;
        row.as_ref().map(workflow_of_row).transpose()
    }

    /// The rows [`Self::find_by_id_visible`] finds, by what a run names each.
    async fn names_visible(
        &self,
        tenant_id: &TenantId,
        ids: &[WorkflowId],
    ) -> Result<std::collections::HashMap<WorkflowId, String>, RepositoryError> {
        let rows = sqlx::query(
            r#"
            SELECT id, CASE WHEN ephemeral THEN name || '@' || version ELSE name END AS name
            FROM workflows
            WHERE id = ANY($2) AND tenant_id IN ($1, 'aegis-system')
            "#,
        )
        .bind(tenant_id.as_str())
        .bind(ids.iter().map(|id| id.0).collect::<Vec<uuid::Uuid>>())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;
        Ok(rows
            .iter()
            .map(|row| (WorkflowId(row.get("id")), row.get("name")))
            .collect())
    }

    /// The newest active row of the name, the tenant's before a global one;
    /// newest by `created_at`, never by version text.
    async fn find_by_name_for_tenant(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> Result<Option<Workflow>, RepositoryError> {
        self.fetch_one(
            &format!(
                r#"
                SELECT {WORKFLOW_COLUMNS}
                FROM workflows
                WHERE NOT ephemeral AND name = $2 AND status = 'active'
                  AND (tenant_id = $1 OR (scope = 'global' AND tenant_id = 'aegis-system'))
                ORDER BY
                  CASE WHEN tenant_id = $1 THEN 0 ELSE 1 END,
                  created_at DESC
                LIMIT 1
                "#
            ),
            &[tenant_id.as_str(), name],
        )
        .await
    }

    /// Any status: a version named exactly is read even when archived, and
    /// a run of it is refused by the start (A10).
    async fn find_by_name_and_version_for_tenant(
        &self,
        tenant_id: &TenantId,
        name: &str,
        version: &str,
    ) -> Result<Option<Workflow>, RepositoryError> {
        self.fetch_one(
            &format!(
                r#"
                SELECT {WORKFLOW_COLUMNS}
                FROM workflows
                WHERE NOT ephemeral AND name = $2 AND version = $3
                  AND (tenant_id = $1 OR (scope = 'global' AND tenant_id = 'aegis-system'))
                ORDER BY CASE WHEN tenant_id = $1 THEN 0 ELSE 1 END
                LIMIT 1
                "#
            ),
            &[tenant_id.as_str(), name, version],
        )
        .await
    }

    /// Every version of the name, any status, newest first.
    async fn list_by_name_for_tenant(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> Result<Vec<Workflow>, RepositoryError> {
        self.fetch_all(
            &format!(
                r#"
                SELECT {WORKFLOW_COLUMNS}
                FROM workflows
                WHERE NOT ephemeral AND name = $2
                  AND (tenant_id = $1 OR (scope = 'global' AND tenant_id = 'aegis-system'))
                ORDER BY created_at DESC
                "#
            ),
            &[tenant_id.as_str(), name],
        )
        .await
    }

    async fn list_all_for_tenant(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Vec<Workflow>, RepositoryError> {
        self.list_by_status(WorkflowListing::Tenant(tenant_id), StatusFilter::Active)
            .await
    }

    async fn list_all(&self) -> Result<Vec<Workflow>, RepositoryError> {
        self.list_by_status(WorkflowListing::All, StatusFilter::Active)
            .await
    }

    async fn list_by_status(
        &self,
        listing: WorkflowListing<'_>,
        filter: StatusFilter,
    ) -> Result<Vec<Workflow>, RepositoryError> {
        let status = filter.as_db_str();
        match listing {
            WorkflowListing::All => {
                self.fetch_all(
                    &format!(
                        r#"
                        SELECT {WORKFLOW_COLUMNS}
                        FROM workflows
                        WHERE NOT ephemeral AND ($1 = 'all' OR status = $1)
                        ORDER BY tenant_id ASC, name ASC, created_at DESC
                        "#
                    ),
                    &[status],
                )
                .await
            }
            WorkflowListing::Global => {
                self.fetch_all(
                    &format!(
                        r#"
                        SELECT {WORKFLOW_COLUMNS}
                        FROM workflows
                        WHERE NOT ephemeral AND scope = 'global' AND ($1 = 'all' OR status = $1)
                        ORDER BY name ASC, created_at DESC
                        "#
                    ),
                    &[status],
                )
                .await
            }
            WorkflowListing::Visible(tenant_id) => {
                self.fetch_all(
                    &format!(
                        r#"
                        SELECT {WORKFLOW_COLUMNS}
                        FROM workflows
                        WHERE NOT ephemeral AND ((tenant_id = $1)
                               OR (scope = 'global' AND tenant_id = 'aegis-system'))
                          AND ($2 = 'all' OR status = $2)
                        ORDER BY name ASC, created_at DESC
                        "#
                    ),
                    &[tenant_id.as_str(), status],
                )
                .await
            }
            WorkflowListing::Tenant(tenant_id) => {
                self.fetch_all(
                    &format!(
                        r#"
                        SELECT {WORKFLOW_COLUMNS}
                        FROM workflows
                        WHERE NOT ephemeral AND tenant_id = $1 AND ($2 = 'all' OR status = $2)
                        ORDER BY name ASC, created_at DESC
                        "#
                    ),
                    &[tenant_id.as_str(), status],
                )
                .await
            }
        }
    }

    async fn set_status_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: WorkflowId,
        status: WorkflowStatus,
    ) -> Result<(), RepositoryError> {
        let result = sqlx::query(
            r#"
            UPDATE workflows
            SET status = $3, updated_at = NOW()
            WHERE tenant_id = $1 AND id = $2
            "#,
        )
        .bind(tenant_id.as_str())
        .bind(id.0)
        .bind(status.as_db_str())
        .execute(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(format!("Failed to set workflow status: {e}")))?;
        if result.rows_affected() == 0 {
            return Err(RepositoryError::NotFound(format!(
                "Workflow {} not found",
                id.0
            )));
        }
        Ok(())
    }

    /// The live row of the name: active, the tenant's before a global one,
    /// newest by `created_at`.
    async fn resolve_by_name(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> Result<Option<Workflow>, RepositoryError> {
        // Two-level scope resolution: tenant (0) > global (1)
        self.fetch_one(
            &format!(
                r#"
                SELECT {WORKFLOW_COLUMNS}
                FROM workflows
                WHERE NOT ephemeral AND name = $1 AND status = 'active'
                  AND (
                      (scope = 'tenant' AND tenant_id = $2)
                      OR (scope = 'global' AND tenant_id = 'aegis-system')
                  )
                ORDER BY
                    CASE scope
                        WHEN 'tenant' THEN 0
                        WHEN 'global' THEN 1
                    END,
                    created_at DESC
                LIMIT 1
                "#
            ),
            &[name, tenant_id.as_str()],
        )
        .await
    }

    /// Any status: the start refuses an archived version named exactly (A10).
    async fn resolve_by_name_and_version(
        &self,
        tenant_id: &TenantId,
        name: &str,
        version: &str,
    ) -> Result<Option<Workflow>, RepositoryError> {
        self.fetch_one(
            &format!(
                r#"
                SELECT {WORKFLOW_COLUMNS}
                FROM workflows
                WHERE NOT ephemeral AND name = $1 AND version = $2
                  AND (
                      (scope = 'tenant' AND tenant_id = $3)
                      OR (scope = 'global' AND tenant_id = 'aegis-system')
                  )
                ORDER BY
                    CASE scope
                        WHEN 'tenant' THEN 0
                        WHEN 'global' THEN 1
                    END
                LIMIT 1
                "#
            ),
            &[name, version, tenant_id.as_str()],
        )
        .await
    }

    async fn list_visible(&self, tenant_id: &TenantId) -> Result<Vec<Workflow>, RepositoryError> {
        self.list_by_status(WorkflowListing::Visible(tenant_id), StatusFilter::Active)
            .await
    }

    async fn list_global(&self) -> Result<Vec<Workflow>, RepositoryError> {
        self.list_by_status(WorkflowListing::Global, StatusFilter::Active)
            .await
    }

    async fn update_scope(
        &self,
        id: WorkflowId,
        new_scope: WorkflowScope,
        new_tenant_id: &TenantId,
    ) -> Result<(), RepositoryError> {
        let scope_str = new_scope.as_db_str();

        let mut tx =
            self.pool.begin().await.map_err(|e| {
                RepositoryError::Database(format!("Failed to begin transaction: {e}"))
            })?;

        // AEGIS ADR-148, A9: a row promoted to global while active becomes
        // its name's one active global row; the name's other active global
        // rows are archived first, in the same transaction.
        if new_scope == WorkflowScope::Global {
            sqlx::query(
                r#"
                UPDATE workflows
                SET status = 'archived', updated_at = NOW()
                WHERE tenant_id = $1 AND scope = 'global' AND status = 'active'
                  AND id <> $2
                  AND name = (SELECT name FROM workflows WHERE id = $2 AND status = 'active')
                "#,
            )
            .bind(new_tenant_id.as_str())
            .bind(id.0)
            .execute(&mut *tx)
            .await
            .map_err(|e| {
                RepositoryError::Database(format!("Failed to archive older global rows: {e}"))
            })?;
        }

        let updated = sqlx::query(
            r#"
            UPDATE workflows
            SET scope = $1, tenant_id = $2, updated_at = NOW()
            WHERE id = $3
            "#,
        )
        .bind(scope_str)
        .bind(new_tenant_id.as_str())
        .bind(id.0)
        .execute(&mut *tx)
        .await
        .map_err(|e| RepositoryError::Database(format!("Failed to update workflow scope: {e}")))?;
        if updated.rows_affected() == 0 {
            return Err(RepositoryError::NotFound(format!(
                "Workflow {} not found",
                id.0
            )));
        }

        sqlx::query(
            r#"
            UPDATE workflow_definitions
            SET scope = $1, tenant_id = $2
            WHERE workflow_id = $3
            "#,
        )
        .bind(scope_str)
        .bind(new_tenant_id.as_str())
        .bind(id.0)
        .execute(&mut *tx)
        .await
        .map_err(|e| {
            RepositoryError::Database(format!("Failed to update workflow_definitions scope: {e}"))
        })?;

        tx.commit()
            .await
            .map_err(|e| RepositoryError::Database(format!("Failed to commit transaction: {e}")))?;

        Ok(())
    }

    async fn find_by_name_visible(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> Result<Option<Workflow>, RepositoryError> {
        if let Some(workflow) = self.find_by_name_for_tenant(tenant_id, name).await? {
            return Ok(Some(workflow));
        }
        let system_tenant = TenantId::system();
        if tenant_id.as_str() != "aegis-system" {
            return self.find_by_name_for_tenant(&system_tenant, name).await;
        }
        Ok(None)
    }
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! PostgreSQL Workflow Execution Repository
//!
//! Provides PostgreSQL-backed persistence for workflow execution state tracking
//! including Temporal run linkage, final blackboard capture, and state history.
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure
//! - **Purpose:** Track workflow execution state and Temporal run linkage
//! - **Integration:** Domain WorkflowExecutionRepository → PostgreSQL workflow_executions table
//!
//! # Schema
//!
//! The `workflow_executions` table stores:
//! - Workflow execution metadata (ID, workflow ID, status)
//! - Temporal integration IDs (workflow ID, run ID)
//! - Input parameters (JSONB)
//! - Current FSM state and state history
//! - Final blackboard snapshot (captured from Temporal on WorkflowExecutionCompleted)
//! - Execution timestamps
//!
//! # Execution State Tracking
//!
//! Execution state is driven by the TypeScript `aegis_workflow` Temporal worker.
//! Rust mirrors high-level progress from Temporal event callbacks:
//! - **Current State**: Last reported active state (updated by `TemporalEventListener`)
//! - **State History**: Ordered list of visited states (for audit/Cortex)
//! - **Final Blackboard**: Snapshot captured from `WorkflowExecutionCompleted` (not mutated mid-run)
//! - **Transitions**: Evaluated inside the TypeScript worker, not by this repository
//!
//! # Temporal Integration
//!
//! Links AEGIS workflow executions to Temporal.io workflow runs:
//! - `temporal_workflow_id`: Temporal workflow execution identifier
//! - `temporal_run_id`: Unique Temporal run identifier for status tracking
//!
//! # Usage
//!
//! ```ignore
//! use sqlx::PgPool;
//! use repositories::PostgresWorkflowExecutionRepository;
//!
//! let pool = PgPool::connect(&database_url).await?;
//! let repo = PostgresWorkflowExecutionRepository::new(pool);
//!
//! // Save workflow execution state
//! repo.save(&workflow_execution).await?;
//!
//! // Query by ID
//! let execution = repo.find_by_id(execution_id).await?;
//! ```

use crate::domain::execution::{ExecutionId, ExecutionStatus};
use crate::domain::repository::{
    ChildSaved, RepositoryError, WorkflowExecutionRepository, WorkflowRunListRow, WorkflowRunsOf,
    LISTED_INTENT_CHARS,
};
use crate::domain::tenant::TenantId;
use crate::domain::workflow::{Blackboard, StateName, WorkflowExecution, WorkflowId};
use anyhow::Result;
use async_trait::async_trait;
use sqlx::postgres::PgPool;
use sqlx::Row;
use std::collections::HashMap;

/// The workload recorded as a run's starter (AEGIS ADR-164 W9; migration
/// 095). A value that does not read as one is none.
fn recorded_workload(
    row: &sqlx::postgres::PgRow,
) -> Option<crate::domain::workload_identity_exchange::WorkloadInitiator> {
    row.get::<Option<serde_json::Value>, _>("workload_initiator")
        .and_then(|v| serde_json::from_value(v).ok())
}

/// The SEAL envelope recorded as a run's start (AEGIS ADR-167 D1;
/// migration 101). A query that does not select it, or a value that does
/// not read as one, is none.
fn recorded_seal_attestation(
    row: &sqlx::postgres::PgRow,
) -> Option<crate::domain::seal_session::SealStartAttestation> {
    row.try_get::<Option<serde_json::Value>, _>("seal_attestation")
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_value(v).ok())
}

/// The run that started a sub-workflow's run (aa ITEM-448; migration 213).
/// A query that does not select it reads none.
fn recorded_parent(row: &sqlx::postgres::PgRow) -> Option<ExecutionId> {
    row.try_get::<Option<uuid::Uuid>, _>("parent_execution_id")
        .ok()
        .flatten()
        .map(ExecutionId)
}

/// The states a row records as running (AEGIS ADR-015, Update of
/// 2026-12-19, item 9; migration 103). A query that does not select the
/// column reads none.
fn recorded_running_states(row: &sqlx::postgres::PgRow) -> Vec<StateName> {
    row.try_get::<Vec<String>, _>("running_states")
        .unwrap_or_default()
        .into_iter()
        .filter_map(|name| StateName::new(name).ok())
        .collect()
}

/// The key scopes a row records (aa ITEM-417). A query that does not select
/// them answers none held, never none stored.
fn recorded_key_scopes(row: &sqlx::postgres::PgRow) -> Option<Vec<String>> {
    row.try_get::<Option<Vec<String>>, _>("key_scopes")
        .unwrap_or_else(|_| Some(Vec::new()))
}

/// The edge host a row records (migration 158). A query that does not select
/// the column reads none.
fn recorded_edge(row: &sqlx::postgres::PgRow) -> Option<uuid::Uuid> {
    row.try_get("edge_id").ok().flatten()
}

/// A `workflow_executions` row selected with the columns `id`,
/// `workflow_id`, `input_params`, `status`, `current_state`, `blackboard`,
/// `state_outputs`, `final_output`, `started_at`, `last_transition_at` and
/// `initiating_user_sub`, `initiating_identity_kind`, `workload_initiator`,
/// `seal_attestation` and `edge_id`, as a [`WorkflowExecution`] of
/// `tenant_id`.
fn workflow_execution_from_row(
    row: &sqlx::postgres::PgRow,
    tenant_id: &TenantId,
) -> WorkflowExecution {
    let status_str: String = row.get("status");
    let status = match status_str.as_str() {
        "pending" => ExecutionStatus::Pending,
        "running" => ExecutionStatus::Running,
        "completed" => ExecutionStatus::Completed,
        "failed" => ExecutionStatus::Failed,
        "cancelled" => ExecutionStatus::Cancelled,
        _ => ExecutionStatus::Pending,
    };
    let blackboard_val: serde_json::Value = row.get("blackboard");
    let state_outputs_val: serde_json::Value = row.get("state_outputs");
    let current_state_str: String = row.get("current_state");
    let state_outputs: HashMap<StateName, serde_json::Value> = state_outputs_val
        .as_object()
        .map(|obj| {
            obj.iter()
                .filter_map(|(k, v)| {
                    StateName::new(k)
                        .ok()
                        .map(|state_name| (state_name, v.clone()))
                })
                .collect()
        })
        .unwrap_or_default();
    WorkflowExecution {
        key_scopes: recorded_key_scopes(row),
        workload_initiator: recorded_workload(row),
        seal_attestation: recorded_seal_attestation(row),
        parent_execution_id: recorded_parent(row),
        id: ExecutionId(row.get("id")),
        workflow_id: WorkflowId(row.get("workflow_id")),
        tenant_id: tenant_id.clone(),
        status,
        current_state: StateName::new(&current_state_str)
            .unwrap_or_else(|_| StateName::new("start").unwrap()),
        running_states: recorded_running_states(row),
        edge_id: recorded_edge(row),
        blackboard: Blackboard::from_json(&blackboard_val).unwrap_or_else(|_| Blackboard::new()),
        input: row.get("input_params"),
        state_outputs,
        final_output: row.get("final_output"),
        started_at: row.get("started_at"),
        last_transition_at: row.get("last_transition_at"),
        initiating_user_sub: row.get("initiating_user_sub"),
        initiating_identity_kind: identity_kind_of(row),
        security_context_name: row.get("security_context_name"),
    }
}

/// The starter's identity kind a row records (AEGIS security-audits/015):
/// `None` when the column is NULL, or holds a kind this build cannot read,
/// which is judged as no tenant user.
fn identity_kind_of(row: &sqlx::postgres::PgRow) -> Option<crate::domain::iam::IdentityKind> {
    row.try_get::<Option<serde_json::Value>, _>("initiating_identity_kind")
        .ok()
        .flatten()
        .and_then(|kind| serde_json::from_value(kind).ok())
}

/// The SQL of what a list reads of a run's input to say where the run came
/// from: the object under Carbon Forge's key with no more than
/// [`WorkflowExecution::origin_recorded`] tells, or NULL when there is none.
/// A number too long for a revision is left out.
fn origin_columns() -> String {
    let key = crate::domain::execution_token::CARBON_PIPELINE_INPUT_KEY;
    let chars = WorkflowExecution::ORIGIN_TEXT_CHARS;
    let texts: String = WorkflowExecution::ORIGIN_TEXTS
        .iter()
        .map(|text| {
            format!(
                "'{text}', CASE WHEN jsonb_typeof(input_params->'{key}'->'{text}') = 'string' \
                 THEN left(input_params->'{key}'->>'{text}', {chars}) END, "
            )
        })
        .collect();
    format!(
        "CASE WHEN jsonb_typeof(input_params->'{key}') = 'object' \
         THEN jsonb_build_object({texts}'revision_id', \
         CASE WHEN jsonb_typeof(input_params->'{key}'->'revision_id') = 'number' \
         AND length(input_params->'{key}'->>'revision_id') <= 20 \
         THEN input_params->'{key}'->'revision_id' END) END"
    )
}

pub struct PostgresWorkflowExecutionRepository {
    pool: PgPool,
}

impl PostgresWorkflowExecutionRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Delete the record of the run `id` of `tenant_id`, and with it the tries
    /// of its steps and what they printed (migration 137). A step that begins
    /// after this leaves a try that the daily sweep removes.
    pub async fn delete_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<(), RepositoryError> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM workflow_executions WHERE id = $1 AND tenant_id = $2")
            .bind(id.0)
            .bind(tenant_id.as_str())
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM workflow_step_tries WHERE execution_id = $1 AND tenant_id = $2")
            .bind(id.0)
            .bind(tenant_id.as_str())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Save `execution`, with `only_over` over no record but one of these
    /// statuses. Answers whether it was saved.
    async fn upsert(
        &self,
        tenant_id: &TenantId,
        execution: &WorkflowExecution,
        only_over: Option<Vec<&'static str>>,
    ) -> Result<bool, RepositoryError> {
        Self::upsert_on(&self.pool, tenant_id, execution, only_over).await
    }

    /// [`Self::upsert`] on `executor`: the pool, or an open transaction.
    async fn upsert_on(
        executor: impl sqlx::PgExecutor<'_>,
        tenant_id: &TenantId,
        execution: &WorkflowExecution,
        only_over: Option<Vec<&'static str>>,
    ) -> Result<bool, RepositoryError> {
        let input_json = serde_json::to_value(&execution.input)
            .map_err(|e| RepositoryError::Serialization(e.to_string()))?;

        // The flat map, the only form the loaders read (migration 088).
        let blackboard_json = execution.blackboard.to_json();

        let state_outputs_json = serde_json::to_value(&execution.state_outputs)
            .map_err(|e| RepositoryError::Serialization(e.to_string()))?;

        let status_str = match execution.status {
            ExecutionStatus::Pending => "pending",
            ExecutionStatus::Running => "running",
            ExecutionStatus::Completed => "completed",
            ExecutionStatus::Failed => "failed",
            ExecutionStatus::Cancelled => "cancelled",
        };
        let temporal_workflow_id = execution.id.0.to_string();
        let temporal_run_id = String::new();
        let state_history_json = serde_json::json!([execution.current_state.as_str()]);

        let final_output_json = execution.final_output.clone();

        // Only the saving tenant's own run is updated (ADR-056;
        // aegis-architecture ITEM-315): the end of the statement.
        let saved = sqlx::query(
            r#"
            INSERT INTO workflow_executions (
                id, tenant_id, workflow_id, temporal_workflow_id, temporal_run_id,
                input_params, status,
                current_state, blackboard, state_outputs, state_history,
                final_output,
                started_at, last_transition_at, completed_at,
                initiating_user_sub, initiating_identity_kind, workload_initiator, seal_attestation,
                security_context_name, acknowledged_open_secrets, edge_id,
                parent_execution_id, key_scopes
            )
            VALUES (
                $1, $2, $3, $4, $5,
                $6, $7,
                $8, $9, $10, $11,
                $12,
                $13, $14,
                CASE WHEN $7 IN ('completed', 'failed', 'cancelled') THEN NOW() ELSE NULL END,
                $15, $16, $17, $18,
                $19,
                COALESCE((SELECT w.acknowledged_open_secrets FROM workflows w WHERE w.id = $3), '{}'),
                $20, $21, $23
            )
            ON CONFLICT (id) DO UPDATE SET
                workflow_id = EXCLUDED.workflow_id,
                temporal_workflow_id = EXCLUDED.temporal_workflow_id,
                temporal_run_id = EXCLUDED.temporal_run_id,
                status = EXCLUDED.status,
                input_params = EXCLUDED.input_params,
                current_state = EXCLUDED.current_state,
                blackboard = EXCLUDED.blackboard,
                state_outputs = EXCLUDED.state_outputs,
                state_history = workflow_executions.state_history || EXCLUDED.state_history,
                final_output = EXCLUDED.final_output,
                last_transition_at = EXCLUDED.last_transition_at,
                completed_at = EXCLUDED.completed_at,
                initiating_user_sub = COALESCE(
                    workflow_executions.initiating_user_sub,
                    EXCLUDED.initiating_user_sub
                ),
                initiating_identity_kind = COALESCE(
                    workflow_executions.initiating_identity_kind,
                    EXCLUDED.initiating_identity_kind
                ),
                workload_initiator = COALESCE(
                    workflow_executions.workload_initiator,
                    EXCLUDED.workload_initiator
                ),
                seal_attestation = COALESCE(
                    workflow_executions.seal_attestation,
                    EXCLUDED.seal_attestation
                ),
                key_scopes = COALESCE(
                    workflow_executions.key_scopes,
                    EXCLUDED.key_scopes
                ),
                -- A run stays on the edge host it was placed on.
                edge_id = COALESCE(workflow_executions.edge_id, EXCLUDED.edge_id),
                running_states = CASE
                    WHEN EXCLUDED.status IN ('completed', 'failed', 'cancelled') THEN '{}'::text[]
                    ELSE workflow_executions.running_states
                END
                -- Never changed: the context the run started under, the run
                -- that started it, and what its version's registration had
                -- acknowledged by then.
            WHERE workflow_executions.tenant_id = EXCLUDED.tenant_id
              AND ($22::text[] IS NULL OR workflow_executions.status = ANY($22))
            "#,
        )
        .bind(execution.id.0)
        .bind(tenant_id.as_str())
        .bind(execution.workflow_id.0)
        .bind(temporal_workflow_id)
        .bind(temporal_run_id)
        .bind(input_json)
        .bind(status_str)
        .bind(execution.current_state.as_str())
        .bind(blackboard_json)
        .bind(state_outputs_json)
        .bind(state_history_json)
        .bind(final_output_json)
        .bind(execution.started_at)
        .bind(execution.last_transition_at)
        .bind(&execution.initiating_user_sub)
        .bind(
            execution
                .initiating_identity_kind
                .as_ref()
                .map(serde_json::to_value)
                .transpose()
                .map_err(|e| RepositoryError::Serialization(e.to_string()))?,
        )
        .bind(
            execution
                .workload_initiator
                .as_ref()
                .map(serde_json::to_value)
                .transpose()
                .map_err(|e| RepositoryError::Serialization(e.to_string()))?,
        )
        .bind(
            execution
                .seal_attestation
                .as_ref()
                .map(serde_json::to_value)
                .transpose()
                .map_err(|e| RepositoryError::Serialization(e.to_string()))?,
        )
        .bind(&execution.security_context_name)
        .bind(execution.edge_id)
        .bind(execution.parent_execution_id.map(|parent| parent.0))
        .bind(only_over)
        .bind(&execution.key_scopes)
        .execute(executor)
        .await
        .map_err(|e| {
            RepositoryError::Database(format!("Failed to save workflow execution: {e}"))
        })?;
        Ok(saved.rows_affected() != 0)
    }
}

#[async_trait]
impl WorkflowExecutionRepository for PostgresWorkflowExecutionRepository {
    async fn save_started(
        &self,
        tenant_id: &TenantId,
        execution: &WorkflowExecution,
    ) -> Result<bool, RepositoryError> {
        self.upsert(tenant_id, execution, Some(vec!["pending"]))
            .await
    }

    async fn save_unfinished(
        &self,
        tenant_id: &TenantId,
        execution: &WorkflowExecution,
    ) -> Result<bool, RepositoryError> {
        self.upsert(tenant_id, execution, Some(vec!["pending", "running"]))
            .await
    }

    async fn save_for_tenant(
        &self,
        tenant_id: &TenantId,
        execution: &WorkflowExecution,
    ) -> Result<(), RepositoryError> {
        // An id of another tenant's run affects no row: refused, never a
        // silent success (aegis-architecture ITEM-315).
        if !self.upsert(tenant_id, execution, None).await? {
            return Err(RepositoryError::NotFound(format!(
                "workflow execution {} is not tenant {}'s; nothing was saved",
                execution.id,
                tenant_id.as_str()
            )));
        }

        Ok(())
    }

    async fn save_child_for_tenant(
        &self,
        tenant_id: &TenantId,
        first: ExecutionId,
        child: &WorkflowExecution,
        at_most: u32,
    ) -> Result<ChildSaved, RepositoryError> {
        let mut tx = self.pool.begin().await?;
        // Locked until the commit, so the tree's children come one after the
        // other (migration 214). A return before it leaves everything as it was.
        let counted: Option<i32> = sqlx::query_scalar(
            "SELECT child_runs FROM workflow_executions WHERE tenant_id = $1 AND id = $2 FOR UPDATE",
        )
        .bind(tenant_id.as_str())
        .bind(first.0)
        .fetch_optional(&mut *tx)
        .await?;
        let counted = counted
            .ok_or_else(|| RepositoryError::NotFound(format!("workflow execution {first}")))?;
        let there: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM workflow_executions WHERE id = $1)")
                .bind(child.id.0)
                .fetch_one(&mut *tx)
                .await?;
        if there {
            return Ok(ChildSaved::AlreadyThere);
        }
        if i64::from(counted) >= i64::from(at_most) {
            return Ok(ChildSaved::LimitReached);
        }
        sqlx::query(
            "UPDATE workflow_executions SET child_runs = child_runs + 1 WHERE tenant_id = $1 AND id = $2",
        )
        .bind(tenant_id.as_str())
        .bind(first.0)
        .execute(&mut *tx)
        .await?;
        // Another tree's child, or a started run, may have taken the id since
        // it was looked for: then nothing of this is kept.
        if !Self::upsert_on(&mut *tx, tenant_id, child, Some(Vec::new())).await? {
            return Ok(ChildSaved::AlreadyThere);
        }
        tx.commit().await?;
        Ok(ChildSaved::Saved)
    }

    async fn add_running_state(
        &self,
        tenant_id: &TenantId,
        execution_id: ExecutionId,
        state: &StateName,
    ) -> Result<(), RepositoryError> {
        // One statement, so two states entered at once are both kept
        // (migration 103).
        sqlx::query(
            r#"
            UPDATE workflow_executions
            SET running_states = array_append(array_remove(running_states, $3), $3)
            WHERE tenant_id = $1 AND id = $2
              AND status NOT IN ('completed', 'failed', 'cancelled')
            "#,
        )
        .bind(tenant_id.as_str())
        .bind(execution_id.0)
        .bind(state.as_str())
        .execute(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;
        Ok(())
    }

    async fn remove_running_state(
        &self,
        tenant_id: &TenantId,
        execution_id: ExecutionId,
        state: &StateName,
    ) -> Result<(), RepositoryError> {
        sqlx::query(
            r#"
            UPDATE workflow_executions
            SET running_states = array_remove(running_states, $3)
            WHERE tenant_id = $1 AND id = $2
            "#,
        )
        .bind(tenant_id.as_str())
        .bind(execution_id.0)
        .bind(state.as_str())
        .execute(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;
        Ok(())
    }

    async fn claim_edge_host(
        &self,
        tenant_id: &TenantId,
        execution_id: ExecutionId,
        edge: uuid::Uuid,
    ) -> Result<bool, RepositoryError> {
        let failed = |e: sqlx::Error| RepositoryError::Database(e.to_string());
        let mut tx = self.pool.begin().await.map_err(failed)?;
        // One claim of a host at a time: two runs that ask at once would each
        // see it free.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("edge-host:{edge}"))
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
        let claimed = sqlx::query(
            r#"
            UPDATE workflow_executions
            SET edge_id = $3, last_transition_at = NOW()
            WHERE tenant_id = $1 AND id = $2 AND status = 'pending'
              -- Its own claim again, when the first one's answer was lost.
              AND (edge_id IS NULL OR edge_id = $3)
              AND NOT EXISTS (
                  SELECT 1 FROM workflow_executions other
                  WHERE other.edge_id = $3 AND other.id <> $2 AND other.tenant_id = $1
                    AND other.status IN ('pending', 'running')
              )
            "#,
        )
        .bind(tenant_id.as_str())
        .bind(execution_id.0)
        .bind(edge)
        .execute(&mut *tx)
        .await
        .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(claimed.rows_affected() == 1)
    }

    async fn update_temporal_linkage_for_tenant(
        &self,
        tenant_id: &TenantId,
        execution_id: ExecutionId,
        temporal_workflow_id: &str,
        temporal_run_id: &str,
    ) -> Result<(), RepositoryError> {
        sqlx::query(
            r#"
            UPDATE workflow_executions
            SET temporal_workflow_id = $3,
                temporal_run_id = $4
            WHERE tenant_id = $1 AND id = $2
            "#,
        )
        .bind(tenant_id.as_str())
        .bind(execution_id.0)
        .bind(temporal_workflow_id)
        .bind(temporal_run_id)
        .execute(&self.pool)
        .await
        .map_err(|e| {
            RepositoryError::Database(format!(
                "Failed to update Temporal linkage for workflow execution {}: {e}",
                execution_id.0
            ))
        })?;

        Ok(())
    }

    async fn find_by_id_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<Option<WorkflowExecution>, RepositoryError> {
        tracing::debug!(
            target: "execution_lookup",
            tenant_id = %tenant_id,
            workflow_execution_id = %id,
            "fetching workflow execution"
        );
        let row = sqlx::query(
            r#"
            SELECT
                id, workflow_id, input_params, status,
                current_state, blackboard, state_outputs,
                final_output,
                started_at, last_transition_at, initiating_user_sub,
                initiating_identity_kind, workload_initiator, seal_attestation, key_scopes,
                running_states, edge_id,
                security_context_name, parent_execution_id
            FROM workflow_executions
            WHERE tenant_id = $1 AND id = $2
            "#,
        )
        .bind(tenant_id.as_str())
        .bind(id.0)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| {
            tracing::error!(
                target: "execution_lookup",
                tenant_id = %tenant_id,
                workflow_execution_id = %id,
                error = %e,
                "workflow execution lookup error"
            );
            RepositoryError::Database(e.to_string())
        })?;

        if row.is_none() {
            tracing::warn!(
                target: "execution_lookup",
                tenant_id = %tenant_id,
                workflow_execution_id = %id,
                "workflow execution not found in tenant scope"
            );
        }

        if let Some(row) = row {
            let id: uuid::Uuid = row.get("id");
            let workflow_id: uuid::Uuid = row.get("workflow_id");
            let input_val: serde_json::Value = row.get("input_params");
            let status_str: String = row.get("status");
            let current_state_str: String = row.get("current_state");
            let blackboard_val: serde_json::Value = row.get("blackboard");
            let state_outputs_val: serde_json::Value = row.get("state_outputs");
            let final_output: Option<serde_json::Value> = row.get("final_output");
            let started_at: chrono::DateTime<chrono::Utc> = row.get("started_at");
            let last_transition_at: chrono::DateTime<chrono::Utc> = row.get("last_transition_at");
            let initiating_user_sub: Option<String> = row.get("initiating_user_sub");
            let initiating_identity_kind = identity_kind_of(&row);

            let status = match status_str.as_str() {
                "pending" => ExecutionStatus::Pending,
                "running" => ExecutionStatus::Running,
                "completed" => ExecutionStatus::Completed,
                "failed" => ExecutionStatus::Failed,
                "cancelled" => ExecutionStatus::Cancelled,
                _ => ExecutionStatus::Pending,
            };

            // Reconstructs blackboard and state_outputs from JSONB
            let blackboard =
                Blackboard::from_json(&blackboard_val).unwrap_or_else(|_| Blackboard::new());

            let state_outputs: HashMap<StateName, serde_json::Value> = state_outputs_val
                .as_object()
                .map(|obj| {
                    obj.iter()
                        .filter_map(|(k, v)| {
                            StateName::new(k)
                                .ok()
                                .map(|state_name| (state_name, v.clone()))
                        })
                        .collect()
                })
                .unwrap_or_default();

            Ok(Some(WorkflowExecution {
                key_scopes: recorded_key_scopes(&row),
                workload_initiator: recorded_workload(&row),
                seal_attestation: recorded_seal_attestation(&row),
                parent_execution_id: recorded_parent(&row),
                id: ExecutionId(id),
                workflow_id: WorkflowId(workflow_id),
                tenant_id: tenant_id.clone(),
                status,
                current_state: StateName::new(&current_state_str)
                    .unwrap_or_else(|_| StateName::new("start").unwrap()),
                running_states: recorded_running_states(&row),
                edge_id: recorded_edge(&row),
                blackboard,
                input: input_val,
                state_outputs,
                final_output,
                started_at,
                last_transition_at,
                initiating_user_sub,
                initiating_identity_kind,
                security_context_name: row.get("security_context_name"),
            }))
        } else {
            Ok(None)
        }
    }

    async fn find_tenant_id_by_execution(
        &self,
        id: ExecutionId,
    ) -> Result<Option<TenantId>, RepositoryError> {
        let row = sqlx::query(
            r#"
            SELECT tenant_id
            FROM workflow_executions
            WHERE id = $1
            "#,
        )
        .bind(id.0)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;

        row.map(|row| {
            let tenant_id: String = row.get("tenant_id");
            TenantId::from_string(&tenant_id).map_err(|e| {
                RepositoryError::Database(format!("Invalid tenant_id '{tenant_id}': {e}"))
            })
        })
        .transpose()
    }

    async fn find_active_for_tenant(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
        let rows = sqlx::query(
            r#"
            SELECT
                id, workflow_id, input_params, status,
                current_state, blackboard, state_outputs,
                final_output,
                started_at, last_transition_at, initiating_user_sub,
                initiating_identity_kind, workload_initiator, seal_attestation, key_scopes,
                running_states, edge_id,
                security_context_name
            FROM workflow_executions
            WHERE tenant_id = $1 AND status = 'running'
            "#,
        )
        .bind(tenant_id.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;

        let mut executions = Vec::new();
        for row in rows {
            let id: uuid::Uuid = row.get("id");
            let workflow_id: uuid::Uuid = row.get("workflow_id");
            let input_val: serde_json::Value = row.get("input_params");
            let status_str: String = row.get("status");
            let current_state_str: String = row.get("current_state");
            let blackboard_val: serde_json::Value = row.get("blackboard");
            let state_outputs_val: serde_json::Value = row.get("state_outputs");
            let final_output: Option<serde_json::Value> = row.get("final_output");
            let started_at: chrono::DateTime<chrono::Utc> = row.get("started_at");
            let last_transition_at: chrono::DateTime<chrono::Utc> = row.get("last_transition_at");
            let initiating_user_sub: Option<String> = row.get("initiating_user_sub");
            let initiating_identity_kind = identity_kind_of(&row);

            let status = match status_str.as_str() {
                "running" => ExecutionStatus::Running,
                _ => ExecutionStatus::Running,
            };

            let blackboard =
                Blackboard::from_json(&blackboard_val).unwrap_or_else(|_| Blackboard::new());

            let state_outputs: HashMap<StateName, serde_json::Value> = state_outputs_val
                .as_object()
                .map(|obj| {
                    obj.iter()
                        .filter_map(|(k, v)| {
                            StateName::new(k)
                                .ok()
                                .map(|state_name| (state_name, v.clone()))
                        })
                        .collect()
                })
                .unwrap_or_default();

            executions.push(WorkflowExecution {
                key_scopes: recorded_key_scopes(&row),
                workload_initiator: recorded_workload(&row),
                seal_attestation: recorded_seal_attestation(&row),
                parent_execution_id: recorded_parent(&row),
                id: ExecutionId(id),
                workflow_id: WorkflowId(workflow_id),
                tenant_id: tenant_id.clone(),
                status,
                current_state: StateName::new(&current_state_str)
                    .unwrap_or_else(|_| StateName::new("start").unwrap()),
                running_states: recorded_running_states(&row),
                edge_id: recorded_edge(&row),
                blackboard,
                input: input_val,
                state_outputs,
                final_output,
                started_at,
                last_transition_at,
                initiating_user_sub,
                initiating_identity_kind,
                security_context_name: row.get("security_context_name"),
            });
        }
        Ok(executions)
    }

    async fn find_by_workflow_for_tenant(
        &self,
        tenant_id: &TenantId,
        workflow_id: WorkflowId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
        let rows = sqlx::query(
            r#"
            SELECT
                id, workflow_id, input_params, status,
                current_state, blackboard, state_outputs,
                final_output,
                started_at, last_transition_at, initiating_user_sub,
                initiating_identity_kind, workload_initiator, seal_attestation, key_scopes,
                running_states, edge_id,
                security_context_name
            FROM workflow_executions
            WHERE tenant_id = $1 AND workflow_id = $2
              AND archived_at IS NULL
            ORDER BY started_at DESC
            LIMIT $3 OFFSET $4
            "#,
        )
        .bind(tenant_id.as_str())
        .bind(workflow_id.0)
        .bind(limit as i64)
        .bind(offset as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;

        let mut executions = Vec::with_capacity(rows.len());
        for row in rows {
            let id: uuid::Uuid = row.get("id");
            let workflow_id: uuid::Uuid = row.get("workflow_id");
            let input_val: serde_json::Value = row.get("input_params");
            let status_str: String = row.get("status");
            let current_state_str: String = row.get("current_state");
            let blackboard_val: serde_json::Value = row.get("blackboard");
            let state_outputs_val: serde_json::Value = row.get("state_outputs");
            let final_output: Option<serde_json::Value> = row.get("final_output");
            let started_at: chrono::DateTime<chrono::Utc> = row.get("started_at");
            let last_transition_at: chrono::DateTime<chrono::Utc> = row.get("last_transition_at");
            let initiating_user_sub: Option<String> = row.get("initiating_user_sub");
            let initiating_identity_kind = identity_kind_of(&row);

            let status = match status_str.as_str() {
                "pending" => ExecutionStatus::Pending,
                "running" => ExecutionStatus::Running,
                "completed" => ExecutionStatus::Completed,
                "failed" => ExecutionStatus::Failed,
                "cancelled" => ExecutionStatus::Cancelled,
                _ => ExecutionStatus::Pending,
            };

            let blackboard =
                Blackboard::from_json(&blackboard_val).unwrap_or_else(|_| Blackboard::new());

            let state_outputs: HashMap<StateName, serde_json::Value> = state_outputs_val
                .as_object()
                .map(|obj| {
                    obj.iter()
                        .filter_map(|(key, value)| {
                            StateName::new(key)
                                .ok()
                                .map(|state_name| (state_name, value.clone()))
                        })
                        .collect()
                })
                .unwrap_or_default();

            executions.push(WorkflowExecution {
                key_scopes: recorded_key_scopes(&row),
                workload_initiator: recorded_workload(&row),
                seal_attestation: recorded_seal_attestation(&row),
                parent_execution_id: recorded_parent(&row),
                id: ExecutionId(id),
                workflow_id: WorkflowId(workflow_id),
                tenant_id: tenant_id.clone(),
                status,
                current_state: StateName::new(&current_state_str)
                    .unwrap_or_else(|_| StateName::new("start").unwrap()),
                running_states: recorded_running_states(&row),
                edge_id: recorded_edge(&row),
                blackboard,
                input: input_val,
                state_outputs,
                final_output,
                started_at,
                last_transition_at,
                initiating_user_sub,
                initiating_identity_kind,
                security_context_name: row.get("security_context_name"),
            });
        }

        Ok(executions)
    }

    async fn append_event(
        &self,
        execution_id: ExecutionId,
        sequence_number: i64,
        event_type: String,
        payload: serde_json::Value,
        iteration_number: Option<u8>,
    ) -> Result<(), RepositoryError> {
        let iteration_val = iteration_number.map(|n| n as i16);

        sqlx::query(
            r#"
            INSERT INTO execution_events (
                execution_id, sequence_number, event_type, event_payload, iteration_number
            )
            VALUES ($1, $2, $3, $4, $5)
            ON CONFLICT (execution_id, sequence_number) DO NOTHING
            "#,
        )
        .bind(execution_id.0)
        .bind(sequence_number)
        .bind(event_type)
        .bind(payload)
        .bind(iteration_val)
        .execute(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(format!("Failed to append execution event: {e}")))?;

        // Also update iteration_count if this is an iteration event
        if iteration_number.is_some() {
            sqlx::query(
                r#"
                UPDATE workflow_executions 
                SET iteration_count = GREATEST(iteration_count, $2)
                WHERE id = $1
                "#,
            )
            .bind(execution_id.0)
            .bind(iteration_val)
            .execute(&self.pool)
            .await
            .map_err(|e| {
                RepositoryError::Database(format!("Failed to update iteration_count: {e}"))
            })?;
        }

        Ok(())
    }

    async fn find_events_by_execution(
        &self,
        id: ExecutionId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<crate::domain::workflow::WorkflowExecutionEventRecord>, RepositoryError> {
        let rows = sqlx::query(
            r#"
            SELECT sequence_number, event_type, event_payload,
                   iteration_number, created_at
            FROM execution_events
            WHERE execution_id = $1
            ORDER BY sequence_number ASC
            LIMIT $2 OFFSET $3
            "#,
        )
        .bind(id.0)
        .bind(limit as i64)
        .bind(offset as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(format!("Failed to query execution events: {e}")))?;

        let records = rows
            .into_iter()
            .map(|row| {
                let sequence: i64 = row.get("sequence_number");
                let event_type: String = row.get("event_type");
                let payload: serde_json::Value = row.get("event_payload");
                let iteration_number: Option<i16> = row.get("iteration_number");
                let recorded_at: chrono::DateTime<chrono::Utc> = row.get("created_at");
                crate::domain::workflow::WorkflowExecutionEventRecord {
                    sequence,
                    event_type,
                    state_name: None,
                    iteration_number: iteration_number.map(|n| n as u8),
                    payload,
                    recorded_at,
                }
            })
            .collect();

        Ok(records)
    }

    async fn find_step_events(
        &self,
        id: ExecutionId,
    ) -> Result<Vec<crate::domain::workflow::WorkflowExecutionEventRecord>, RepositoryError> {
        // A page follows a run by asking every few seconds, and an event can
        // hold the whole blackboard: only what the steps say is read.
        let rows = sqlx::query(
            r#"
            SELECT sequence_number, event_type, iteration_number, created_at,
                   jsonb_build_object(
                       'timestamp', event_payload->'timestamp',
                       'state_name', event_payload->'state_name',
                       'parent_state_name', event_payload->'parent_state_name',
                       'child_execution_id', event_payload->'child_execution_id',
                       'mode', event_payload->'mode',
                       'error', event_payload->'error',
                       'output', jsonb_build_object(
                           'status', event_payload->'output'->'status',
                           'error', event_payload->'output'->'error'
                       )
                   ) AS event_payload
            FROM execution_events
            WHERE execution_id = $1 AND sequence_number < $2 AND event_type = ANY($3)
            ORDER BY sequence_number ASC
            "#,
        )
        .bind(id.0)
        .bind(crate::domain::repository::LOCAL_SEQUENCE_START)
        .bind(crate::domain::repository::STEP_EVENT_TYPES.to_vec())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(format!("Failed to query step events: {e}")))?;
        Ok(rows
            .into_iter()
            .map(|row| {
                let iteration_number: Option<i16> = row.get("iteration_number");
                crate::domain::workflow::WorkflowExecutionEventRecord {
                    sequence: row.get("sequence_number"),
                    event_type: row.get("event_type"),
                    state_name: None,
                    iteration_number: iteration_number.map(|n| n as u8),
                    payload: row.get("event_payload"),
                    recorded_at: row.get("created_at"),
                }
            })
            .collect())
    }

    async fn find_running_with_latest_event_for_tenant(
        &self,
        tenant_id: &TenantId,
    ) -> Result<
        Vec<(
            WorkflowExecution,
            Option<crate::domain::workflow::WorkflowExecutionEventRecord>,
        )>,
        RepositoryError,
    > {
        let executions = self.find_active_for_tenant(tenant_id).await?;
        if executions.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<uuid::Uuid> = executions.iter().map(|execution| execution.id.0).collect();
        let rows = sqlx::query(
            r#"
            SELECT DISTINCT ON (execution_id)
                execution_id, sequence_number, event_type, event_payload,
                iteration_number, created_at
            FROM execution_events
            WHERE execution_id = ANY($1) AND sequence_number < $2
            ORDER BY execution_id, sequence_number DESC
            "#,
        )
        .bind(&ids)
        .bind(crate::domain::repository::LOCAL_SEQUENCE_START)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| {
            RepositoryError::Database(format!("Failed to query latest execution events: {e}"))
        })?;

        let mut latest: HashMap<uuid::Uuid, crate::domain::workflow::WorkflowExecutionEventRecord> =
            HashMap::new();
        for row in rows {
            let execution_id: uuid::Uuid = row.get("execution_id");
            let iteration_number: Option<i16> = row.get("iteration_number");
            latest.insert(
                execution_id,
                crate::domain::workflow::WorkflowExecutionEventRecord {
                    sequence: row.get("sequence_number"),
                    event_type: row.get("event_type"),
                    state_name: None,
                    iteration_number: iteration_number.map(|n| n as u8),
                    payload: row.get("event_payload"),
                    recorded_at: row.get("created_at"),
                },
            );
        }
        Ok(executions
            .into_iter()
            .map(|execution| {
                let event = latest.remove(&execution.id.0);
                (execution, event)
            })
            .collect())
    }

    async fn find_gated_runs_for_initiator(
        &self,
        tenant_id: &TenantId,
        initiating_user_sub: &str,
        page: &crate::domain::repository::GatedRunsPage,
    ) -> Result<Vec<crate::domain::repository::GatedRun>, RepositoryError> {
        // A gate post's time: its payload's RFC 3339 `timestamp`, else the
        // row's time (a post without one never reads back as a gate).
        // Columns the gate list does not read come back empty.
        let rows = sqlx::query(
            r#"
            WITH posts AS (
                SELECT g.execution_id, max(g.posted_at) AS newest_gate_at
                FROM (
                    SELECT e.execution_id,
                        CASE WHEN e.event_payload->>'timestamp' ~
                            '^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[+-]\d{2}:\d{2})$'
                        THEN (e.event_payload->>'timestamp')::timestamptz
                        ELSE e.created_at END AS posted_at
                    FROM execution_events e
                    JOIN workflow_executions w ON w.id = e.execution_id
                    WHERE w.tenant_id = $1
                      AND (w.initiating_user_sub = $2
                           OR ($7 AND w.workload_initiator IS NOT NULL))
                      AND e.event_type = 'HumanInputRequested'
                ) g
                WHERE $3::timestamptz IS NULL OR g.posted_at <= $3
                GROUP BY g.execution_id
            )
            SELECT
                w.id, w.workflow_id, '{}'::jsonb AS input_params, w.status,
                w.current_state, '{}'::jsonb AS blackboard,
                '{}'::jsonb AS state_outputs, NULL::jsonb AS final_output,
                w.started_at, w.last_transition_at, w.initiating_user_sub,
                w.initiating_identity_kind, w.workload_initiator, w.seal_attestation, w.key_scopes,
                w.security_context_name, w.edge_id,
                p.newest_gate_at,
                (SELECT CASE WHEN f.ephemeral THEN f.name || '@' || f.version ELSE f.name END
                 FROM workflows f
                 WHERE f.id = w.workflow_id AND f.tenant_id IN ($1, 'aegis-system')
                 ORDER BY (f.tenant_id = $1) DESC
                 LIMIT 1) AS workflow_name
            FROM posts p
            JOIN workflow_executions w ON w.id = p.execution_id
            WHERE $4::timestamptz IS NULL OR (p.newest_gate_at, w.id) < ($4, $5::uuid)
            ORDER BY p.newest_gate_at DESC, w.id DESC
            LIMIT $6
            "#,
        )
        .bind(tenant_id.as_str())
        .bind(initiating_user_sub)
        .bind(page.posted_until)
        .bind(page.after.as_ref().map(|(at, _)| *at))
        .bind(page.after.as_ref().map(|(_, id)| id.0))
        .bind(page.runs.map(|runs| runs as i64))
        .bind(page.workload_runs)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| {
            RepositoryError::Database(format!("Failed to query gated workflow executions: {e}"))
        })?;
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let runs: Vec<(
            WorkflowExecution,
            Option<String>,
            chrono::DateTime<chrono::Utc>,
        )> = rows
            .iter()
            .map(|row| {
                (
                    workflow_execution_from_row(row, tenant_id),
                    row.get("workflow_name"),
                    row.get("newest_gate_at"),
                )
            })
            .collect();

        let ids: Vec<uuid::Uuid> = runs
            .iter()
            .map(|(execution, _, _)| execution.id.0)
            .collect();
        let event_types: Vec<String> = crate::domain::repository::GATE_TRAIL_EVENT_TYPES
            .iter()
            .map(|event_type| event_type.to_string())
            .collect();
        let read_types: Vec<String> = crate::domain::repository::GATE_TRAIL_READ_EVENT_TYPES
            .iter()
            .map(|event_type| event_type.to_string())
            .collect();
        let dropped: Vec<String> = crate::domain::repository::GATE_TRAIL_DROPPED_FIELDS
            .iter()
            .map(|field| field.to_string())
            .collect();
        // As `narrow_gate_trail_payload`: `{}` for an event read only for
        // its type; else without the dropped fields, and a state exit's
        // `output` narrowed to a gate answer's fields.
        let rows = sqlx::query(
            r#"
            SELECT
                execution_id, sequence_number, event_type,
                CASE
                    WHEN NOT (event_type = ANY($3)) THEN '{}'::jsonb
                    WHEN event_type = 'WorkflowStateExited'
                         AND jsonb_typeof(event_payload) = 'object' THEN
                        jsonb_set(
                            event_payload - $4::text[],
                            '{output}',
                            jsonb_strip_nulls(jsonb_build_object(
                                'response', event_payload->'output'->'response',
                                'feedback', event_payload->'output'->'feedback',
                                'timeout', event_payload->'output'->'timeout',
                                'answered_by', event_payload->'output'->'answered_by'
                            ))
                        )
                    WHEN jsonb_typeof(event_payload) = 'object' THEN event_payload - $4::text[]
                    ELSE event_payload
                END AS event_payload,
                iteration_number, created_at
            FROM execution_events
            WHERE execution_id = ANY($1) AND event_type = ANY($2)
            ORDER BY execution_id, sequence_number ASC
            "#,
        )
        .bind(&ids)
        .bind(&event_types)
        .bind(&read_types)
        .bind(&dropped)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| {
            RepositoryError::Database(format!("Failed to query gate trail events: {e}"))
        })?;

        let mut trails: HashMap<
            uuid::Uuid,
            Vec<crate::domain::workflow::WorkflowExecutionEventRecord>,
        > = HashMap::new();
        for row in rows {
            let execution_id: uuid::Uuid = row.get("execution_id");
            let iteration_number: Option<i16> = row.get("iteration_number");
            trails.entry(execution_id).or_default().push(
                crate::domain::workflow::WorkflowExecutionEventRecord {
                    sequence: row.get("sequence_number"),
                    event_type: row.get("event_type"),
                    state_name: None,
                    iteration_number: iteration_number.map(|n| n as u8),
                    payload: row.get("event_payload"),
                    recorded_at: row.get("created_at"),
                },
            );
        }
        Ok(runs
            .into_iter()
            .map(|(execution, workflow_name, newest_gate_at)| {
                let trail = trails.remove(&execution.id.0).unwrap_or_default();
                crate::domain::repository::GatedRun {
                    execution,
                    workflow_name,
                    newest_gate_at,
                    trail,
                }
            })
            .collect())
    }

    async fn count_by_workflow_for_tenant(
        &self,
        tenant_id: &TenantId,
        workflow_id: crate::domain::workflow::WorkflowId,
    ) -> Result<i64, RepositoryError> {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM workflow_executions WHERE tenant_id = $1 AND workflow_id = $2",
        )
        .bind(tenant_id.as_str())
        .bind(workflow_id.0)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;
        Ok(count)
    }

    /// AEGIS ADR-148: a name's count is every version's, in one query.
    async fn count_by_workflows_for_tenant(
        &self,
        tenant_id: &TenantId,
        workflow_ids: &[crate::domain::workflow::WorkflowId],
    ) -> Result<i64, RepositoryError> {
        let ids: Vec<uuid::Uuid> = workflow_ids.iter().map(|id| id.0).collect();
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM workflow_executions WHERE tenant_id = $1 AND workflow_id = ANY($2)",
        )
        .bind(tenant_id.as_str())
        .bind(&ids)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;
        Ok(count)
    }

    async fn list_paginated_for_tenant(
        &self,
        tenant_id: &TenantId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
        let rows = sqlx::query(
            r#"
            SELECT
                id, workflow_id, input_params, status,
                current_state, blackboard, state_outputs,
                final_output,
                started_at, last_transition_at, initiating_user_sub,
                initiating_identity_kind, workload_initiator, seal_attestation, key_scopes,
                running_states, edge_id,
                security_context_name
            FROM workflow_executions
            WHERE tenant_id = $1 AND archived_at IS NULL
            ORDER BY started_at DESC
            LIMIT $2 OFFSET $3
            "#,
        )
        .bind(tenant_id.as_str())
        .bind(limit as i64)
        .bind(offset as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;

        let mut executions = Vec::new();
        for row in rows {
            let id: uuid::Uuid = row.get("id");
            let workflow_id: uuid::Uuid = row.get("workflow_id");
            let input_val: serde_json::Value = row.get("input_params");
            let status_str: String = row.get("status");
            let current_state_str: String = row.get("current_state");
            let blackboard_val: serde_json::Value = row.get("blackboard");
            let state_outputs_val: serde_json::Value = row.get("state_outputs");
            let final_output: Option<serde_json::Value> = row.get("final_output");
            let started_at: chrono::DateTime<chrono::Utc> = row.get("started_at");
            let last_transition_at: chrono::DateTime<chrono::Utc> = row.get("last_transition_at");
            let initiating_user_sub: Option<String> = row.get("initiating_user_sub");
            let initiating_identity_kind = identity_kind_of(&row);

            let status = match status_str.as_str() {
                "pending" => ExecutionStatus::Pending,
                "running" => ExecutionStatus::Running,
                "completed" => ExecutionStatus::Completed,
                "failed" => ExecutionStatus::Failed,
                "cancelled" => ExecutionStatus::Cancelled,
                _ => ExecutionStatus::Pending,
            };

            let blackboard =
                Blackboard::from_json(&blackboard_val).unwrap_or_else(|_| Blackboard::new());

            let state_outputs: HashMap<StateName, serde_json::Value> = state_outputs_val
                .as_object()
                .map(|obj| {
                    obj.iter()
                        .filter_map(|(k, v)| {
                            StateName::new(k)
                                .ok()
                                .map(|state_name| (state_name, v.clone()))
                        })
                        .collect()
                })
                .unwrap_or_default();

            executions.push(WorkflowExecution {
                key_scopes: recorded_key_scopes(&row),
                workload_initiator: recorded_workload(&row),
                seal_attestation: recorded_seal_attestation(&row),
                parent_execution_id: recorded_parent(&row),
                id: ExecutionId(id),
                workflow_id: WorkflowId(workflow_id),
                tenant_id: tenant_id.clone(),
                status,
                current_state: StateName::new(&current_state_str)
                    .unwrap_or_else(|_| StateName::new("start").unwrap()),
                running_states: recorded_running_states(&row),
                edge_id: recorded_edge(&row),
                blackboard,
                input: input_val,
                state_outputs,
                final_output,
                started_at,
                last_transition_at,
                initiating_user_sub,
                initiating_identity_kind,
                security_context_name: row.get("security_context_name"),
            });
        }
        Ok(executions)
    }

    async fn list_active(
        &self,
        tenant_id: Option<&TenantId>,
        workflow_id: Option<WorkflowId>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
        let rows = sqlx::query(
            r#"
            SELECT id, tenant_id
            FROM workflow_executions
            WHERE status IN ('pending', 'running')
              AND ($1::text IS NULL OR tenant_id = $1)
              AND ($2::uuid IS NULL OR workflow_id = $2)
            ORDER BY started_at DESC
            LIMIT $3 OFFSET $4
            "#,
        )
        .bind(tenant_id.map(|tenant| tenant.as_str()))
        .bind(workflow_id.map(|workflow| workflow.0))
        .bind(limit as i64)
        .bind(offset as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;

        let mut active = Vec::with_capacity(rows.len());
        for row in rows {
            let id: uuid::Uuid = row.get("id");
            let tenant: String = row.get("tenant_id");
            let tenant = TenantId::from_string(&tenant).map_err(|e| {
                RepositoryError::Serialization(format!("Invalid tenant_id in database: {e}"))
            })?;
            // A run that ended in between is answered as it now is.
            active.extend(self.find_by_id_for_tenant(&tenant, ExecutionId(id)).await?);
        }
        Ok(active)
    }

    /// An archived run is in no list.
    ///
    /// The columns a list shows: of the input where the run came from, and
    /// the beginning of its `intent` only where asked; of the blackboard and
    /// the outputs nothing.
    async fn list_rows(
        &self,
        of: &WorkflowRunsOf,
        with_intent: bool,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<WorkflowRunListRow>, RepositoryError> {
        let held = match of {
            WorkflowRunsOf::EveryTenant => "TRUE",
            WorkflowRunsOf::Tenant(_) => "tenant_id = $4",
            WorkflowRunsOf::Workflow(..) => "tenant_id = $4 AND workflow_id = $5",
            WorkflowRunsOf::Active { .. } => {
                "status IN ('pending', 'running') \
                 AND ($4::text IS NULL OR tenant_id = $4) \
                 AND ($5::uuid IS NULL OR workflow_id = $5)"
            }
        };
        let carbon_pipeline = origin_columns();
        let sql = format!(
            r#"
            SELECT
                id, tenant_id, workflow_id, status, current_state, running_states, edge_id,
                started_at, last_transition_at, initiating_user_sub,
                initiating_identity_kind, workload_initiator,
                CASE WHEN $1 AND jsonb_typeof(input_params->'intent') = 'string'
                     THEN left(input_params->>'intent', {LISTED_INTENT_CHARS})
                END AS intent_start,
                {carbon_pipeline} AS carbon_pipeline
            FROM workflow_executions
            WHERE {held} AND archived_at IS NULL
            ORDER BY started_at DESC, id DESC
            LIMIT $2 OFFSET $3
            "#
        );
        let query = sqlx::query(&sql)
            .bind(with_intent)
            .bind(i64::try_from(limit).unwrap_or(i64::MAX))
            .bind(i64::try_from(offset).unwrap_or(i64::MAX));
        let query = match of {
            WorkflowRunsOf::EveryTenant => query,
            WorkflowRunsOf::Tenant(tenant) => query.bind(tenant.as_str()),
            WorkflowRunsOf::Workflow(tenant, workflow) => {
                query.bind(tenant.as_str()).bind(workflow.0)
            }
            WorkflowRunsOf::Active { tenant, workflow } => query
                .bind(tenant.as_ref().map(|tenant| tenant.as_str()))
                .bind(workflow.map(|workflow| workflow.0)),
        };
        let rows = query
            .fetch_all(&self.pool)
            .await
            .map_err(|e| RepositoryError::Database(e.to_string()))?;

        let mut listed = Vec::with_capacity(rows.len());
        for row in &rows {
            let tenant: String = row.get("tenant_id");
            let tenant_id = TenantId::from_string(&tenant).map_err(|e| {
                RepositoryError::Serialization(format!("Invalid tenant_id in database: {e}"))
            })?;
            let status: String = row.get("status");
            let current_state: String = row.get("current_state");
            let user_sub: Option<String> = row.get("initiating_user_sub");
            let carbon_pipeline: Option<serde_json::Value> = row.get("carbon_pipeline");
            listed.push(WorkflowRunListRow {
                id: ExecutionId(row.get("id")),
                workflow_id: WorkflowId(row.get("workflow_id")),
                tenant_id,
                status: match status.as_str() {
                    "running" => ExecutionStatus::Running,
                    "completed" => ExecutionStatus::Completed,
                    "failed" => ExecutionStatus::Failed,
                    "cancelled" => ExecutionStatus::Cancelled,
                    _ => ExecutionStatus::Pending,
                },
                current_state: StateName::new(&current_state)
                    .unwrap_or_else(|_| StateName::new("start").unwrap()),
                running_states: recorded_running_states(row),
                edge_id: recorded_edge(row),
                started_at: row.get("started_at"),
                last_transition_at: row.get("last_transition_at"),
                started_by: WorkflowExecution::starter_recorded(
                    recorded_workload(row).as_ref(),
                    identity_kind_of(row).as_ref(),
                    user_sub.as_deref(),
                ),
                origin: WorkflowExecution::origin_recorded(
                    carbon_pipeline.as_ref(),
                    user_sub.is_some(),
                ),
                intent_start: row.get("intent_start"),
            });
        }
        Ok(listed)
    }

    async fn list_paginated_all(
        &self,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
        let rows = sqlx::query(
            r#"
            SELECT
                id, tenant_id, workflow_id, input_params, status,
                current_state, blackboard, state_outputs,
                final_output,
                started_at, last_transition_at, initiating_user_sub,
                initiating_identity_kind, workload_initiator, seal_attestation, key_scopes,
                running_states, edge_id,
                security_context_name
            FROM workflow_executions
            WHERE archived_at IS NULL
            ORDER BY started_at DESC
            LIMIT $1 OFFSET $2
            "#,
        )
        .bind(limit as i64)
        .bind(offset as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;

        let mut executions = Vec::new();
        for row in rows {
            let id: uuid::Uuid = row.get("id");
            let tenant_id_str: String = row.get("tenant_id");
            let workflow_id: uuid::Uuid = row.get("workflow_id");
            let input_val: serde_json::Value = row.get("input_params");
            let status_str: String = row.get("status");
            let current_state_str: String = row.get("current_state");
            let blackboard_val: serde_json::Value = row.get("blackboard");
            let state_outputs_val: serde_json::Value = row.get("state_outputs");
            let final_output: Option<serde_json::Value> = row.get("final_output");
            let started_at: chrono::DateTime<chrono::Utc> = row.get("started_at");
            let last_transition_at: chrono::DateTime<chrono::Utc> = row.get("last_transition_at");
            let initiating_user_sub: Option<String> = row.get("initiating_user_sub");
            let initiating_identity_kind = identity_kind_of(&row);

            let tenant_id = TenantId::from_string(&tenant_id_str).map_err(|e| {
                RepositoryError::Serialization(format!("Invalid tenant_id in database: {e}"))
            })?;

            let status = match status_str.as_str() {
                "pending" => ExecutionStatus::Pending,
                "running" => ExecutionStatus::Running,
                "completed" => ExecutionStatus::Completed,
                "failed" => ExecutionStatus::Failed,
                "cancelled" => ExecutionStatus::Cancelled,
                _ => ExecutionStatus::Pending,
            };

            let blackboard =
                Blackboard::from_json(&blackboard_val).unwrap_or_else(|_| Blackboard::new());

            let state_outputs: HashMap<StateName, serde_json::Value> = state_outputs_val
                .as_object()
                .map(|obj| {
                    obj.iter()
                        .filter_map(|(k, v)| {
                            StateName::new(k)
                                .ok()
                                .map(|state_name| (state_name, v.clone()))
                        })
                        .collect()
                })
                .unwrap_or_default();

            executions.push(WorkflowExecution {
                key_scopes: recorded_key_scopes(&row),
                workload_initiator: recorded_workload(&row),
                seal_attestation: recorded_seal_attestation(&row),
                parent_execution_id: recorded_parent(&row),
                id: ExecutionId(id),
                workflow_id: WorkflowId(workflow_id),
                tenant_id,
                status,
                current_state: StateName::new(&current_state_str)
                    .unwrap_or_else(|_| StateName::new("start").unwrap()),
                running_states: recorded_running_states(&row),
                edge_id: recorded_edge(&row),
                blackboard,
                input: input_val,
                state_outputs,
                final_output,
                started_at,
                last_transition_at,
                initiating_user_sub,
                initiating_identity_kind,
                security_context_name: row.get("security_context_name"),
            });
        }
        Ok(executions)
    }
}

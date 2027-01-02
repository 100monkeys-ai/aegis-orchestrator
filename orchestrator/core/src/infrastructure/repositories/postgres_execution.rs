// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! PostgreSQL Execution Repository
//!
//! Provides PostgreSQL-backed persistence for agent execution state and history.
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure
//! - **Purpose:** Persist execution state, iterations, and results
//! - **Integration:** Domain ExecutionRepository → PostgreSQL executions table
//!
//! # Schema
//!
//! The `executions` table stores:
//! - Execution metadata (ID, agent ID, status, timestamps)
//! - Input parameters (JSONB)
//! - Iteration history (JSONB array with LLM interactions)
//! - Final output and error messages
//! - Execution hierarchy (parent/child relationships)
//!
//! The `execution_steps` table stores the steps of a try, one row for each
//! (migration 206; aegis-architecture ITEM-642). A try's steps are read from
//! its rows and, where it has none, from its iteration in
//! `executions.iterations`, where every run stored before the table keeps
//! them. A save of a run never copies the steps of a try's rows into the
//! record.
//!
//! # Features
//!
//! - **Full History Tracking**: All iterations with token usage
//! - **Status Management**: Lifecycle state (pending → running → completed/failed)
//! - **Hierarchical Queries**: Support for agent-as-judge recursive execution trees
//! - **JSONB Indexing**: Efficient queries on structured execution data
//!
//! # Usage
//!
//! ```ignore
//! use sqlx::PgPool;
//! use repositories::PostgresExecutionRepository;
//!
//! let pool = PgPool::connect(&database_url).await?;
//! let repo = PostgresExecutionRepository::new(pool);
//!
//! // Save execution state
//! repo.save(&execution).await?;
//!
//! // Query by ID
//! let execution = repo.find_by_id(execution_id).await?;
//! ```

use crate::domain::agent::AgentId;
use crate::domain::cluster_membership::{ExecutionOwnership, NodeProcess};
use crate::domain::execution::{
    Execution, ExecutionHierarchy, ExecutionId, ExecutionInput, ExecutionStatus, Iteration,
    TrajectoryStep,
};
use crate::domain::repository::{
    ExecutionListRow, ExecutionRepository, ExecutionsOf, RepositoryError, LISTED_INTENT_CHARS,
};
use crate::domain::tenant::TenantId;
use anyhow::Result;
use async_trait::async_trait;
use sha2::{Digest, Sha256};
use sqlx::postgres::PgPool;
use sqlx::Row;

pub struct PostgresExecutionRepository {
    pool: PgPool,
    ownership: Option<std::sync::Arc<ExecutionOwnership>>,
}

impl PostgresExecutionRepository {
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            ownership: None,
        }
    }

    /// Claim and fence executions for this process once `ownership` names
    /// it (ADR-152 D5.1, D5.2); until then, and outside a cluster, writes
    /// are unconditional.
    pub fn with_ownership(mut self, ownership: std::sync::Arc<ExecutionOwnership>) -> Self {
        self.ownership = Some(ownership);
        self
    }

    fn owner(&self) -> Option<NodeProcess> {
        self.ownership.as_ref().and_then(|o| o.process().copied())
    }
}

/// The columns and values every save writes; the owner columns follow as
/// $21 and $22 when this process claims its executions, and the key scopes
/// come last.
const SAVE_INSERT: &str = r#"
            INSERT INTO executions (
                id, tenant_id, agent_id, input, status, iterations,
                current_iteration, max_iterations, final_output, error_message,
                container_uid, container_gid,
                started_at, completed_at, parent_execution_id,
                security_context_name, initiating_user_sub, timeout_seconds,
                initiating_user_kind, workload_initiator"#;

/// The status, the error and the time of an end already written stay: a save
/// of a copy read before the run ended changes none of them.
/// What a later save writes. The security context is not in it: a run keeps
/// the one it was created with (ADR-083 §1).
const SAVE_UPDATE: &str = r#"
            ON CONFLICT (id) DO UPDATE SET
                status = CASE WHEN executions.status IN ('pending', 'running')
                    THEN EXCLUDED.status ELSE executions.status END,
                iterations = EXCLUDED.iterations,
                current_iteration = EXCLUDED.current_iteration,
                final_output = EXCLUDED.final_output,
                error_message = CASE WHEN executions.status IN ('pending', 'running')
                    THEN EXCLUDED.error_message ELSE executions.error_message END,
                container_uid = EXCLUDED.container_uid,
                container_gid = EXCLUDED.container_gid,
                completed_at = CASE WHEN executions.status IN ('pending', 'running')
                    THEN EXCLUDED.completed_at ELSE executions.completed_at END,
                parent_execution_id = EXCLUDED.parent_execution_id,
                initiating_user_sub = EXCLUDED.initiating_user_sub,
                timeout_seconds = EXCLUDED.timeout_seconds,
                initiating_user_kind = EXCLUDED.initiating_user_kind,
                workload_initiator = EXCLUDED.workload_initiator,
                key_scopes = COALESCE(executions.key_scopes, EXCLUDED.key_scopes)"#;

/// A save by a process outside a cluster: no owner. Its update applies only
/// to the saving tenant's own row (ADR-056; aegis-architecture ITEM-315).
pub fn unowned_save_sql() -> String {
    format!(
        "{SAVE_INSERT},\n                key_scopes\n            )\n            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21){SAVE_UPDATE}\n            WHERE executions.tenant_id = EXCLUDED.tenant_id"
    )
}

/// A save by a cluster node (ADR-152 D5.1, D5.2): the INSERT claims the
/// execution for the process ($21, $22); the update applies only while that
/// process still owns it at epoch 0. Claims happen only here, when a process
/// creates an execution, so an owner's epoch is always 0; adoption
/// increments it and names the adopter, after which this statement affects
/// zero rows.
pub fn owned_save_sql() -> String {
    format!(
        "{SAVE_INSERT},\n                owner_node_id, owner_incarnation, key_scopes\n            )\n            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, $23){SAVE_UPDATE}\n            WHERE executions.owner_node_id = $21\n              AND executions.owner_incarnation = $22\n              AND executions.owner_epoch = 0\n              AND executions.tenant_id = EXCLUDED.tenant_id"
    )
}

/// What makes a save the write of a run's end: it applies only to a record
/// that has none yet.
const UNFINISHED_ONLY: &str = "\n              AND executions.status IN ('pending', 'running')";

/// The end of a run written by a process outside a cluster.
pub fn unowned_end_sql() -> String {
    format!("{}{UNFINISHED_ONLY}", unowned_save_sql())
}

/// The end of a run written by the cluster node that owns it.
pub fn owned_end_sql() -> String {
    format!("{}{UNFINISHED_ONLY}", owned_save_sql())
}

/// A cancel recorded on an unfinished execution of the tenant (ADR-152
/// D5.4); the first request's time is kept. Answers the owner.
pub const REQUEST_CANCEL_SQL: &str = r#"
            UPDATE executions
            SET cancel_requested_at = COALESCE(cancel_requested_at, now())
            WHERE tenant_id = $1 AND id = $2 AND status IN ('pending', 'running')
            RETURNING owner_node_id
            "#;

/// The restart pass on a cluster node (ADR-152 D5.6, and its Update of
/// 2026-12-12): this node's unfinished executions an earlier incarnation of
/// it left, and the unfinished executions no process owns (written by a
/// process outside the cluster, which no cluster process supervises and
/// adoption never reaches), taken by the current incarnation so that its
/// writes ending them apply. A row two nodes race for is taken once: the
/// second update re-reads it owned and skips it.
pub const TAKE_OWN_UNFINISHED_SQL: &str = r#"
            UPDATE executions
            SET owner_node_id = $1, owner_incarnation = $2
            WHERE status IN ('running', 'pending')
              AND owner_epoch = 0
              AND ((owner_node_id = $1 AND owner_incarnation < $2)
                   OR owner_node_id IS NULL)
            RETURNING id
            "#;

/// The sweep of executions past their deadline on a cluster node (ADR-040,
/// Update of 2026-12-12): the unfinished executions the current incarnation
/// owns at epoch 0, never a peer's or an earlier incarnation's.
pub const OWN_UNFINISHED_SQL: &str = r#"
            SELECT id FROM executions
            WHERE owner_node_id = $1
              AND owner_incarnation = $2
              AND owner_epoch = 0
              AND status IN ('running', 'pending')
            ORDER BY started_at DESC
            "#;

/// The unfinished executions of the tenant below one, at every depth, also
/// below one that has ended; `UNION` reads each once.
pub const UNFINISHED_BELOW_SQL: &str = r#"
            WITH RECURSIVE below AS (
                SELECT id, status, started_at FROM executions
                WHERE tenant_id = $1 AND parent_execution_id = $2
                UNION
                SELECT e.id, e.status, e.started_at FROM executions e
                JOIN below b ON e.parent_execution_id = b.id
                WHERE e.tenant_id = $1
            )
            SELECT id FROM below
            WHERE status IN ('running', 'pending')
            ORDER BY started_at, id
            "#;

/// The lock a write of steps takes on its run's record, outside a cluster:
/// the record of the tenant's own execution, answering the number of tries
/// it records. The record itself is not written.
pub const STEPS_RUN_LOCK_UNOWNED_SQL: &str = r#"
            SELECT current_iteration FROM executions
            WHERE id = $1 AND tenant_id = $2
            FOR UPDATE
            "#;

/// The same lock on a cluster node (ADR-152 D5.2): taken only while this
/// process owns the execution at epoch 0, and held until the steps are
/// stored, so an adoption comes wholly before the write or wholly after it.
pub const STEPS_RUN_LOCK_OWNED_SQL: &str = r#"
            SELECT current_iteration FROM executions
            WHERE id = $1 AND tenant_id = $2
              AND owner_node_id = $3
              AND owner_incarnation = $4
              AND owner_epoch = 0
            FOR UPDATE
            "#;

/// The place and digest of each step row of one try.
pub const STORED_STEPS_SQL: &str = r#"
            SELECT step_index, step_sha256 FROM execution_steps
            WHERE execution_id = $1 AND iteration = $2
            "#;

/// One step in its row: a new one, or one that changed since it was stored.
pub const STORE_STEP_SQL: &str = r#"
            INSERT INTO execution_steps (
                execution_id, tenant_id, iteration, step_index, step, step_sha256
            )
            VALUES ($1, $2, $3, $4, $5, $6)
            ON CONFLICT (execution_id, iteration, step_index) DO UPDATE SET
                step = EXCLUDED.step,
                step_sha256 = EXCLUDED.step_sha256,
                stored_at = now()
            "#;

/// The rows of a try past the steps it now holds.
pub const DROP_STEPS_FROM_SQL: &str = r#"
            DELETE FROM execution_steps
            WHERE execution_id = $1 AND iteration = $2 AND step_index >= $3
            "#;

/// The step rows of some executions, each try's in their order.
pub const STEPS_OF_SQL: &str = r#"
            SELECT execution_id, iteration, step FROM execution_steps
            WHERE execution_id = ANY($1)
            ORDER BY execution_id, iteration, step_index
            "#;

/// The tries of an execution that keep their steps in rows.
pub const TRIES_WITH_STEP_ROWS_SQL: &str = r#"
            SELECT DISTINCT iteration FROM execution_steps
            WHERE execution_id = $1
            "#;

/// Take out of the stored form of a run's iterations the steps of each try
/// numbered in `in_rows`: those steps are kept in rows of their own and are
/// not copied into the record. Every other try keeps what it holds, so the
/// steps a run stored before the rows keeps in its record are written back
/// as they were read.
pub fn without_steps_kept_in_rows(iterations: &mut serde_json::Value, in_rows: &[i32]) {
    let Some(iterations) = iterations.as_array_mut() else {
        return;
    };
    for iteration in iterations {
        let number = iteration.get("number").and_then(serde_json::Value::as_i64);
        let kept_in_rows = number.is_some_and(|n| in_rows.iter().any(|row| i64::from(*row) == n));
        if !kept_in_rows {
            continue;
        }
        if let Some(fields) = iteration.as_object_mut() {
            fields.insert("trajectory".to_string(), serde_json::Value::Null);
        }
    }
}

fn steps_error(error: sqlx::Error) -> RepositoryError {
    RepositoryError::Database(format!("Failed to store the steps: {error}"))
}

/// The identity kind recorded with an execution's person (AEGIS
/// security-audits/014 §5, B's caveat; migration 094). A row written before
/// it holds none; a value that does not read as a kind is treated as none,
/// so its caller rebuilds as before (fail closed).
fn recorded_kind(value: Option<serde_json::Value>) -> Option<crate::domain::iam::IdentityKind> {
    value.and_then(|v| serde_json::from_value(v).ok())
}

/// The workload recorded as an execution's starter (AEGIS ADR-164 W9;
/// migration 095). A value that does not read as one is none.
fn recorded_workload(
    value: Option<serde_json::Value>,
) -> Option<crate::domain::workload_identity_exchange::WorkloadInitiator> {
    value.and_then(|v| serde_json::from_value(v).ok())
}

impl PostgresExecutionRepository {
    /// Write the record, or, for the `end` of a run, write it only while it
    /// has none. Answers whether the write applied.
    async fn write(
        &self,
        tenant_id: &TenantId,
        execution: &Execution,
        end: bool,
    ) -> Result<bool, RepositoryError> {
        let mut iterations_json = serde_json::to_value(execution.iterations())
            .map_err(|e| RepositoryError::Serialization(e.to_string()))?;
        // The steps a try keeps in rows of their own stay there: a run read
        // with its steps is saved without copying them into its record.
        let in_rows: Vec<i32> = sqlx::query_scalar(TRIES_WITH_STEP_ROWS_SQL)
            .bind(execution.id.0)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| {
                RepositoryError::Database(format!(
                    "Failed to read which tries keep their steps in rows: {e}"
                ))
            })?;
        without_steps_kept_in_rows(&mut iterations_json, &in_rows);

        let input_json = serde_json::to_value(&execution.input)
            .map_err(|e| RepositoryError::Serialization(e.to_string()))?;

        // Extract final output and error from the execution state or last iteration
        let final_output = execution.iterations().last().and_then(|i| i.output.clone());

        let error_message = execution.error.clone();

        let status_str = match execution.status {
            ExecutionStatus::Pending => "pending",
            ExecutionStatus::Running => "running",
            ExecutionStatus::Completed => "completed",
            ExecutionStatus::Failed => "failed",
            ExecutionStatus::Cancelled => "cancelled",
        };

        // Note: the `executions` table currently has columns such as input, status, iterations,
        // current_iteration, max_iterations, final_output, error_message, started_at, and completed_at,
        // but does not have fields for `workflow_execution_id` or `hierarchy`.
        // If those fields become persisted later, extend the schema and `Execution` mapping here.

        let parent_execution_id = execution.hierarchy.parent_execution_id.map(|id| id.0);

        let owner = self.owner();
        let sql = match (owner.is_some(), end) {
            (true, false) => owned_save_sql(),
            (false, false) => unowned_save_sql(),
            (true, true) => owned_end_sql(),
            (false, true) => unowned_end_sql(),
        };
        let mut query = sqlx::query(&sql)
            .bind(execution.id.0)
            .bind(tenant_id.as_str())
            .bind(execution.agent_id.0)
            .bind(input_json)
            .bind(status_str)
            .bind(iterations_json)
            .bind(execution.iterations().len() as i32)
            .bind(execution.max_iterations as i32)
            .bind(final_output)
            .bind(error_message)
            .bind(execution.container_uid as i32)
            .bind(execution.container_gid as i32)
            .bind(execution.started_at)
            .bind(execution.ended_at)
            .bind(parent_execution_id)
            .bind(&execution.security_context_name)
            .bind(&execution.initiating_user_sub)
            .bind(execution.timeout_seconds.map(|s| s as i64))
            .bind(
                execution
                    .initiating_user_kind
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
            );
        if let Some(owner) = owner {
            query = query.bind(owner.node_id.0).bind(owner.incarnation.0);
        }
        query = query.bind(&execution.key_scopes);
        let result = query
            .execute(&self.pool)
            .await
            .map_err(|e| RepositoryError::Database(format!("Failed to save execution: {e}")))?;

        if result.rows_affected() == 0 {
            // ADR-056, defence in depth (aegis-architecture ITEM-315): the
            // update applies only to the saving tenant's own row, so an id
            // of another tenant's execution affects nothing; it is refused
            // as such, never taken for a fenced write or a silent success.
            let holder: Option<(String, String)> =
                sqlx::query_as("SELECT tenant_id, status FROM executions WHERE id = $1")
                    .bind(execution.id.0)
                    .fetch_optional(&self.pool)
                    .await
                    .map_err(|e| {
                        RepositoryError::Database(format!(
                            "Failed to read the execution's tenant: {e}"
                        ))
                    })?;
            if holder
                .as_ref()
                .is_some_and(|(tenant, _)| tenant != tenant_id.as_str())
            {
                return Err(RepositoryError::NotFound(format!(
                    "execution {} is not tenant {}'s; nothing was saved",
                    execution.id,
                    tenant_id.as_str()
                )));
            }
            let ended =
                holder.is_some_and(|(_, status)| !matches!(status.as_str(), "pending" | "running"));
            if end && ended {
                return Ok(false);
            }
            if owner.is_some() {
                if let Some(ownership) = &self.ownership {
                    ownership.fenced(execution.id);
                }
                return Err(RepositoryError::Fenced(execution.id.to_string()));
            }
        }

        Ok(true)
    }

    /// Put into each run of `executions` the steps its tries keep in rows of
    /// their own, in their order. A try with no row keeps what its record
    /// holds: the steps of a run stored before the rows.
    async fn attach_step_rows(&self, executions: &mut [Execution]) -> Result<(), RepositoryError> {
        if executions.is_empty() {
            return Ok(());
        }
        let ids: Vec<uuid::Uuid> = executions.iter().map(|e| e.id.0).collect();
        let rows: Vec<(uuid::Uuid, i32, serde_json::Value)> = sqlx::query_as(STEPS_OF_SQL)
            .bind(ids)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| RepositoryError::Database(format!("Failed to read the steps: {e}")))?;
        let mut steps: std::collections::HashMap<(uuid::Uuid, i32), Vec<TrajectoryStep>> =
            std::collections::HashMap::new();
        for (execution_id, iteration, step) in rows {
            let step: TrajectoryStep = serde_json::from_value(step).map_err(|e| {
                RepositoryError::Serialization(format!(
                    "Failed to deserialize a step of execution {execution_id}: {e}"
                ))
            })?;
            steps
                .entry((execution_id, iteration))
                .or_default()
                .push(step);
        }
        for execution in executions.iter_mut() {
            let id = execution.id.0;
            for iteration in execution.iterations.iter_mut() {
                if let Some(of_try) = steps.remove(&(id, i32::from(iteration.number))) {
                    iteration.trajectory = Some(of_try);
                }
            }
        }
        Ok(())
    }
}

/// The key scopes a row records (aa ITEM-417). A query that does not select
/// them answers none held, never none stored.
fn recorded_key_scopes(row: &sqlx::postgres::PgRow) -> Option<Vec<String>> {
    row.try_get::<Option<Vec<String>>, _>("key_scopes")
        .unwrap_or_else(|_| Some(Vec::new()))
}

#[async_trait]
impl ExecutionRepository for PostgresExecutionRepository {
    async fn save_for_tenant(
        &self,
        tenant_id: &TenantId,
        execution: &Execution,
    ) -> Result<(), RepositoryError> {
        self.write(tenant_id, execution, false).await.map(|_| ())
    }

    async fn end_for_tenant(
        &self,
        tenant_id: &TenantId,
        execution: &Execution,
    ) -> Result<bool, RepositoryError> {
        self.write(tenant_id, execution, true).await
    }

    async fn find_by_id_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<Option<Execution>, RepositoryError> {
        let Some(record) = self.find_record_for_tenant(tenant_id, id).await? else {
            return Ok(None);
        };
        let mut read = vec![record];
        self.attach_step_rows(&mut read).await?;
        Ok(read.pop())
    }

    async fn find_record_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<Option<Execution>, RepositoryError> {
        tracing::debug!(
            target: "execution_lookup",
            tenant_id = %tenant_id,
            execution_id = %id,
            "fetching execution"
        );
        let row = sqlx::query(
            r#"
            SELECT
                id, agent_id, input, status, iterations, max_iterations,
                container_uid, container_gid,
                started_at, completed_at, error_message,
                parent_execution_id, security_context_name, initiating_user_sub, timeout_seconds,
                initiating_user_kind, workload_initiator, key_scopes
            FROM executions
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
                execution_id = %id,
                error = %e,
                "execution lookup error"
            );
            RepositoryError::Database(e.to_string())
        })?;

        if row.is_none() {
            tracing::warn!(
                target: "execution_lookup",
                tenant_id = %tenant_id,
                execution_id = %id,
                "execution not found in tenant scope"
            );
        }

        if let Some(row) = row {
            let id: uuid::Uuid = row.get("id");
            let agent_id: uuid::Uuid = row.get("agent_id");
            let status_str: String = row.get("status");
            let input_val: serde_json::Value = row.get("input");
            let iterations_val: serde_json::Value = row.get("iterations");
            let max_iterations: i32 = row.get("max_iterations");
            let container_uid: i32 = row.get("container_uid");
            let container_gid: i32 = row.get("container_gid");
            let started_at: chrono::DateTime<chrono::Utc> = row.get("started_at");
            let completed_at: Option<chrono::DateTime<chrono::Utc>> = row.get("completed_at");
            let error_message: Option<String> = row.get("error_message");
            let parent_execution_id: Option<uuid::Uuid> = row.get("parent_execution_id");
            let security_context_name: String = row.get("security_context_name");
            let initiating_user_sub: Option<String> = row.get("initiating_user_sub");
            let initiating_user_kind = recorded_kind(row.get("initiating_user_kind"));
            let timeout_seconds: Option<i64> = row.get("timeout_seconds");

            let status = match status_str.as_str() {
                "pending" => Ok(ExecutionStatus::Pending),
                "running" => Ok(ExecutionStatus::Running),
                "completed" => Ok(ExecutionStatus::Completed),
                "failed" => Ok(ExecutionStatus::Failed),
                "cancelled" => Ok(ExecutionStatus::Cancelled),
                other => Err(RepositoryError::Serialization(format!(
                    "Unknown execution status value from database: '{other}'"
                ))),
            }?;

            let input: ExecutionInput = serde_json::from_value(input_val).map_err(|e| {
                RepositoryError::Serialization(format!("Failed to deserialize input: {e}"))
            })?;

            // There is a weird issue where iterations might be stored as property of Execution,
            // but Execution struct has explicit `iterations: Vec<Iteration>`.
            // The `iterations` column is JSONB array.
            let iterations: Vec<Iteration> =
                serde_json::from_value(iterations_val).map_err(|e| {
                    RepositoryError::Serialization(format!("Failed to deserialize iterations: {e}"))
                })?;

            let max_iterations_u8 = u8::try_from(max_iterations).map_err(|_| {
                RepositoryError::Serialization(format!(
                    "Invalid max_iterations value {max_iterations}: expected 0-255"
                ))
            })?;

            let hierarchy = match parent_execution_id {
                None => ExecutionHierarchy::root(ExecutionId(id)),
                Some(parent_id) => {
                    // NOTE: Only `parent_execution_id` is persisted, so we cannot
                    // reliably reconstruct full multi-level ancestry here without
                    // additional queries. We therefore preserve the direct parent link
                    // and use a minimal non-zero depth to indicate that this execution
                    // is at least one level below some root. The true depth and full
                    // path may be greater and cannot be reconstructed without further
                    // queries.
                    ExecutionHierarchy {
                        parent_execution_id: Some(ExecutionId(parent_id)),
                        depth: 1,
                        path: vec![ExecutionId(id)],
                        swarm_id: None,
                    }
                }
            };

            let container_uid_u32 = u32::try_from(container_uid).map_err(|_| {
                RepositoryError::Serialization(format!(
                    "Invalid container_uid value (expected non-negative i32): {container_uid}"
                ))
            })?;

            let container_gid_u32 = u32::try_from(container_gid).map_err(|_| {
                RepositoryError::Serialization(format!(
                    "Invalid container_gid value (expected non-negative i32): {container_gid}"
                ))
            })?;

            Ok(Some(Execution {
                key_scopes: recorded_key_scopes(&row),
                workload_initiator: recorded_workload(row.get("workload_initiator")),
                id: ExecutionId(id),
                agent_id: AgentId(agent_id),
                tenant_id: tenant_id.clone(),
                status,
                iterations,
                max_iterations: max_iterations_u8,
                container_uid: container_uid_u32,
                container_gid: container_gid_u32,
                input,
                started_at,
                ended_at: completed_at,
                error: error_message,
                hierarchy,
                security_context_name,
                initiating_user_sub,
                initiating_user_kind,
                timeout_seconds: timeout_seconds.and_then(|s| u64::try_from(s).ok()),
            }))
        } else {
            Ok(None)
        }
    }

    async fn find_by_agent_for_tenant(
        &self,
        tenant_id: &TenantId,
        agent_id: AgentId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Execution>, RepositoryError> {
        let rows = sqlx::query(
            r#"
            SELECT
                id, agent_id, input, status, iterations, max_iterations,
                container_uid, container_gid,
                started_at, completed_at, error_message, parent_execution_id,
                security_context_name, initiating_user_sub, timeout_seconds,
                initiating_user_kind, workload_initiator, key_scopes
            FROM executions
            WHERE tenant_id = $1 AND agent_id = $2
              AND archived_at IS NULL
            ORDER BY started_at DESC
            LIMIT $3 OFFSET $4
            "#,
        )
        .bind(tenant_id.as_str())
        .bind(agent_id.0)
        .bind(limit as i64)
        .bind(offset as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;

        let mut executions = Vec::new();
        for row in rows {
            // Mapping logic matches `find_by_id`; this loop stays local to the async query path.
            let id: uuid::Uuid = row.get("id");
            let agent_id: uuid::Uuid = row.get("agent_id");
            let status_str: String = row.get("status");
            let input_val: serde_json::Value = row.get("input");
            let iterations_val: serde_json::Value = row.get("iterations");
            let max_iterations: i32 = row.get("max_iterations");
            let container_uid: i32 = row.get("container_uid");
            let container_gid: i32 = row.get("container_gid");
            let started_at: chrono::DateTime<chrono::Utc> = row.get("started_at");
            let completed_at: Option<chrono::DateTime<chrono::Utc>> = row.get("completed_at");
            let error_message: Option<String> = row.get("error_message");
            let parent_execution_id: Option<uuid::Uuid> = row.get("parent_execution_id");
            let security_context_name: String = row.get("security_context_name");
            let initiating_user_sub: Option<String> = row.get("initiating_user_sub");
            let initiating_user_kind = recorded_kind(row.get("initiating_user_kind"));
            let timeout_seconds: Option<i64> = row.get("timeout_seconds");

            let status = match status_str.as_str() {
                "pending" => Ok(ExecutionStatus::Pending),
                "running" => Ok(ExecutionStatus::Running),
                "completed" => Ok(ExecutionStatus::Completed),
                "failed" => Ok(ExecutionStatus::Failed),
                "cancelled" => Ok(ExecutionStatus::Cancelled),
                other => Err(RepositoryError::Serialization(format!(
                    "Unknown execution status value from database: '{other}'"
                ))),
            }?;

            let input: ExecutionInput = serde_json::from_value(input_val).map_err(|e| {
                RepositoryError::Serialization(format!(
                    "Failed to deserialize execution input: {e}"
                ))
            })?;
            let iterations: Vec<Iteration> =
                serde_json::from_value(iterations_val).map_err(|e| {
                    RepositoryError::Serialization(format!("Failed to deserialize iterations: {e}"))
                })?;

            let max_iterations_u8 = u8::try_from(max_iterations).map_err(|_| {
                RepositoryError::Serialization(format!(
                    "Invalid max_iterations value {max_iterations}: expected 0-255"
                ))
            })?;

            let hierarchy = match parent_execution_id {
                Some(parent_id) => ExecutionHierarchy {
                    parent_execution_id: Some(ExecutionId(parent_id)),
                    depth: 1,
                    path: vec![ExecutionId(id)],
                    swarm_id: None,
                },
                None => ExecutionHierarchy::root(ExecutionId(id)),
            };

            let container_uid_u32 = u32::try_from(container_uid).map_err(|_| {
                RepositoryError::Serialization(format!(
                    "Invalid container_uid value (expected non-negative i32): {container_uid}"
                ))
            })?;

            let container_gid_u32 = u32::try_from(container_gid).map_err(|_| {
                RepositoryError::Serialization(format!(
                    "Invalid container_gid value (expected non-negative i32): {container_gid}"
                ))
            })?;

            executions.push(Execution {
                key_scopes: recorded_key_scopes(&row),
                workload_initiator: recorded_workload(row.get("workload_initiator")),
                id: ExecutionId(id),
                agent_id: AgentId(agent_id),
                tenant_id: tenant_id.clone(),
                status,
                iterations,
                max_iterations: max_iterations_u8,
                container_uid: container_uid_u32,
                container_gid: container_gid_u32,
                input,
                started_at,
                ended_at: completed_at,
                error: error_message,
                hierarchy,
                security_context_name,
                initiating_user_sub,
                initiating_user_kind,
                timeout_seconds: timeout_seconds.and_then(|s| u64::try_from(s).ok()),
            });
        }

        self.attach_step_rows(&mut executions).await?;
        Ok(executions)
    }

    async fn find_by_workflow_for_tenant(
        &self,
        tenant_id: &TenantId,
        workflow_id: crate::domain::workflow::WorkflowId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Execution>, RepositoryError> {
        let rows = sqlx::query(
            r#"
            SELECT
                e.id, e.agent_id, e.input, e.status, e.iterations, e.max_iterations,
                e.container_uid, e.container_gid,
                e.started_at, e.completed_at, e.error_message, e.parent_execution_id,
                e.security_context_name, e.initiating_user_sub, e.timeout_seconds,
                e.initiating_user_kind, e.workload_initiator, e.key_scopes
            FROM executions e
            INNER JOIN workflow_executions we
                ON e.input->>'workflow_execution_id' = we.id::text
            WHERE e.tenant_id = $1 AND we.workflow_id = $2
              AND e.archived_at IS NULL
            ORDER BY e.started_at DESC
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

        let mut executions = Vec::new();
        for row in rows {
            let id: uuid::Uuid = row.get("id");
            let agent_id: uuid::Uuid = row.get("agent_id");
            let status_str: String = row.get("status");
            let input_val: serde_json::Value = row.get("input");
            let iterations_val: serde_json::Value = row.get("iterations");
            let max_iterations: i32 = row.get("max_iterations");
            let container_uid: i32 = row.get("container_uid");
            let container_gid: i32 = row.get("container_gid");
            let started_at: chrono::DateTime<chrono::Utc> = row.get("started_at");
            let completed_at: Option<chrono::DateTime<chrono::Utc>> = row.get("completed_at");
            let error_message: Option<String> = row.get("error_message");
            let parent_execution_id: Option<uuid::Uuid> = row.get("parent_execution_id");
            let security_context_name: String = row.get("security_context_name");
            let initiating_user_sub: Option<String> = row.get("initiating_user_sub");
            let initiating_user_kind = recorded_kind(row.get("initiating_user_kind"));
            let timeout_seconds: Option<i64> = row.get("timeout_seconds");

            let status = match status_str.as_str() {
                "pending" => Ok(ExecutionStatus::Pending),
                "running" => Ok(ExecutionStatus::Running),
                "completed" => Ok(ExecutionStatus::Completed),
                "failed" => Ok(ExecutionStatus::Failed),
                "cancelled" => Ok(ExecutionStatus::Cancelled),
                other => Err(RepositoryError::Serialization(format!(
                    "Unknown execution status value from database: '{other}'"
                ))),
            }?;

            let input: ExecutionInput = serde_json::from_value(input_val).map_err(|e| {
                RepositoryError::Serialization(format!(
                    "Failed to deserialize execution input: {e}"
                ))
            })?;
            let iterations: Vec<Iteration> =
                serde_json::from_value(iterations_val).map_err(|e| {
                    RepositoryError::Serialization(format!("Failed to deserialize iterations: {e}"))
                })?;

            let max_iterations_u8 = u8::try_from(max_iterations).map_err(|_| {
                RepositoryError::Serialization(format!(
                    "Invalid max_iterations value {max_iterations}: expected 0-255"
                ))
            })?;

            let hierarchy = match parent_execution_id {
                Some(parent_id) => ExecutionHierarchy {
                    parent_execution_id: Some(ExecutionId(parent_id)),
                    depth: 1,
                    path: vec![ExecutionId(id)],
                    swarm_id: None,
                },
                None => ExecutionHierarchy::root(ExecutionId(id)),
            };

            let container_uid_u32 = u32::try_from(container_uid).map_err(|_| {
                RepositoryError::Serialization(format!(
                    "Invalid container_uid value (expected non-negative i32): {container_uid}"
                ))
            })?;

            let container_gid_u32 = u32::try_from(container_gid).map_err(|_| {
                RepositoryError::Serialization(format!(
                    "Invalid container_gid value (expected non-negative i32): {container_gid}"
                ))
            })?;

            executions.push(Execution {
                key_scopes: recorded_key_scopes(&row),
                workload_initiator: recorded_workload(row.get("workload_initiator")),
                id: ExecutionId(id),
                agent_id: AgentId(agent_id),
                tenant_id: tenant_id.clone(),
                status,
                iterations,
                max_iterations: max_iterations_u8,
                container_uid: container_uid_u32,
                container_gid: container_gid_u32,
                input,
                started_at,
                ended_at: completed_at,
                error: error_message,
                hierarchy,
                security_context_name,
                initiating_user_sub,
                initiating_user_kind,
                timeout_seconds: timeout_seconds.and_then(|s| u64::try_from(s).ok()),
            });
        }

        self.attach_step_rows(&mut executions).await?;
        Ok(executions)
    }

    async fn find_by_workflow_execution_for_tenant(
        &self,
        tenant_id: &TenantId,
        workflow_execution_id: uuid::Uuid,
    ) -> Result<Vec<Execution>, RepositoryError> {
        // The step's workflow execution is in its stored input (the gRPC
        // ExecuteAgent request's `workflow_execution_id`); the column of the
        // same name is never written (AEGIS ADR-005 I9, P4 and P5).
        let ids: Vec<uuid::Uuid> = sqlx::query_scalar(
            r#"
            SELECT id FROM executions
            WHERE tenant_id = $1 AND input->>'workflow_execution_id' = $2
            ORDER BY started_at ASC, id ASC
            "#,
        )
        .bind(tenant_id.as_str())
        .bind(workflow_execution_id.to_string())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;

        let mut executions = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(execution) = self
                .find_by_id_for_tenant(tenant_id, ExecutionId(id))
                .await?
            {
                executions.push(execution);
            }
        }
        Ok(executions)
    }

    async fn read_steps_of_workflow_execution_for_tenant(
        &self,
        tenant_id: &TenantId,
        workflow_execution_id: uuid::Uuid,
    ) -> Result<Vec<Result<Execution, (ExecutionId, RepositoryError)>>, RepositoryError> {
        // The same steps as `find_by_workflow_execution_for_tenant`, each row
        // read on its own: one that cannot be read is its id with the error,
        // never left out (AEGIS ADR-131 U32a).
        let ids: Vec<uuid::Uuid> = sqlx::query_scalar(
            r#"
            SELECT id FROM executions
            WHERE tenant_id = $1 AND input->>'workflow_execution_id' = $2
            ORDER BY started_at ASC, id ASC
            "#,
        )
        .bind(tenant_id.as_str())
        .bind(workflow_execution_id.to_string())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;

        let mut steps = Vec::with_capacity(ids.len());
        for id in ids {
            let id = ExecutionId(id);
            steps.push(match self.find_by_id_for_tenant(tenant_id, id).await {
                Ok(Some(execution)) => Ok(execution),
                Ok(None) => Err((id, RepositoryError::NotFound(format!("execution {id}")))),
                Err(error) => Err((id, error)),
            });
        }
        Ok(steps)
    }

    async fn find_started_by_for_tenant(
        &self,
        tenant_id: &TenantId,
        person: &str,
        agent_id: Option<AgentId>,
        workflow_ids: &[crate::domain::workflow::WorkflowId],
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Execution>, RepositoryError> {
        let workflow_ids: Option<Vec<uuid::Uuid>> =
            (!workflow_ids.is_empty()).then(|| workflow_ids.iter().map(|id| id.0).collect());
        let ids: Vec<uuid::Uuid> = sqlx::query_scalar(
            r#"
            SELECT e.id FROM executions e
            WHERE e.tenant_id = $1 AND e.initiating_user_sub = $2
              AND e.archived_at IS NULL
              AND ($3::uuid IS NULL OR e.agent_id = $3)
              AND ($4::uuid[] IS NULL OR EXISTS (
                  SELECT 1 FROM workflow_executions we
                  WHERE we.id::text = e.input->>'workflow_execution_id'
                    AND we.workflow_id = ANY($4)
              ))
            ORDER BY e.started_at DESC, e.id DESC
            LIMIT $5 OFFSET $6
            "#,
        )
        .bind(tenant_id.as_str())
        .bind(person)
        .bind(agent_id.map(|id| id.0))
        .bind(workflow_ids)
        .bind(limit as i64)
        .bind(offset as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;

        let mut executions = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(execution) = self
                .find_by_id_for_tenant(tenant_id, ExecutionId(id))
                .await?
            {
                executions.push(execution);
            }
        }
        Ok(executions)
    }

    async fn find_recent_for_tenant(
        &self,
        tenant_id: &TenantId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Execution>, RepositoryError> {
        let rows = sqlx::query(
            r#"
            SELECT
                id, agent_id, input, status, iterations, max_iterations,
                container_uid, container_gid,
                started_at, completed_at, error_message, parent_execution_id,
                security_context_name, initiating_user_sub, timeout_seconds,
                initiating_user_kind, workload_initiator, key_scopes
            FROM executions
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
            let agent_id: uuid::Uuid = row.get("agent_id");
            let status_str: String = row.get("status");
            let input_val: serde_json::Value = row.get("input");
            let iterations_val: serde_json::Value = row.get("iterations");
            let max_iterations: i32 = row.get("max_iterations");
            let container_uid: i32 = row.get("container_uid");
            let container_gid: i32 = row.get("container_gid");
            let started_at: chrono::DateTime<chrono::Utc> = row.get("started_at");
            let completed_at: Option<chrono::DateTime<chrono::Utc>> = row.get("completed_at");
            let error_message: Option<String> = row.get("error_message");
            let parent_execution_id: Option<uuid::Uuid> = row.get("parent_execution_id");
            let security_context_name: String = row.get("security_context_name");
            let initiating_user_sub: Option<String> = row.get("initiating_user_sub");
            let initiating_user_kind = recorded_kind(row.get("initiating_user_kind"));
            let timeout_seconds: Option<i64> = row.get("timeout_seconds");

            let status = match status_str.as_str() {
                "pending" => Ok(ExecutionStatus::Pending),
                "running" => Ok(ExecutionStatus::Running),
                "completed" => Ok(ExecutionStatus::Completed),
                "failed" => Ok(ExecutionStatus::Failed),
                "cancelled" => Ok(ExecutionStatus::Cancelled),
                other => Err(RepositoryError::Serialization(format!(
                    "Unknown execution status value from database: '{other}'"
                ))),
            }?;

            let input: ExecutionInput = serde_json::from_value(input_val).map_err(|e| {
                RepositoryError::Serialization(format!(
                    "Failed to deserialize execution input: {e}"
                ))
            })?;
            let iterations: Vec<Iteration> =
                serde_json::from_value(iterations_val).map_err(|e| {
                    RepositoryError::Serialization(format!("Failed to deserialize iterations: {e}"))
                })?;

            let max_iterations_u8 = u8::try_from(max_iterations).map_err(|_| {
                RepositoryError::Serialization(format!(
                    "Invalid max_iterations value {max_iterations}: expected 0-255"
                ))
            })?;

            let hierarchy = match parent_execution_id {
                Some(parent_id) => ExecutionHierarchy {
                    parent_execution_id: Some(ExecutionId(parent_id)),
                    depth: 1,
                    path: vec![ExecutionId(id)],
                    swarm_id: None,
                },
                None => ExecutionHierarchy::root(ExecutionId(id)),
            };

            let container_uid_u32 = u32::try_from(container_uid).map_err(|_| {
                RepositoryError::Serialization(format!(
                    "Invalid container_uid value (expected non-negative i32): {container_uid}"
                ))
            })?;

            let container_gid_u32 = u32::try_from(container_gid).map_err(|_| {
                RepositoryError::Serialization(format!(
                    "Invalid container_gid value (expected non-negative i32): {container_gid}"
                ))
            })?;

            executions.push(Execution {
                key_scopes: recorded_key_scopes(&row),
                workload_initiator: recorded_workload(row.get("workload_initiator")),
                id: ExecutionId(id),
                agent_id: AgentId(agent_id),
                tenant_id: tenant_id.clone(),
                status,
                iterations,
                max_iterations: max_iterations_u8,
                container_uid: container_uid_u32,
                container_gid: container_gid_u32,
                input,
                started_at,
                ended_at: completed_at,
                error: error_message,
                hierarchy,
                security_context_name,
                initiating_user_sub,
                initiating_user_kind,
                timeout_seconds: timeout_seconds.and_then(|s| u64::try_from(s).ok()),
            });
        }
        self.attach_step_rows(&mut executions).await?;
        Ok(executions)
    }

    /// An archived execution is in no list.
    ///
    /// The columns a list shows: of the input the beginning of its intent,
    /// and only where asked; of the iterations their recorded number. A
    /// workflow's executions are those whose input names one of its runs (the
    /// column `workflow_execution_id` is never written). The daemon builds the
    /// index for it after its start (`later_indexes`).
    async fn list_rows(
        &self,
        of: &ExecutionsOf,
        with_intent: bool,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<ExecutionListRow>, RepositoryError> {
        let held = match of {
            ExecutionsOf::EveryTenant => "TRUE",
            ExecutionsOf::Tenant(_) => "tenant_id = $4",
            ExecutionsOf::Agent(..) => "tenant_id = $4 AND agent_id = $5",
            ExecutionsOf::Workflows(..) => {
                "tenant_id = $4 AND input->>'workflow_execution_id' IN \
                 (SELECT id::text FROM workflow_executions WHERE workflow_id = ANY($5))"
            }
            ExecutionsOf::StartedBy { .. } => {
                "tenant_id = $4 AND initiating_user_sub = $5 \
                 AND ($6::uuid IS NULL OR agent_id = $6) \
                 AND ($7::uuid[] IS NULL OR input->>'workflow_execution_id' IN \
                 (SELECT id::text FROM workflow_executions WHERE workflow_id = ANY($7)))"
            }
            // As `Execution::workload_binding` reads a record.
            ExecutionsOf::OfWorkload { .. } => {
                "tenant_id = $4 AND ($5::uuid IS NULL OR agent_id = $5) \
                 AND coalesce(workload_initiator->'binding'->>'id', \
                 initiating_user_kind->'Workload'->>'binding') = $6"
            }
            ExecutionsOf::Active { .. } => {
                "status IN ('pending', 'running') \
                 AND ($4::text IS NULL OR tenant_id = $4) \
                 AND ($5::text IS NULL OR initiating_user_sub = $5) \
                 AND ($6::uuid IS NULL OR agent_id = $6)"
            }
        };
        let sql = format!(
            r#"
            SELECT
                id, tenant_id, agent_id, status, started_at, completed_at, current_iteration,
                initiating_user_sub, initiating_user_kind, workload_initiator,
                CASE WHEN $1 THEN left(input->>'intent', {LISTED_INTENT_CHARS}) END AS intent_start
            FROM executions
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
            ExecutionsOf::EveryTenant => query,
            ExecutionsOf::Tenant(tenant) => query.bind(tenant.as_str()),
            ExecutionsOf::Agent(tenant, agent) => query.bind(tenant.as_str()).bind(agent.0),
            ExecutionsOf::Workflows(tenant, workflows) => query
                .bind(tenant.as_str())
                .bind(workflows.iter().map(|w| w.0).collect::<Vec<uuid::Uuid>>()),
            ExecutionsOf::StartedBy {
                tenant,
                person,
                agent,
                workflows,
            } => {
                let workflows: Option<Vec<uuid::Uuid>> =
                    (!workflows.is_empty()).then(|| workflows.iter().map(|w| w.0).collect());
                query
                    .bind(tenant.as_str())
                    .bind(person.as_str())
                    .bind(agent.map(|agent| agent.0))
                    .bind(workflows)
            }
            ExecutionsOf::OfWorkload {
                tenant,
                binding,
                agent,
            } => query
                .bind(tenant.as_str())
                .bind(agent.map(|agent| agent.0))
                .bind(binding.to_string()),
            ExecutionsOf::Active {
                tenant,
                person,
                agent,
            } => query
                .bind(tenant.as_ref().map(|tenant| tenant.as_str()))
                .bind(person.as_deref())
                .bind(agent.map(|agent| agent.0)),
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
            let status = match status.as_str() {
                "pending" => ExecutionStatus::Pending,
                "running" => ExecutionStatus::Running,
                "completed" => ExecutionStatus::Completed,
                "failed" => ExecutionStatus::Failed,
                "cancelled" => ExecutionStatus::Cancelled,
                other => {
                    return Err(RepositoryError::Serialization(format!(
                        "Unknown execution status value from database: '{other}'"
                    )))
                }
            };
            let iterations: i32 = row.get("current_iteration");
            let user_sub: Option<String> = row.get("initiating_user_sub");
            listed.push(ExecutionListRow {
                id: ExecutionId(row.get("id")),
                agent_id: AgentId(row.get("agent_id")),
                tenant_id,
                status,
                started_at: row.get("started_at"),
                ended_at: row.get("completed_at"),
                iteration_count: usize::try_from(iterations).unwrap_or_default(),
                started_by: crate::domain::workload_identity_exchange::RunStarter::of_record(
                    recorded_workload(row.get("workload_initiator")).as_ref(),
                    user_sub.as_deref(),
                    recorded_kind(row.get("initiating_user_kind")).as_ref(),
                ),
                intent_start: row.get("intent_start"),
            });
        }
        Ok(listed)
    }

    async fn list_recent_all_paginated(
        &self,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Execution>, RepositoryError> {
        let rows = sqlx::query(
            r#"
            SELECT
                id, tenant_id, agent_id, input, status, iterations, max_iterations,
                container_uid, container_gid,
                started_at, completed_at, error_message, parent_execution_id,
                security_context_name, initiating_user_sub, timeout_seconds,
                initiating_user_kind, workload_initiator, key_scopes
            FROM executions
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
            let agent_id: uuid::Uuid = row.get("agent_id");
            let status_str: String = row.get("status");
            let input_val: serde_json::Value = row.get("input");
            let iterations_val: serde_json::Value = row.get("iterations");
            let max_iterations: i32 = row.get("max_iterations");
            let container_uid: i32 = row.get("container_uid");
            let container_gid: i32 = row.get("container_gid");
            let started_at: chrono::DateTime<chrono::Utc> = row.get("started_at");
            let completed_at: Option<chrono::DateTime<chrono::Utc>> = row.get("completed_at");
            let error_message: Option<String> = row.get("error_message");
            let parent_execution_id: Option<uuid::Uuid> = row.get("parent_execution_id");
            let security_context_name: String = row.get("security_context_name");
            let initiating_user_sub: Option<String> = row.get("initiating_user_sub");
            let initiating_user_kind = recorded_kind(row.get("initiating_user_kind"));
            let timeout_seconds: Option<i64> = row.get("timeout_seconds");

            let tenant_id = TenantId::from_string(&tenant_id_str).map_err(|e| {
                RepositoryError::Serialization(format!("Invalid tenant_id in database: {e}"))
            })?;

            let status = match status_str.as_str() {
                "pending" => Ok(ExecutionStatus::Pending),
                "running" => Ok(ExecutionStatus::Running),
                "completed" => Ok(ExecutionStatus::Completed),
                "failed" => Ok(ExecutionStatus::Failed),
                "cancelled" => Ok(ExecutionStatus::Cancelled),
                other => Err(RepositoryError::Serialization(format!(
                    "Unknown execution status value from database: '{other}'"
                ))),
            }?;

            let input: ExecutionInput = serde_json::from_value(input_val).map_err(|e| {
                RepositoryError::Serialization(format!(
                    "Failed to deserialize execution input: {e}"
                ))
            })?;
            let iterations: Vec<Iteration> =
                serde_json::from_value(iterations_val).map_err(|e| {
                    RepositoryError::Serialization(format!("Failed to deserialize iterations: {e}"))
                })?;

            let max_iterations_u8 = u8::try_from(max_iterations).map_err(|_| {
                RepositoryError::Serialization(format!(
                    "Invalid max_iterations value {max_iterations}: expected 0-255"
                ))
            })?;

            let hierarchy = match parent_execution_id {
                Some(parent_id) => ExecutionHierarchy {
                    parent_execution_id: Some(ExecutionId(parent_id)),
                    depth: 1,
                    path: vec![ExecutionId(id)],
                    swarm_id: None,
                },
                None => ExecutionHierarchy::root(ExecutionId(id)),
            };

            let container_uid_u32 = u32::try_from(container_uid).map_err(|_| {
                RepositoryError::Serialization(format!(
                    "Invalid container_uid value (expected non-negative i32): {container_uid}"
                ))
            })?;

            let container_gid_u32 = u32::try_from(container_gid).map_err(|_| {
                RepositoryError::Serialization(format!(
                    "Invalid container_gid value (expected non-negative i32): {container_gid}"
                ))
            })?;

            executions.push(Execution {
                key_scopes: recorded_key_scopes(&row),
                workload_initiator: recorded_workload(row.get("workload_initiator")),
                id: ExecutionId(id),
                agent_id: AgentId(agent_id),
                tenant_id,
                status,
                iterations,
                max_iterations: max_iterations_u8,
                container_uid: container_uid_u32,
                container_gid: container_gid_u32,
                input,
                started_at,
                ended_at: completed_at,
                error: error_message,
                hierarchy,
                security_context_name,
                initiating_user_sub,
                initiating_user_kind,
                timeout_seconds: timeout_seconds.and_then(|s| u64::try_from(s).ok()),
            });
        }
        self.attach_step_rows(&mut executions).await?;
        Ok(executions)
    }

    async fn delete_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<(), RepositoryError> {
        sqlx::query(
            "DELETE FROM executions WHERE tenant_id = $1 AND id = $2 \
             AND status NOT IN ('running', 'pending')",
        )
        .bind(tenant_id.as_str())
        .bind(id.0)
        .execute(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;
        Ok(())
    }

    async fn count_by_agent_for_tenant(
        &self,
        tenant_id: &TenantId,
        agent_id: AgentId,
    ) -> Result<i64, RepositoryError> {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM executions WHERE tenant_id = $1 AND agent_id = $2",
        )
        .bind(tenant_id.as_str())
        .bind(agent_id.0)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;
        Ok(count)
    }

    /// The tenant holding execution `id`, for an operator's read of it (AEGIS
    /// DEC-83 c7; [`ExecutionRepository::find_by_id_for_operator`], which then
    /// reads the row through `find_by_id_for_tenant`).
    async fn tenant_of_execution_for_operator(
        &self,
        _operator: &crate::domain::repository::OperatorRead,
        id: ExecutionId,
    ) -> Result<Option<TenantId>, RepositoryError> {
        let tenant: Option<String> =
            sqlx::query_scalar("SELECT tenant_id FROM executions WHERE id = $1")
                .bind(id.0)
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| RepositoryError::Database(e.to_string()))?;
        tenant
            .map(|raw| {
                TenantId::from_string(&raw).map_err(|e| {
                    RepositoryError::Serialization(format!("Invalid tenant_id in database: {e}"))
                })
            })
            .transpose()
    }

    /// Look up an execution by ID without a tenant filter.
    ///
    /// Internal service-to-service use only. The caller holds a trusted orchestrator-
    /// provisioned ExecutionId and must use execution.tenant_id for all downstream
    /// tenant-scoped operations.
    async fn find_by_id_unscoped(
        &self,
        id: ExecutionId,
    ) -> Result<Option<Execution>, RepositoryError> {
        let Some(record) = self.find_record_unscoped(id).await? else {
            return Ok(None);
        };
        let mut read = vec![record];
        self.attach_step_rows(&mut read).await?;
        Ok(read.pop())
    }

    /// The run's record without a tenant filter and without the steps its
    /// tries keep in rows, under the trust rules of `find_by_id_unscoped`.
    async fn find_record_unscoped(
        &self,
        id: ExecutionId,
    ) -> Result<Option<Execution>, RepositoryError> {
        let row = sqlx::query(
            r#"
            SELECT
                id, tenant_id, agent_id, input, status, iterations, max_iterations,
                container_uid, container_gid,
                started_at, completed_at, error_message,
                parent_execution_id, security_context_name, initiating_user_sub, timeout_seconds,
                initiating_user_kind, workload_initiator, key_scopes
            FROM executions
            WHERE id = $1
            "#,
        )
        .bind(id.0)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;

        if let Some(row) = row {
            let id: uuid::Uuid = row.get("id");
            let tenant_id_str: String = row.get("tenant_id");
            let agent_id: uuid::Uuid = row.get("agent_id");
            let status_str: String = row.get("status");
            let input_val: serde_json::Value = row.get("input");
            let iterations_val: serde_json::Value = row.get("iterations");
            let max_iterations: i32 = row.get("max_iterations");
            let container_uid: i32 = row.get("container_uid");
            let container_gid: i32 = row.get("container_gid");
            let started_at: chrono::DateTime<chrono::Utc> = row.get("started_at");
            let completed_at: Option<chrono::DateTime<chrono::Utc>> = row.get("completed_at");
            let error_message: Option<String> = row.get("error_message");
            let parent_execution_id: Option<uuid::Uuid> = row.get("parent_execution_id");
            let security_context_name: String = row.get("security_context_name");
            let initiating_user_sub: Option<String> = row.get("initiating_user_sub");
            let initiating_user_kind = recorded_kind(row.get("initiating_user_kind"));
            let timeout_seconds: Option<i64> = row.get("timeout_seconds");

            let tenant_id = TenantId::from_string(&tenant_id_str).map_err(|e| {
                RepositoryError::Serialization(format!("Invalid tenant_id in database: {e}"))
            })?;

            let status = match status_str.as_str() {
                "pending" => Ok(ExecutionStatus::Pending),
                "running" => Ok(ExecutionStatus::Running),
                "completed" => Ok(ExecutionStatus::Completed),
                "failed" => Ok(ExecutionStatus::Failed),
                "cancelled" => Ok(ExecutionStatus::Cancelled),
                other => Err(RepositoryError::Serialization(format!(
                    "Unknown execution status value from database: '{other}'"
                ))),
            }?;

            let input: ExecutionInput = serde_json::from_value(input_val).map_err(|e| {
                RepositoryError::Serialization(format!("Failed to deserialize input: {e}"))
            })?;

            let iterations: Vec<Iteration> =
                serde_json::from_value(iterations_val).map_err(|e| {
                    RepositoryError::Serialization(format!("Failed to deserialize iterations: {e}"))
                })?;

            let max_iterations_u8 = u8::try_from(max_iterations).map_err(|_| {
                RepositoryError::Serialization(format!(
                    "Invalid max_iterations value {max_iterations}: expected 0-255"
                ))
            })?;

            let hierarchy = match parent_execution_id {
                None => ExecutionHierarchy::root(ExecutionId(id)),
                Some(parent_id) => ExecutionHierarchy {
                    parent_execution_id: Some(ExecutionId(parent_id)),
                    depth: 1,
                    path: vec![ExecutionId(id)],
                    swarm_id: None,
                },
            };

            let container_uid_u32 = u32::try_from(container_uid).map_err(|_| {
                RepositoryError::Serialization(format!(
                    "Invalid container_uid value (expected non-negative i32): {container_uid}"
                ))
            })?;

            let container_gid_u32 = u32::try_from(container_gid).map_err(|_| {
                RepositoryError::Serialization(format!(
                    "Invalid container_gid value (expected non-negative i32): {container_gid}"
                ))
            })?;

            Ok(Some(Execution {
                key_scopes: recorded_key_scopes(&row),
                workload_initiator: recorded_workload(row.get("workload_initiator")),
                id: ExecutionId(id),
                agent_id: AgentId(agent_id),
                tenant_id,
                status,
                iterations,
                max_iterations: max_iterations_u8,
                container_uid: container_uid_u32,
                container_gid: container_gid_u32,
                input,
                started_at,
                ended_at: completed_at,
                error: error_message,
                hierarchy,
                security_context_name,
                initiating_user_sub,
                initiating_user_kind,
                timeout_seconds: timeout_seconds.and_then(|s| u64::try_from(s).ok()),
            }))
        } else {
            Ok(None)
        }
    }

    async fn store_steps_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
        iteration: u8,
        steps: &[TrajectoryStep],
    ) -> Result<(), RepositoryError> {
        let owner = self.owner();
        let mut tx = self.pool.begin().await.map_err(steps_error)?;

        // The run's record is locked and not written: the steps are stored
        // only while the record is the tenant's and, on a cluster node, this
        // process's (ADR-152 D5.2).
        let lock = match owner {
            Some(owner) => sqlx::query_scalar::<_, i32>(STEPS_RUN_LOCK_OWNED_SQL)
                .bind(id.0)
                .bind(tenant_id.as_str())
                .bind(owner.node_id.0)
                .bind(owner.incarnation.0),
            None => sqlx::query_scalar::<_, i32>(STEPS_RUN_LOCK_UNOWNED_SQL)
                .bind(id.0)
                .bind(tenant_id.as_str()),
        };
        let tries: Option<i32> = lock.fetch_optional(&mut *tx).await.map_err(steps_error)?;
        let Some(tries) = tries else {
            let _ = tx.rollback().await;
            let holder: Option<String> =
                sqlx::query_scalar("SELECT tenant_id FROM executions WHERE id = $1")
                    .bind(id.0)
                    .fetch_optional(&self.pool)
                    .await
                    .map_err(steps_error)?;
            if owner.is_some() && holder.as_deref() == Some(tenant_id.as_str()) {
                if let Some(ownership) = &self.ownership {
                    ownership.fenced(id);
                }
                return Err(RepositoryError::Fenced(id.to_string()));
            }
            return Err(RepositoryError::NotFound(format!(
                "execution {id} is not tenant {}'s; no step was stored",
                tenant_id.as_str()
            )));
        };
        if iteration == 0 || i32::from(iteration) > tries {
            let _ = tx.rollback().await;
            return Err(RepositoryError::NotFound(format!(
                "execution {id} has no iteration {iteration}; no step was stored"
            )));
        }

        let stored: Vec<(i32, String)> = sqlx::query_as(STORED_STEPS_SQL)
            .bind(id.0)
            .bind(i32::from(iteration))
            .fetch_all(&mut *tx)
            .await
            .map_err(steps_error)?;
        let stored: std::collections::HashMap<i32, String> = stored.into_iter().collect();
        let too_many = || {
            RepositoryError::Serialization(format!(
                "execution {id} has more steps in iteration {iteration} than a row can number"
            ))
        };
        for (index, step) in steps.iter().enumerate() {
            let index = i32::try_from(index).map_err(|_| too_many())?;
            let bytes = serde_json::to_vec(step)
                .map_err(|e| RepositoryError::Serialization(e.to_string()))?;
            let digest = hex::encode(Sha256::digest(&bytes));
            if stored.get(&index) == Some(&digest) {
                continue;
            }
            drop(bytes);
            let step = serde_json::to_value(step)
                .map_err(|e| RepositoryError::Serialization(e.to_string()))?;
            sqlx::query(STORE_STEP_SQL)
                .bind(id.0)
                .bind(tenant_id.as_str())
                .bind(i32::from(iteration))
                .bind(index)
                .bind(step)
                .bind(digest)
                .execute(&mut *tx)
                .await
                .map_err(steps_error)?;
        }
        let held = i32::try_from(steps.len()).map_err(|_| too_many())?;
        if stored.keys().any(|index| *index >= held) {
            sqlx::query(DROP_STEPS_FROM_SQL)
                .bind(id.0)
                .bind(i32::from(iteration))
                .bind(held)
                .execute(&mut *tx)
                .await
                .map_err(steps_error)?;
        }
        tx.commit().await.map_err(steps_error)?;
        Ok(())
    }

    async fn count_running(&self, tenant_id: &TenantId) -> Result<u64, RepositoryError> {
        let count: i64 = sqlx::query_scalar(
            r#"
            SELECT COUNT(*) FROM executions
            WHERE tenant_id = $1 AND status IN ('running', 'pending')
            "#,
        )
        .bind(tenant_id.as_str())
        .fetch_one(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;
        Ok(count.max(0) as u64)
    }

    async fn request_cancel(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<Option<Option<crate::domain::cluster::NodeId>>, RepositoryError> {
        let owner: Option<Option<uuid::Uuid>> = sqlx::query_scalar(REQUEST_CANCEL_SQL)
            .bind(tenant_id.as_str())
            .bind(id.0)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| RepositoryError::Database(e.to_string()))?;
        Ok(owner.map(|o| o.map(crate::domain::cluster::NodeId)))
    }

    async fn cancel_requested(&self, id: ExecutionId) -> Result<bool, RepositoryError> {
        let requested: Option<bool> = sqlx::query_scalar(
            "SELECT cancel_requested_at IS NOT NULL FROM executions WHERE id = $1",
        )
        .bind(id.0)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;
        Ok(requested.unwrap_or(false))
    }

    async fn unfinished_below_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<Vec<ExecutionId>, RepositoryError> {
        let ids: Vec<uuid::Uuid> = sqlx::query_scalar(UNFINISHED_BELOW_SQL)
            .bind(tenant_id.as_str())
            .bind(id.0)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| RepositoryError::Database(e.to_string()))?;
        Ok(ids.into_iter().map(ExecutionId).collect())
    }

    async fn unfinished_for_tenant(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Vec<ExecutionId>, RepositoryError> {
        let ids: Vec<uuid::Uuid> = sqlx::query_scalar(
            r#"
            SELECT id FROM executions
            WHERE tenant_id = $1 AND status IN ('running', 'pending')
            ORDER BY started_at
            "#,
        )
        .bind(tenant_id.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;
        Ok(ids.into_iter().map(ExecutionId).collect())
    }

    async fn take_unfinished_left_by_earlier_process(
        &self,
    ) -> Result<Vec<Execution>, RepositoryError> {
        let ids: Vec<uuid::Uuid> = match self.owner() {
            Some(owner) => sqlx::query_scalar(TAKE_OWN_UNFINISHED_SQL)
                .bind(owner.node_id.0)
                .bind(owner.incarnation.0)
                .fetch_all(&self.pool)
                .await
                .map_err(|e| RepositoryError::Database(e.to_string()))?,
            None => sqlx::query_scalar(
                r#"
                SELECT id FROM executions
                WHERE status IN ('running', 'pending')
                ORDER BY started_at DESC
                "#,
            )
            .fetch_all(&self.pool)
            .await
            .map_err(|e| RepositoryError::Database(e.to_string()))?,
        };

        self.executions_by_id(ids).await
    }

    async fn unfinished_of_this_process(&self) -> Result<Vec<Execution>, RepositoryError> {
        let ids: Vec<uuid::Uuid> = match self.owner() {
            Some(owner) => sqlx::query_scalar(OWN_UNFINISHED_SQL)
                .bind(owner.node_id.0)
                .bind(owner.incarnation.0)
                .fetch_all(&self.pool)
                .await
                .map_err(|e| RepositoryError::Database(e.to_string()))?,
            None => sqlx::query_scalar(
                r#"
                SELECT id FROM executions
                WHERE status IN ('running', 'pending')
                ORDER BY started_at DESC
                "#,
            )
            .fetch_all(&self.pool)
            .await
            .map_err(|e| RepositoryError::Database(e.to_string()))?,
        };
        self.executions_by_id(ids).await
    }
}

impl PostgresExecutionRepository {
    /// The executions of `ids`, in that order, skipping any gone meanwhile.
    async fn executions_by_id(
        &self,
        ids: Vec<uuid::Uuid>,
    ) -> Result<Vec<Execution>, RepositoryError> {
        let mut executions = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(execution) = self.find_by_id_unscoped(ExecutionId(id)).await? {
                executions.push(execution);
            }
        }
        Ok(executions)
    }
}

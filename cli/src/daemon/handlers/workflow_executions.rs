// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Workflow execution handlers, log streaming, signal, cancel, remove, and helpers.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, Sse};
use axum::response::IntoResponse;
use axum::Json;
use sqlx::Row;
use uuid::Uuid;

use aegis_orchestrator_core::application::cancelled_run_agents::RunAgentsCanceller;
use aegis_orchestrator_core::application::correlated_activity_stream::stored_repository_row;
use aegis_orchestrator_core::application::goal_service::{
    cancel_ending_its_goal, CancelPathError, GoalService,
};
use aegis_orchestrator_core::application::run_access::may_remove_run;
use aegis_orchestrator_core::application::run_steps::{childs_group_is_told, is_told, Rendered};
use aegis_orchestrator_core::application::tool_approval_service::ToolApprovalService;
use aegis_orchestrator_core::domain::events::WorkflowEvent;
use aegis_orchestrator_core::domain::execution::{ExecutionError, ExecutionId};
use aegis_orchestrator_core::domain::iam::{IdentityKind, UserIdentity};
use aegis_orchestrator_core::domain::repository::{
    ListPage, WorkflowExecutionRepository, WorkflowRunListRow, WorkflowRunsOf,
};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::{WorkflowExecutionEventRecord, WorkflowId};
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::postgres_workflow_execution::PostgresWorkflowExecutionRepository;
use aegis_orchestrator_core::infrastructure::temporal_event_listener::ENDED_BY_ENGINE_SEQUENCE;
use aegis_orchestrator_core::infrastructure::temporal_proto::temporal::api::common::v1::WorkflowExecution as TemporalWorkflowExecution;
use aegis_orchestrator_core::infrastructure::temporal_proto::temporal::api::workflowservice::v1::DeleteWorkflowExecutionRequest;
use aegis_orchestrator_core::infrastructure::TemporalEventPayload;
use aegis_orchestrator_core::presentation::keycloak_auth::ScopeGuard;

use crate::daemon::handlers::{
    is_operator, next_offset_header, tenant_for_request, DEFAULT_MAX_EXECUTION_LIST_LIMIT,
};
use crate::daemon::ports::{
    cancel_workflow_run, CancelOutcome, TemporalGrpcRunControl, TemporalRunControl,
};
use crate::daemon::state::AppState;
use crate::daemon::temporal_helpers::{connect_temporal_workflow_client, temporal_namespace};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct WorkflowLogEventView {
    execution_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    workflow_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    workflow_name: Option<String>,
    event_type: String,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    state_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    iteration_number: Option<u8>,
    timestamp: String,
    details: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    temporal_workflow_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temporal_run_id: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct WorkflowExecutionTemporalLinkage {
    pub(crate) temporal_workflow_id: String,
    pub(crate) temporal_run_id: String,
}

#[derive(Debug, Clone, serde::Deserialize, Default)]
pub(crate) struct WorkflowLogQuery {
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    offset: Option<usize>,
}

pub(crate) async fn workflow_name_map_for_ids(
    workflow_repo: Arc<dyn aegis_orchestrator_core::domain::repository::WorkflowRepository>,
    tenant_id: &TenantId,
    workflow_ids: &[aegis_orchestrator_core::domain::workflow::WorkflowId],
) -> HashMap<Uuid, String> {
    workflow_repo
        .names_visible(tenant_id, workflow_ids)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|(id, name)| (id.0, name))
        .collect()
}

pub(crate) fn workflow_event_message(event: &WorkflowEvent) -> String {
    match event {
        WorkflowEvent::WorkflowExecutionStarted { .. } => "Workflow execution started".to_string(),
        WorkflowEvent::WorkflowStateEntered { state_name, .. } => {
            format!("Entered workflow state {state_name}")
        }
        WorkflowEvent::WorkflowHumanInputRequested { prompt, .. } => {
            format!("Waiting for human input: {prompt}")
        }
        WorkflowEvent::WorkflowStateExited { state_name, .. } => {
            format!("Exited workflow state {state_name}")
        }
        WorkflowEvent::WorkflowIterationStarted {
            iteration_number, ..
        } => format!("Workflow iteration {iteration_number} started"),
        WorkflowEvent::WorkflowIterationCompleted {
            iteration_number, ..
        } => format!("Workflow iteration {iteration_number} completed"),
        WorkflowEvent::WorkflowIterationFailed {
            iteration_number,
            error,
            ..
        } => format!("Workflow iteration {iteration_number} failed: {error}"),
        WorkflowEvent::WorkflowExecutionCompleted { .. } => {
            "Workflow execution completed".to_string()
        }
        WorkflowEvent::WorkflowExecutionFailed { reason, .. } => {
            format!("Workflow execution failed: {reason}")
        }
        WorkflowEvent::WorkflowExecutionCancelled { .. } => {
            "Workflow execution cancelled".to_string()
        }
        WorkflowEvent::WorkflowRegistered { name, .. } => {
            format!("Workflow {name} registered")
        }
        WorkflowEvent::WorkflowScopeChanged {
            workflow_name,
            new_scope,
            ..
        } => {
            format!("Workflow {workflow_name} scope changed to {new_scope}")
        }
        WorkflowEvent::SubworkflowTriggered {
            child_workflow_id,
            mode,
            parent_state_name,
            ..
        } => format!(
            "Subworkflow {child_workflow_id} triggered from state {parent_state_name} (mode: {mode})"
        ),
        WorkflowEvent::SubworkflowCompleted {
            child_execution_id,
            result_key,
            ..
        } => format!(
            "Subworkflow execution {child_execution_id} completed (result_key: {result_key})"
        ),
        WorkflowEvent::SubworkflowFailed {
            child_execution_id,
            reason,
            ..
        } => format!("Subworkflow execution {child_execution_id} failed: {reason}"),
        WorkflowEvent::IntentExecutionPipelineStarted { intent, .. } => {
            format!("Intent execution pipeline started: {intent}")
        }
        WorkflowEvent::IntentExecutionPipelineCompleted { final_result, .. } => {
            format!("Intent execution pipeline completed: {final_result}")
        }
        WorkflowEvent::IntentExecutionPipelineFailed { reason, .. } => {
            format!("Intent execution pipeline failed: {reason}")
        }
        WorkflowEvent::WorkflowRemoved { workflow_name, .. } => {
            format!("Workflow {workflow_name} removed")
        }
    }
}

pub(crate) fn workflow_event_type_name(event: &WorkflowEvent) -> &'static str {
    match event {
        WorkflowEvent::WorkflowRegistered { .. } => "WorkflowRegistered",
        WorkflowEvent::WorkflowScopeChanged { .. } => "WorkflowScopeChanged",
        WorkflowEvent::WorkflowExecutionStarted { .. } => "WorkflowExecutionStarted",
        WorkflowEvent::WorkflowStateEntered { .. } => "WorkflowStateEntered",
        WorkflowEvent::WorkflowHumanInputRequested { .. } => "HumanInputRequested",
        WorkflowEvent::WorkflowStateExited { .. } => "WorkflowStateExited",
        WorkflowEvent::WorkflowIterationStarted { .. } => "WorkflowIterationStarted",
        WorkflowEvent::WorkflowIterationCompleted { .. } => "WorkflowIterationCompleted",
        WorkflowEvent::WorkflowIterationFailed { .. } => "WorkflowIterationFailed",
        WorkflowEvent::WorkflowExecutionCompleted { .. } => "WorkflowExecutionCompleted",
        WorkflowEvent::WorkflowExecutionFailed { .. } => "WorkflowExecutionFailed",
        WorkflowEvent::WorkflowExecutionCancelled { .. } => "WorkflowExecutionCancelled",
        WorkflowEvent::SubworkflowTriggered { .. } => "SubworkflowTriggered",
        WorkflowEvent::SubworkflowCompleted { .. } => "SubworkflowCompleted",
        WorkflowEvent::SubworkflowFailed { .. } => "SubworkflowFailed",
        WorkflowEvent::IntentExecutionPipelineStarted { .. } => "IntentExecutionPipelineStarted",
        WorkflowEvent::IntentExecutionPipelineCompleted { .. } => {
            "IntentExecutionPipelineCompleted"
        }
        WorkflowEvent::IntentExecutionPipelineFailed { .. } => "IntentExecutionPipelineFailed",
        WorkflowEvent::WorkflowRemoved { .. } => "WorkflowRemoved",
    }
}

pub(crate) fn workflow_event_view_from_domain(
    event: &WorkflowEvent,
    workflow_name: Option<String>,
    workflow_id: Option<Uuid>,
    temporal_linkage: Option<&WorkflowExecutionTemporalLinkage>,
) -> WorkflowLogEventView {
    let (execution_id, state_name, iteration_number, timestamp, details) = match event {
        WorkflowEvent::WorkflowRegistered { registered_at, .. } => (
            Uuid::nil(),
            None,
            None,
            registered_at.to_rfc3339(),
            serde_json::to_value(event).unwrap_or(serde_json::Value::Null),
        ),
        WorkflowEvent::WorkflowScopeChanged { changed_at, .. } => (
            Uuid::nil(),
            None,
            None,
            changed_at.to_rfc3339(),
            serde_json::to_value(event).unwrap_or(serde_json::Value::Null),
        ),
        WorkflowEvent::WorkflowExecutionStarted {
            execution_id,
            started_at,
            ..
        } => (
            execution_id.0,
            None,
            None,
            started_at.to_rfc3339(),
            serde_json::to_value(event).unwrap_or(serde_json::Value::Null),
        ),
        WorkflowEvent::WorkflowStateEntered {
            execution_id,
            state_name,
            entered_at,
        } => (
            execution_id.0,
            Some(state_name.clone()),
            None,
            entered_at.to_rfc3339(),
            serde_json::to_value(event).unwrap_or(serde_json::Value::Null),
        ),
        WorkflowEvent::WorkflowHumanInputRequested {
            execution_id,
            state_name,
            requested_at,
            ..
        } => (
            execution_id.0,
            state_name.clone(),
            None,
            requested_at.to_rfc3339(),
            serde_json::to_value(event).unwrap_or(serde_json::Value::Null),
        ),
        WorkflowEvent::WorkflowStateExited {
            execution_id,
            state_name,
            exited_at,
            ..
        } => (
            execution_id.0,
            Some(state_name.clone()),
            None,
            exited_at.to_rfc3339(),
            serde_json::to_value(event).unwrap_or(serde_json::Value::Null),
        ),
        WorkflowEvent::WorkflowIterationStarted {
            execution_id,
            iteration_number,
            started_at,
        } => (
            execution_id.0,
            None,
            Some(*iteration_number),
            started_at.to_rfc3339(),
            serde_json::to_value(event).unwrap_or(serde_json::Value::Null),
        ),
        WorkflowEvent::WorkflowIterationCompleted {
            execution_id,
            iteration_number,
            completed_at,
            ..
        } => (
            execution_id.0,
            None,
            Some(*iteration_number),
            completed_at.to_rfc3339(),
            serde_json::to_value(event).unwrap_or(serde_json::Value::Null),
        ),
        WorkflowEvent::WorkflowIterationFailed {
            execution_id,
            iteration_number,
            failed_at,
            ..
        } => (
            execution_id.0,
            None,
            Some(*iteration_number),
            failed_at.to_rfc3339(),
            serde_json::to_value(event).unwrap_or(serde_json::Value::Null),
        ),
        WorkflowEvent::WorkflowExecutionCompleted {
            execution_id,
            completed_at,
            ..
        } => (
            execution_id.0,
            None,
            None,
            completed_at.to_rfc3339(),
            serde_json::to_value(event).unwrap_or(serde_json::Value::Null),
        ),
        WorkflowEvent::WorkflowExecutionFailed {
            execution_id,
            failed_at,
            ..
        } => (
            execution_id.0,
            None,
            None,
            failed_at.to_rfc3339(),
            serde_json::to_value(event).unwrap_or(serde_json::Value::Null),
        ),
        WorkflowEvent::WorkflowExecutionCancelled {
            execution_id,
            cancelled_at,
        } => (
            execution_id.0,
            None,
            None,
            cancelled_at.to_rfc3339(),
            serde_json::to_value(event).unwrap_or(serde_json::Value::Null),
        ),
        WorkflowEvent::SubworkflowTriggered {
            parent_execution_id,
            triggered_at,
            parent_state_name,
            ..
        } => (
            parent_execution_id.0,
            Some(parent_state_name.clone()),
            None,
            triggered_at.to_rfc3339(),
            serde_json::to_value(event).unwrap_or(serde_json::Value::Null),
        ),
        WorkflowEvent::SubworkflowCompleted {
            parent_execution_id,
            completed_at,
            ..
        } => (
            parent_execution_id.0,
            None,
            None,
            completed_at.to_rfc3339(),
            serde_json::to_value(event).unwrap_or(serde_json::Value::Null),
        ),
        WorkflowEvent::SubworkflowFailed {
            parent_execution_id,
            failed_at,
            ..
        } => (
            parent_execution_id.0,
            None,
            None,
            failed_at.to_rfc3339(),
            serde_json::to_value(event).unwrap_or(serde_json::Value::Null),
        ),
        WorkflowEvent::IntentExecutionPipelineStarted {
            pipeline_execution_id,
            started_at,
            ..
        } => (
            pipeline_execution_id.0,
            None,
            None,
            started_at.to_rfc3339(),
            serde_json::to_value(event).unwrap_or(serde_json::Value::Null),
        ),
        WorkflowEvent::IntentExecutionPipelineCompleted {
            pipeline_execution_id,
            completed_at,
            ..
        } => (
            pipeline_execution_id.0,
            None,
            None,
            completed_at.to_rfc3339(),
            serde_json::to_value(event).unwrap_or(serde_json::Value::Null),
        ),
        WorkflowEvent::IntentExecutionPipelineFailed {
            pipeline_execution_id,
            failed_at,
            ..
        } => (
            pipeline_execution_id.0,
            None,
            None,
            failed_at.to_rfc3339(),
            serde_json::to_value(event).unwrap_or(serde_json::Value::Null),
        ),
        WorkflowEvent::WorkflowRemoved { removed_at, .. } => (
            Uuid::nil(),
            None,
            None,
            removed_at.to_rfc3339(),
            serde_json::to_value(event).unwrap_or(serde_json::Value::Null),
        ),
    };

    WorkflowLogEventView {
        execution_id,
        workflow_id,
        workflow_name,
        event_type: workflow_event_type_name(event).to_string(),
        message: workflow_event_message(event),
        state_name,
        iteration_number,
        timestamp,
        details,
        temporal_workflow_id: temporal_linkage.map(|linkage| linkage.temporal_workflow_id.clone()),
        temporal_run_id: temporal_linkage.map(|linkage| linkage.temporal_run_id.clone()),
    }
}

pub(crate) fn workflow_log_event_from_payload(
    execution_id: ExecutionId,
    workflow_id: Uuid,
    workflow_name: Option<String>,
    payload: TemporalEventPayload,
    temporal_linkage: Option<&WorkflowExecutionTemporalLinkage>,
) -> WorkflowLogEventView {
    let event_type = payload.event_type.clone();
    let message = match event_type.as_str() {
        "WorkflowExecutionStarted" => "Workflow execution started".to_string(),
        "WorkflowStateEntered" => payload
            .state_name
            .as_ref()
            .map(|name| format!("Entered workflow state {name}"))
            .unwrap_or_else(|| "Entered workflow state".to_string()),
        "WorkflowStateExited" => payload
            .state_name
            .as_ref()
            .map(|name| format!("Exited workflow state {name}"))
            .unwrap_or_else(|| "Exited workflow state".to_string()),
        "WorkflowIterationStarted" => payload
            .iteration_number
            .map(|iteration| format!("Workflow iteration {iteration} started"))
            .unwrap_or_else(|| "Workflow iteration started".to_string()),
        "WorkflowIterationCompleted" => payload
            .iteration_number
            .map(|iteration| format!("Workflow iteration {iteration} completed"))
            .unwrap_or_else(|| "Workflow iteration completed".to_string()),
        "WorkflowIterationFailed" => match (payload.iteration_number, payload.error.as_deref()) {
            (Some(iteration), Some(error)) => {
                format!("Workflow iteration {iteration} failed: {error}")
            }
            (Some(iteration), None) => format!("Workflow iteration {iteration} failed"),
            _ => "Workflow iteration failed".to_string(),
        },
        "WorkflowExecutionCompleted" => "Workflow execution completed".to_string(),
        "WorkflowExecutionFailed" => payload
            .error
            .as_ref()
            .map(|error| format!("Workflow execution failed: {error}"))
            .unwrap_or_else(|| "Workflow execution failed".to_string()),
        "WorkflowExecutionCancelled" => "Workflow execution cancelled".to_string(),
        _ => event_type.clone(),
    };
    // An end at this place was not reported by the run (zaru ITEM-2062).
    let message =
        if payload.ends_run() && payload.temporal_sequence_number == ENDED_BY_ENGINE_SEQUENCE {
            format!(
                "{}. Recorded after the workflow engine was asked: the run did not report its end",
                message.trim_end_matches('.')
            )
        } else {
            message
        };
    let message = if payload.missing_events.is_empty() {
        message
    } else {
        let missing: Vec<String> = payload
            .missing_events
            .iter()
            .map(ToString::to_string)
            .collect();
        format!("{message}. Missing when it ended: {}", missing.join(", "))
    };

    WorkflowLogEventView {
        execution_id: execution_id.0,
        workflow_id: Some(workflow_id),
        workflow_name,
        event_type,
        message,
        state_name: payload.state_name.clone(),
        iteration_number: payload.iteration_number,
        timestamp: payload.timestamp.clone(),
        details: serde_json::to_value(&payload).unwrap_or(serde_json::Value::Null),
        temporal_workflow_id: temporal_linkage.map(|linkage| linkage.temporal_workflow_id.clone()),
        temporal_run_id: temporal_linkage.map(|linkage| linkage.temporal_run_id.clone()),
    }
}

/// The Temporal run a workflow execution is linked to, read on the daemon's
/// core pool (`None` on a node with no database).
pub(crate) async fn workflow_execution_temporal_linkage(
    pool: Option<&sqlx::PgPool>,
    execution_id: Uuid,
) -> anyhow::Result<Option<WorkflowExecutionTemporalLinkage>> {
    use anyhow::Context;
    let Some(pool) = pool else {
        return Ok(None);
    };

    let row = sqlx::query(
        r#"
        SELECT temporal_workflow_id, temporal_run_id
        FROM workflow_executions
        WHERE id = $1
        "#,
    )
    .bind(execution_id)
    .fetch_optional(pool)
    .await
    .context("Failed to query workflow execution linkage")?;

    Ok(row.map(|row| WorkflowExecutionTemporalLinkage {
        temporal_workflow_id: row.get("temporal_workflow_id"),
        temporal_run_id: row.get("temporal_run_id"),
    }))
}

/// The part of the daemon's state that the list of runs is read from.
#[derive(Clone)]
pub(crate) struct RunListState {
    workflow_execution_repo: Arc<dyn WorkflowExecutionRepository>,
    workflow_repo: Arc<dyn aegis_orchestrator_core::domain::repository::WorkflowRepository>,
    /// The most runs one page answers.
    max_list_limit: usize,
}

impl axum::extract::FromRef<Arc<AppState>> for RunListState {
    fn from_ref(state: &Arc<AppState>) -> Self {
        Self {
            workflow_execution_repo: state.workflow_execution_repo.clone(),
            workflow_repo: state.workflow_repo.clone(),
            max_list_limit: state
                .config
                .spec
                .max_execution_list_limit
                .unwrap_or(DEFAULT_MAX_EXECUTION_LIST_LIMIT),
        }
    }
}

/// GET /v1/workflows/executions - List workflow executions (paginated, newest first)
///
/// `limit` (20 when absent) is held to the node's `max_execution_list_limit`;
/// a page that others follow names the next one's offset in `x-next-offset`.
/// `active=true` lists the pending and the running ones alone.
pub(crate) async fn list_workflow_executions_handler(
    State(state): State<RunListState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("workflow:list")?;
    let identity_ref = identity.as_ref().map(|identity| &identity.0);
    let tenant_id = tenant_for_request(identity_ref, workspace.as_ref().map(|w| &w.0));
    let limit = params
        .get("limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(20)
        .min(state.max_list_limit);
    let offset = params
        .get("offset")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let workflow_id = params
        .get("workflow_id")
        .and_then(|value| Uuid::parse_str(value).ok())
        .map(aegis_orchestrator_core::domain::workflow::WorkflowId);

    // Operator cross-tenant aggregation (ADR-097): when no workflow_id
    // filter is supplied, return executions across every tenant — each
    // carries its own `tenant_id` in the projection.
    let every_tenant = is_operator(identity_ref) && workflow_id.is_none();
    let of = if params.get("active").is_some_and(|value| value == "true") {
        WorkflowRunsOf::Active {
            tenant: (!every_tenant).then(|| tenant_id.clone()),
            workflow: workflow_id,
        }
    } else if every_tenant {
        WorkflowRunsOf::EveryTenant
    } else if let Some(workflow_id) = workflow_id {
        WorkflowRunsOf::Workflow(tenant_id.clone(), workflow_id)
    } else {
        WorkflowRunsOf::Tenant(tenant_id.clone())
    };

    // One row more than the page says whether another page follows.
    match state
        .workflow_execution_repo
        .list_rows(&of, false, limit.saturating_add(1), offset)
        .await
    {
        Ok(rows) => {
            let page = ListPage::of(rows, limit, offset);
            let workflow_ids: Vec<_> = page
                .rows
                .iter()
                .map(|execution| execution.workflow_id)
                .collect();
            let workflow_name_map =
                workflow_name_map_for_ids(state.workflow_repo.clone(), &tenant_id, &workflow_ids)
                    .await;
            let list: Vec<serde_json::Value> = page
                .rows
                .iter()
                .map(|e| {
                    let workflow_name = workflow_name_map.get(&e.workflow_id.0);
                    run_row(e, workflow_name.map(String::as_str))
                })
                .collect();
            let headers = next_offset_header(page.next_offset);
            Ok((StatusCode::OK, headers, Json(list)).into_response())
        }
        Err(e) => Ok((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e.to_string()})),
        )
            .into_response()),
    }
}

/// A run as a row of `GET /v1/workflows/executions`. `origin` says where it
/// came from; nothing else of its input is answered.
fn run_row(execution: &WorkflowRunListRow, workflow_name: Option<&str>) -> serde_json::Value {
    serde_json::json!({
        "execution_id": execution.id.0,
        "workflow_id": execution.workflow_id.0,
        "workflow_name": workflow_name,
        "status": format!("{:?}", execution.status).to_lowercase(),
        "current_state": execution.current_state.as_str(),
        "running_states": execution.running_states.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
        "edge_id": execution.edge_id,
        "started_at": execution.started_at,
        "last_transition_at": execution.last_transition_at,
        "origin": execution.origin,
        "tenant_id": execution.tenant_id.as_str(),
    })
}

/// What a run waits for, as its status answers it.
#[async_trait::async_trait]
pub(crate) trait RunWaits: Send + Sync {
    /// The run's states that have no room on a server yet.
    async fn for_room(&self, tenant: &TenantId, run: Uuid) -> Vec<serde_json::Value>;
    /// Since when and for which runner the whole run waits.
    async fn for_runner(&self, tenant: &TenantId, run: Uuid) -> Option<serde_json::Value>;
}

#[async_trait::async_trait]
impl RunWaits
    for aegis_orchestrator_core::application::tool_invocation_service::ToolInvocationService
{
    async fn for_room(&self, tenant: &TenantId, run: Uuid) -> Vec<serde_json::Value> {
        self.waiting_for_room(tenant, run).await
    }

    async fn for_runner(&self, tenant: &TenantId, run: Uuid) -> Option<serde_json::Value> {
        self.waiting_for_runner(tenant, run).await
    }
}

/// The part of the daemon's state that a run and its logs are read from.
#[derive(Clone)]
pub(crate) struct RunReadsState {
    workflow_execution_repo: Arc<dyn WorkflowExecutionRepository>,
    workflow_repo: Arc<dyn aegis_orchestrator_core::domain::repository::WorkflowRepository>,
    db_pool: Option<sqlx::PgPool>,
    waits: Arc<dyn RunWaits>,
}

impl axum::extract::FromRef<Arc<AppState>> for RunReadsState {
    fn from_ref(state: &Arc<AppState>) -> Self {
        Self {
            workflow_execution_repo: state.workflow_execution_repo.clone(),
            workflow_repo: state.workflow_repo.clone(),
            db_pool: state.db_pool.clone(),
            waits: state.tool_invocation_service.clone(),
        }
    }
}

/// GET /v1/workflows/executions/:execution_id - Get execution details
pub(crate) async fn get_workflow_execution_handler(
    State(state): State<RunReadsState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(execution_id): Path<Uuid>,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("workflow:read")?;
    let tenant_id = tenant_for_request(
        identity.as_ref().map(|identity| &identity.0),
        workspace.as_ref().map(|w| &w.0),
    );
    let execution = match state
        .workflow_execution_repo
        .find_by_id_for_tenant(&tenant_id, ExecutionId(execution_id))
        .await
    {
        Ok(Some(execution)) => execution,
        Ok(None) => {
            return Ok((
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "workflow execution not found"})),
            )
                .into_response());
        }
        Err(e) => {
            return Ok((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": e.to_string()})),
            )
                .into_response());
        }
    };

    let workflow_name = state
        .workflow_repo
        .name_visible(&tenant_id, execution.workflow_id)
        .await
        .ok()
        .flatten();

    let temporal_linkage =
        match workflow_execution_temporal_linkage(state.db_pool.as_ref(), execution_id).await {
            Ok(linkage) => linkage,
            Err(error) => {
                tracing::warn!(
                    "Failed to load workflow execution linkage for {}: {}",
                    execution_id,
                    error
                );
                None
            }
        };

    let waiting_for_room = state.waits.for_room(&tenant_id, execution_id).await;
    let waiting_for_runner = state.waits.for_runner(&tenant_id, execution_id).await;

    Ok((
        StatusCode::OK,
        Json(run_for(
            &scope_guard,
            run_answer(
                &execution,
                workflow_name,
                temporal_linkage.as_ref(),
                waiting_for_room,
                waiting_for_runner,
            ),
        )),
    )
        .into_response())
}

/// What `GET /v1/workflows/executions/{id}` answers of a run.
/// `waiting_for_room` names its states that have no room on a server yet, as
/// `aegis.workflow.status` answers them. `waiting_for_runner` is null, or
/// since when and for which runner the whole run waits. `edge_id` is the edge
/// host it was placed on, null for a run on the hosted servers.
/// `hosted_instead` says since when and why a run that was for a runner is on
/// the hosted servers, and is null for any other.
fn run_answer(
    execution: &aegis_orchestrator_core::domain::workflow::WorkflowExecution,
    workflow_name: Option<String>,
    temporal_linkage: Option<&WorkflowExecutionTemporalLinkage>,
    waiting_for_room: Vec<serde_json::Value>,
    waiting_for_runner: Option<serde_json::Value>,
) -> serde_json::Value {
    serde_json::json!({
        "execution_id": execution.id.0,
        "workflow_id": execution.workflow_id.0,
        "workflow_name": workflow_name,
        "status": format!("{:?}", execution.status).to_lowercase(),
        "current_state": execution.current_state.as_str(),
        "running_states": execution.running_states.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
        "waiting_for_room": waiting_for_room,
        "waiting_for_runner": waiting_for_runner,
        "edge_id": execution.edge_id,
        "hosted_instead": aegis_orchestrator_core::application::edge::run_placement::hosted_instead(&execution.input),
        "started_at": execution.started_at,
        "last_transition_at": execution.last_transition_at,
        "blackboard": execution.blackboard.to_json(),
        "state_outputs": execution.state_outputs,
        "temporal_workflow_id": temporal_linkage.map(|linkage| &linkage.temporal_workflow_id),
        "temporal_run_id": temporal_linkage.map(|linkage| &linkage.temporal_run_id),
    })
}

/// The scope a caller of a run, its events or its steps needs for what the
/// steps put out.
const OUTPUT_SCOPE: &str = "workflow:logs";
/// The fields of a [`run_answer`] that hold what the run's steps put out.
const RUN_OUTPUT: [&str; 2] = ["blackboard", "state_outputs"];
/// The fields of a stored event that hold it. `error` is one of them: the
/// reason of a failed run quotes the end of what the failed step printed. So
/// are a gate's `prompt`, which is rendered against the blackboard, and its
/// `default_response`. So is `agent_id`: a run may fill in which agent it
/// asks, and the workflow names an agent where the event holds its id.
const EVENT_OUTPUT: [&str; 9] = [
    "output",
    "error",
    "stderr",
    "final_blackboard",
    "final_output",
    "code_diff",
    "prompt",
    "default_response",
    "agent_id",
];
/// The field that holds it in a run's steps: of the run, of each visit of a
/// step and of each of its tries.
const STEPS_OUTPUT: [&str; 1] = ["error"];
/// The fields of a stored event that hold a text of the workflow as the run
/// filled it in: output too, unless [`is_told`] says otherwise.
const EVENT_RENDERED: [(&str, Rendered); 3] = [
    ("name", Rendered::StepName),
    ("image", Rendered::StepImage),
    ("group", Rendered::Group),
];
/// The same of an event that names its state as `parent_state_name`.
const EVENT_RENDERED_BY_PARENT: [(&str, Rendered); 1] =
    [("child_workflow_id", Rendered::ChildWorkflow)];
/// The same of a try of a step.
const TRY_RENDERED: [(&str, Rendered); 2] =
    [("step", Rendered::StepName), ("image", Rendered::StepImage)];

/// Take `fields` out of the object `of`.
fn take_out(of: &mut serde_json::Value, fields: &[&str]) {
    if let Some(of) = of.as_object_mut() {
        for field in fields {
            of.remove(*field);
        }
    }
}

/// Take those of the `rendered` fields out of the object `of`, which is of
/// the state `state_name` of a run of `workflow`, that not every reader is
/// told, and add them to `fields`.
fn take_out_rendered(
    of: &mut serde_json::Value,
    rendered: &[(&'static str, Rendered)],
    workflow: Option<&aegis_orchestrator_core::domain::workflow::Workflow>,
    state_name: Option<&str>,
    fields: &mut Vec<&'static str>,
) {
    for (field, what) in rendered {
        let told = match of.get(*field) {
            None | Some(serde_json::Value::Null) => true,
            Some(value) => value
                .as_str()
                .is_some_and(|value| is_told(workflow, state_name, *what, value)),
        };
        if !told {
            take_out(of, &[*field]);
            if !fields.contains(field) {
                fields.push(*field);
            }
        }
    }
}

/// Take the group of the whole run out of `event`, of a run of `workflow` that
/// another run started, if not every reader is told it, and add its field to
/// `fields`.
fn take_out_childs_group(
    event: &mut serde_json::Value,
    workflow: Option<&aegis_orchestrator_core::domain::workflow::Workflow>,
    fields: &mut Vec<&'static str>,
) {
    let told = match event["group"].as_str() {
        None => true,
        Some(group) => childs_group_is_told(workflow, group),
    };
    if !told {
        take_out(event, &["group"]);
        if !fields.contains(&"group") {
            fields.push("group");
        }
    }
}

/// Take the names of the paths a repository's reset removed out of `event`, if
/// it is the row of one, and add their field to `fields`: a step may have made
/// and named them. The row keeps how many there were.
fn take_out_removed(event: &mut serde_json::Value, fields: &mut Vec<&'static str>) {
    let Some(row) = event.get_mut("RepositoryPrepared") else {
        return;
    };
    let names = row.get("removed").and_then(serde_json::Value::as_array);
    let count = names.map_or(0, Vec::len);
    if count == 0 {
        return;
    }
    if row.get("removed_count").is_none_or(|kept| kept.is_null()) {
        row["removed_count"] = serde_json::json!(count);
    }
    take_out(row, &["removed"]);
    if !fields.contains(&"removed") {
        fields.push("removed");
    }
}

/// Take the name of the step out of `event`, if it is the row of what a step
/// of a run of `workflow` used and not every reader is told the name, and add
/// its field to `fields`.
fn take_out_measured_step(
    event: &mut serde_json::Value,
    workflow: Option<&aegis_orchestrator_core::domain::workflow::Workflow>,
    fields: &mut Vec<&'static str>,
) {
    let Some(row) = event.get_mut("ContainerStepUsed") else {
        return;
    };
    // A row that names no state is read as one of a state nobody knows.
    let state = row["state_name"].as_str().unwrap_or_default().to_string();
    let rendered = [("step_name", Rendered::StepName)];
    take_out_rendered(row, &rendered, workflow, Some(state.as_str()), fields);
}

/// What an answer says of the `fields` it was given without.
fn left_out(fields: &[&str]) -> serde_json::Value {
    serde_json::json!({ "fields": fields, "needs": OUTPUT_SCOPE })
}

/// `answer`, of a run, as a caller with `scopes` reads it: without
/// [`OUTPUT_SCOPE`] its `fields`, which hold what the run's steps put out, are
/// left out, and `left_out` says so.
pub(crate) fn output_for(
    scopes: &ScopeGuard,
    mut answer: serde_json::Value,
    fields: &[&str],
) -> serde_json::Value {
    if scopes.require(OUTPUT_SCOPE).is_err() {
        take_out(&mut answer, fields);
        answer["left_out"] = left_out(fields);
    }
    answer
}

/// `answer`, a [`run_answer`], as a caller with `scopes` reads it
/// ([`output_for`]).
fn run_for(scopes: &ScopeGuard, answer: serde_json::Value) -> serde_json::Value {
    output_for(scopes, answer, &RUN_OUTPUT)
}

/// The members of the list `of` holds as `field`.
fn each<'a>(
    of: &'a mut serde_json::Value,
    field: &str,
) -> impl Iterator<Item = &'a mut serde_json::Value> {
    let list = of.get_mut(field).and_then(serde_json::Value::as_array_mut);
    list.into_iter().flatten()
}

/// `answer`, the steps of a run of `workflow`, as a caller with `scopes`
/// reads it: without [`OUTPUT_SCOPE`] the output is left out, and `left_out`
/// says so.
fn steps_for(
    scopes: &ScopeGuard,
    mut answer: serde_json::Value,
    workflow: Option<&aegis_orchestrator_core::domain::workflow::Workflow>,
) -> serde_json::Value {
    if scopes.require(OUTPUT_SCOPE).is_err() {
        let mut fields = STEPS_OUTPUT.to_vec();
        take_out(&mut answer, &STEPS_OUTPUT);
        for step in each(&mut answer, "steps") {
            let state = step["name"].as_str().unwrap_or_default().to_string();
            for visit in each(step, "visits") {
                take_out(visit, &STEPS_OUTPUT);
                for attempt in each(visit, "attempts") {
                    take_out(attempt, &STEPS_OUTPUT);
                    let state = Some(state.as_str());
                    take_out_rendered(attempt, &TRY_RENDERED, workflow, state, &mut fields);
                }
            }
        }
        answer["left_out"] = left_out(&fields);
    }
    answer
}

/// What was read of a run of the caller's tenant; a run or a log it cannot
/// see answers 404.
fn run_read(
    read: Result<
        Option<serde_json::Value>,
        aegis_orchestrator_core::domain::repository::RepositoryError,
    >,
) -> axum::response::Response {
    match read {
        Ok(Some(answer)) => Json(answer).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "workflow execution not found"})),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

/// State of the sub-router of a run's steps.
#[derive(Clone)]
pub(crate) struct RunStepsState {
    pub(crate) reader: Arc<aegis_orchestrator_core::application::run_steps::RunStepsReader>,
}

/// The two routes of a run's steps, merged into the daemon router by
/// `router::create_router` beneath the same authentication layers as every
/// other route.
pub(crate) fn run_steps_router(state: RunStepsState) -> axum::Router {
    use axum::routing::get;
    axum::Router::new()
        .route(
            "/v1/workflows/executions/{execution_id}/steps",
            get(get_run_steps_handler),
        )
        .route(
            "/v1/workflows/executions/{execution_id}/steps/logs/{log}",
            get(get_step_output_handler),
        )
        .with_state(state)
}

/// GET /v1/workflows/executions/:execution_id/steps - Every step of a run,
/// what it does and the log of each of its tries (zaru ITEM-2054)
async fn get_run_steps_handler(
    State(state): State<RunStepsState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(execution_id): Path<Uuid>,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("workflow:read")?;
    let tenant_id = tenant_for_request(
        identity.as_ref().map(|identity| &identity.0),
        workspace.as_ref().map(|w| &w.0),
    );
    let read = state
        .reader
        .steps_and_workflow(&tenant_id, ExecutionId(execution_id))
        .await;
    let answer =
        |(steps, workflow): (_, Option<_>)| steps_for(&scope_guard, steps, workflow.as_ref());
    Ok(run_read(read.map(|found| found.map(answer))))
}

/// GET /v1/workflows/executions/:execution_id/steps/logs/:log - What one try
/// of a step printed, from a position, also while it runs (zaru ITEM-2054)
async fn get_step_output_handler(
    State(state): State<RunStepsState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path((execution_id, log)): Path<(Uuid, Uuid)>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("workflow:logs")?;
    let tenant_id = tenant_for_request(
        identity.as_ref().map(|identity| &identity.0),
        workspace.as_ref().map(|w| &w.0),
    );
    let ask = aegis_orchestrator_core::application::run_steps::OutputAsk::of(|name| {
        params.get(name).and_then(|value| value.parse().ok())
    });
    Ok(run_read(
        state
            .reader
            .output(&tenant_id, ExecutionId(execution_id), log, &ask)
            .await,
    ))
}

/// The run's tenant may read its artifacts; any other request, and a run it
/// cannot see, answers 404 (AEGIS ADR-050, Update of 2026-12-21, E8 item 4).
async fn artifacts_of_visible_run(
    state: &AppState,
    tenant_id: &TenantId,
    execution_id: Uuid,
) -> Result<
    Arc<aegis_orchestrator_core::application::step_files::StepFilesUseCase>,
    Box<axum::response::Response>,
> {
    let Some(files) = state.step_files.clone() else {
        return Err(Box::new(
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"error": "this node keeps no run artifacts"})),
            )
                .into_response(),
        ));
    };
    match state
        .workflow_execution_repo
        .find_by_id_for_tenant(tenant_id, ExecutionId(execution_id))
        .await
    {
        Ok(Some(_)) => Ok(files),
        Ok(None) => Err(Box::new(
            (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "workflow execution not found"})),
            )
                .into_response(),
        )),
        Err(e) => Err(Box::new(
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": e.to_string()})),
            )
                .into_response(),
        )),
    }
}

/// GET /v1/workflows/executions/:execution_id/artifacts - a run's artifacts
/// (AEGIS ADR-050, Update of 2026-12-21, E8 item 4).
pub(crate) async fn list_run_artifacts_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(execution_id): Path<Uuid>,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("workflow:read")?;
    let tenant_id = tenant_for_request(
        identity.as_ref().map(|identity| &identity.0),
        workspace.as_ref().map(|w| &w.0),
    );
    let files = match artifacts_of_visible_run(&state, &tenant_id, execution_id).await {
        Ok(files) => files,
        Err(response) => return Ok(*response),
    };
    match files.list_artifacts(&tenant_id, execution_id).await {
        Ok(artifacts) => Ok((
            StatusCode::OK,
            Json(serde_json::json!({ "artifacts": artifacts })),
        )
            .into_response()),
        Err(e) => Ok((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e})),
        )
            .into_response()),
    }
}

/// GET /v1/workflows/executions/:execution_id/artifacts/:name - one artifact,
/// a tar of its paths (AEGIS ADR-050, Update of 2026-12-21, E8 item 4).
pub(crate) async fn download_run_artifact_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path((execution_id, name)): Path<(Uuid, String)>,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("workflow:read")?;
    let tenant_id = tenant_for_request(
        identity.as_ref().map(|identity| &identity.0),
        workspace.as_ref().map(|w| &w.0),
    );
    let files = match artifacts_of_visible_run(&state, &tenant_id, execution_id).await {
        Ok(files) => files,
        Err(response) => return Ok(*response),
    };
    let out = std::env::temp_dir().join(format!("aegis-artifact-{}.tar", Uuid::new_v4()));
    let found = files
        .download_artifact(&tenant_id, execution_id, &name, &out)
        .await;
    if !matches!(found, Ok(Some(_))) {
        let _ = tokio::fs::remove_file(&out).await;
    }
    match found {
        Ok(Some(_)) => {}
        Ok(None) => {
            return Ok((
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "artifact not found"})),
            )
                .into_response())
        }
        Err(e) => {
            return Ok((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": e})),
            )
                .into_response())
        }
    }
    // The temporary file is removed once it is open: the stream holds it.
    let opened = tokio::fs::File::open(&out).await;
    let _ = tokio::fs::remove_file(&out).await;
    let file = match opened {
        Ok(file) => file,
        Err(e) => {
            return Ok((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": e.to_string()})),
            )
                .into_response())
        }
    };
    let stream = futures::stream::try_unfold(file, |mut file| async move {
        use tokio::io::AsyncReadExt;
        let mut buffer = vec![0u8; 1 << 20];
        let read = file.read(&mut buffer).await?;
        if read == 0 {
            return Ok::<_, std::io::Error>(None);
        }
        buffer.truncate(read);
        Ok(Some((axum::body::Bytes::from(buffer), file)))
    });
    Ok((
        StatusCode::OK,
        [
            (
                axum::http::header::CONTENT_TYPE,
                "application/x-tar".to_string(),
            ),
            (
                axum::http::header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}.tar\""),
            ),
        ],
        axum::body::Body::from_stream(stream),
    )
        .into_response())
}

#[derive(serde::Deserialize)]
pub(crate) struct WorkflowSignalRequest {
    response: String,
    /// The person's feedback with the response, read by the workflow as
    /// `{{human.feedback}}`.
    #[serde(default)]
    feedback: Option<String>,
}

/// Who answers a gate through the signal route: a person's sub, or a
/// service account's client id; `None` when the request names nobody.
pub(crate) fn signal_answerer(identity: Option<&UserIdentity>) -> Option<String> {
    identity.map(|identity| match &identity.identity_kind {
        IdentityKind::ServiceAccount { client_id } => client_id.clone(),
        _ => identity.sub.clone(),
    })
}

/// Whether a gate's signal from `identity` reaches the run `started_by`
/// names: its starter, or an operator identity (security W93,
/// [`aegis_orchestrator_core::domain::gate_answer::may_answer_gate`]).
pub(crate) fn signal_reaches_run(
    started_by: Option<&str>,
    identity: Option<&UserIdentity>,
) -> bool {
    aegis_orchestrator_core::domain::gate_answer::may_answer_gate(
        started_by,
        identity,
        is_operator(identity),
    )
}

/// Whether `run`, of `tenant_id`, takes a gate's answer from `identity`: its
/// starter's or an operator's ([`signal_reaches_run`]) and, for a run a
/// workload started, one of the workspace's approvers'
/// ([`ToolApprovalService::answers_workload_gates`]).
pub(crate) async fn run_takes_answer(
    tenant_id: &TenantId,
    run: &aegis_orchestrator_core::domain::workflow::WorkflowExecution,
    identity: Option<&UserIdentity>,
    approvals: Option<&ToolApprovalService>,
) -> bool {
    if signal_reaches_run(run.initiating_user_sub.as_deref(), identity) {
        return true;
    }
    match (approvals, identity) {
        (Some(approvals), Some(caller)) if run.workload_initiator.is_some() => {
            approvals.answers_workload_gates(tenant_id, caller).await
        }
        _ => false,
    }
}

/// POST /v1/workflows/executions/:execution_id/signal
///
/// The Temporal signal names the caller as `answered_by` (see
/// [`signal_answerer`]), beside the response and feedback.
///
/// Within the caller's tenant, only the person who started the run or an
/// operator answers its gate and, for a run a workload started, the
/// workspace's approvers ([`run_takes_answer`]); anyone else, such as
/// another member of a team tenant calling the orchestrator directly, is
/// answered 404 as for a run they cannot see (security W93).
pub(crate) async fn signal_workflow_execution_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(execution_id): Path<String>,
    Json(request): Json<WorkflowSignalRequest>,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("workflow:signal")?;
    // Audit 002 §4.7: tenant-scoped ownership check before forwarding the
    // signal. Cross-tenant signal injection (any caller with workflow:signal
    // and a known execution UUID) was previously possible. Return 404 on
    // mismatch — never 403 — to avoid leaking the existence of another
    // tenant's execution.
    let tenant_id = tenant_for_request(
        identity.as_ref().map(|identity| &identity.0),
        workspace.as_ref().map(|w| &w.0),
    );
    let exec_uuid = match Uuid::parse_str(&execution_id) {
        Ok(uuid) => uuid,
        Err(_) => {
            return Ok((
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "workflow execution not found"})),
            )
                .into_response());
        }
    };
    let run = match state
        .workflow_execution_repo
        .find_by_id_for_tenant(&tenant_id, ExecutionId(exec_uuid))
        .await
    {
        Ok(run) => run,
        Err(error) => {
            return Ok((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": error.to_string()})),
            )
                .into_response());
        }
    };
    let approvals = state.tool_invocation_service.tool_approvals();
    let taken = match &run {
        Some(run) => {
            run_takes_answer(
                &tenant_id,
                run,
                identity.as_ref().map(|identity| &identity.0),
                approvals.as_deref(),
            )
            .await
        }
        None => false,
    };
    if !taken {
        return Ok((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "workflow execution not found"})),
        )
            .into_response());
    }
    let guard = state.temporal_client_container.read().await;
    let client = match guard.as_ref() {
        Some(c) => c.clone(),
        None => {
            return Ok((
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({
                    "error": "Temporal client not yet connected"
                })),
            )
                .into_response());
        }
    };
    drop(guard);

    let answered_by = signal_answerer(identity.as_ref().map(|identity| &identity.0));
    match client
        .send_human_signal(
            &execution_id,
            request.response,
            request.feedback.as_deref(),
            answered_by.as_deref(),
        )
        .await
    {
        Ok(()) => Ok((
            StatusCode::ACCEPTED,
            Json(serde_json::json!({
                "status": "signal_sent",
                "execution_id": execution_id
            })),
        )
            .into_response()),
        Err(e) => Ok((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response()),
    }
}

#[cfg(test)]
mod signal_request_tests {
    use super::{signal_answerer, WorkflowSignalRequest};
    use aegis_orchestrator_core::domain::iam::{IdentityKind, UserIdentity, ZaruTier};
    use aegis_orchestrator_core::domain::tenant::TenantId;

    fn identity(sub: &str, identity_kind: IdentityKind) -> UserIdentity {
        UserIdentity {
            sub: sub.to_string(),
            realm_slug: "zaru-consumer".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind,
        }
    }

    /// The route's Temporal signal names the person who answered by the sub
    /// of their token.
    #[test]
    fn the_signal_names_the_person_by_their_sub() {
        let person = identity(
            "person-sub",
            IdentityKind::ConsumerUser {
                zaru_tier: ZaruTier::Free,
                tenant_id: TenantId::for_consumer_user("person-sub").unwrap(),
            },
        );
        assert_eq!(
            signal_answerer(Some(&person)).as_deref(),
            Some("person-sub")
        );
    }

    /// A service account answers as its client id; a request with no
    /// identity names nobody.
    #[test]
    fn the_signal_names_a_service_account_by_its_client_id_and_nobody_otherwise() {
        let service_account = identity(
            "service-account-sub",
            IdentityKind::ServiceAccount {
                client_id: "the-client".to_string(),
            },
        );
        assert_eq!(
            signal_answerer(Some(&service_account)).as_deref(),
            Some("the-client")
        );
        assert_eq!(signal_answerer(None), None);
    }

    /// The person's feedback travels with the response, read by the workflow
    /// as `{{human.feedback}}`.
    #[test]
    fn a_signal_request_reads_the_persons_feedback() {
        let request: WorkflowSignalRequest = serde_json::from_value(
            serde_json::json!({"response": "no", "feedback": "their words"}),
        )
        .unwrap();
        assert_eq!(request.response, "no");
        assert_eq!(request.feedback.as_deref(), Some("their words"));
    }

    /// A request with no feedback is the response alone.
    #[test]
    fn a_signal_request_without_feedback_carries_none() {
        let request: WorkflowSignalRequest =
            serde_json::from_value(serde_json::json!({"response": "yes"})).unwrap();
        assert_eq!(request.response, "yes");
        assert_eq!(request.feedback, None);
    }

    /// A gate's signal reaches its run only from the person who started it
    /// or an operator (security W93): another member of the run's team
    /// tenant, a service account, a workload and a request naming nobody do
    /// not, and a run that records no starter is answered by an operator
    /// alone.
    #[test]
    fn only_the_runs_starter_or_an_operator_reaches_its_gate() {
        use super::signal_reaches_run;
        use aegis_orchestrator_core::domain::iam::AegisRole;

        let member = |sub: &str| {
            identity(
                sub,
                IdentityKind::ConsumerUser {
                    zaru_tier: ZaruTier::Pro,
                    tenant_id: TenantId::for_consumer_user(sub).unwrap(),
                },
            )
        };
        let starter = member("member-a-sub");
        let other_member = member("member-b-sub");
        let operator = identity(
            "operator-sub",
            IdentityKind::Operator {
                aegis_role: AegisRole::Operator,
            },
        );
        let service_account = identity(
            "member-a-sub",
            IdentityKind::ServiceAccount {
                client_id: "member-a-sub".to_string(),
            },
        );
        let workload = identity(
            "member-a-sub",
            IdentityKind::Workload {
                tenant_id: TenantId::for_consumer_user("member-a-sub").unwrap(),
                binding: uuid::Uuid::nil(),
                issuer: uuid::Uuid::nil(),
            },
        );
        let started_by = Some("member-a-sub");

        assert!(signal_reaches_run(started_by, Some(&starter)));
        assert!(!signal_reaches_run(started_by, Some(&other_member)));
        assert!(signal_reaches_run(started_by, Some(&operator)));
        assert!(!signal_reaches_run(started_by, Some(&service_account)));
        assert!(!signal_reaches_run(started_by, Some(&workload)));
        assert!(!signal_reaches_run(started_by, None));
        assert!(!signal_reaches_run(None, Some(&starter)));
        assert!(signal_reaches_run(None, Some(&operator)));
    }

    /// AEGIS DEC-73 c14 (CLAUSE-1075; aegis-architecture ITEM-260): an
    /// `aegis:readonly` operator's own session answers no gate over
    /// `POST /v1/workflows/executions/{id}/signal`, not even of a run it
    /// started; `aegis:admin` and `aegis:operator` still do.
    #[test]
    fn an_aegis_readonly_operator_signals_no_gate() {
        use super::signal_reaches_run;
        use aegis_orchestrator_core::domain::iam::AegisRole;

        let operator =
            |role: AegisRole| identity("operator-sub", IdentityKind::Operator { aegis_role: role });
        let readonly = operator(AegisRole::Readonly);
        assert!(!signal_reaches_run(Some("member-a-sub"), Some(&readonly)));
        assert!(!signal_reaches_run(None, Some(&readonly)));
        assert!(!signal_reaches_run(Some("operator-sub"), Some(&readonly)));
        for role in [AegisRole::Admin, AegisRole::Operator] {
            assert!(signal_reaches_run(
                Some("member-a-sub"),
                Some(&operator(role.clone()))
            ));
            assert!(signal_reaches_run(None, Some(&operator(role))));
        }
    }
}

/// One page of a workflow run's persisted events, in sequence order, with
/// the paging values that were applied.
#[derive(Debug)]
pub(crate) struct WorkflowLogPage {
    records: Vec<aegis_orchestrator_core::domain::workflow::WorkflowExecutionEventRecord>,
    total: usize,
    limit: usize,
    offset: usize,
    has_more: bool,
}

/// The page size of the logs route when the caller names none.
const WORKFLOW_LOG_DEFAULT_LIMIT: usize = 50;
/// The largest page the logs route answers.
/// One stored row of a workflow run, as its logs route answers it.
pub(crate) fn workflow_log_event_from_record(
    record: WorkflowExecutionEventRecord,
    execution_id: ExecutionId,
    workflow_id: WorkflowId,
    workflow_name: Option<String>,
    temporal_linkage: Option<&WorkflowExecutionTemporalLinkage>,
) -> WorkflowLogEventView {
    // AEGIS ADR-141's Update of 2026-10-15 (2): a run's repository row is
    // answered with the orchestrator's own line, its details the stored row.
    if let Some(row) = stored_repository_row(&record.payload, None) {
        return WorkflowLogEventView {
            execution_id: execution_id.0,
            workflow_id: Some(workflow_id.0),
            workflow_name,
            event_type: row.event_type,
            message: row.message,
            state_name: record.state_name,
            iteration_number: record.iteration_number,
            timestamp: row.timestamp.to_rfc3339(),
            details: record.payload,
            temporal_workflow_id: temporal_linkage
                .map(|linkage| linkage.temporal_workflow_id.clone()),
            temporal_run_id: temporal_linkage.map(|linkage| linkage.temporal_run_id.clone()),
        };
    }
    let payload = serde_json::from_value::<TemporalEventPayload>(record.payload).unwrap_or(
        TemporalEventPayload {
            event_type: record.event_type.clone(),
            execution_id: execution_id.to_string(),
            temporal_sequence_number: record.sequence,
            workflow_id: Some(workflow_id.to_string()),
            state_name: record.state_name.clone(),
            output: None,
            error: None,
            iteration_number: record.iteration_number,
            final_blackboard: None,
            artifacts: None,
            agent_id: None,
            code_diff: None,
            parent_execution_id: None,
            child_execution_id: None,
            child_workflow_id: None,
            mode: None,
            result_key: None,
            parent_state_name: None,
            timestamp: record.recorded_at.to_rfc3339(),
            ..Default::default()
        },
    );
    workflow_log_event_from_payload(
        execution_id,
        workflow_id.0,
        workflow_name,
        payload,
        temporal_linkage,
    )
}

const WORKFLOW_LOG_MAX_LIMIT: usize = 200;
/// The page size the run's events are counted by.
const WORKFLOW_LOG_COUNT_PAGE: usize = 500;

/// Read the page `query` names of a workflow run's events: `limit`
/// (default 50, at most 200) events from `offset` (default 0), in sequence
/// order, with the run's total and whether events follow the page.
pub(crate) async fn read_workflow_log_page(
    repo: &dyn WorkflowExecutionRepository,
    execution_id: ExecutionId,
    query: &WorkflowLogQuery,
) -> Result<WorkflowLogPage, aegis_orchestrator_core::domain::repository::RepositoryError> {
    let limit = query
        .limit
        .unwrap_or(WORKFLOW_LOG_DEFAULT_LIMIT)
        .min(WORKFLOW_LOG_MAX_LIMIT);
    let offset = query.offset.unwrap_or(0);
    let records = repo
        .find_events_by_execution(execution_id, limit, offset)
        .await?;
    // A page that holds events but is short of the limit ends the trail, so
    // the total is known from it; otherwise the trail is counted.
    let total = if !records.is_empty() && records.len() < limit {
        offset + records.len()
    } else {
        let mut counted = 0;
        loop {
            let read = repo
                .find_events_by_execution(execution_id, WORKFLOW_LOG_COUNT_PAGE, counted)
                .await?
                .len();
            counted += read;
            if read < WORKFLOW_LOG_COUNT_PAGE {
                break counted;
            }
        }
    };
    let has_more = offset.saturating_add(records.len()) < total;
    Ok(WorkflowLogPage {
        records,
        total,
        limit,
        offset,
        has_more,
    })
}

/// What `GET /v1/workflows/executions/{id}/logs` answers a caller with
/// `scopes` of one page of the events of `run`, a run of `workflow`, which each
/// event names as `workflow_name`. Without [`OUTPUT_SCOPE`] each event is
/// read without its output, so its message holds none either, and `left_out`
/// says so.
fn logs_answer(
    scopes: &ScopeGuard,
    run: &aegis_orchestrator_core::domain::workflow::WorkflowExecution,
    workflow: Option<&aegis_orchestrator_core::domain::workflow::Workflow>,
    workflow_name: Option<&str>,
    temporal_linkage: Option<&WorkflowExecutionTemporalLinkage>,
    page: WorkflowLogPage,
) -> serde_json::Value {
    let holds_output = scopes.require(OUTPUT_SCOPE).is_ok();
    let mut fields = EVENT_OUTPUT.to_vec();
    let events: Vec<WorkflowLogEventView> = page
        .records
        .into_iter()
        .map(|mut record| {
            if !holds_output {
                let event = &mut record.payload;
                take_out(event, &EVENT_OUTPUT);
                let state = event["state_name"].as_str().map(str::to_string);
                let state = state.as_deref();
                take_out_rendered(event, &EVENT_RENDERED, workflow, state, &mut fields);
                if run.parent_execution_id.is_some() && state.is_none() {
                    take_out_childs_group(event, workflow, &mut fields);
                }
                let parent = event["parent_state_name"].as_str().map(str::to_string);
                let parent = parent.as_deref();
                let rendered = &EVENT_RENDERED_BY_PARENT;
                take_out_rendered(event, rendered, workflow, parent, &mut fields);
                take_out_removed(event, &mut fields);
                take_out_measured_step(event, workflow, &mut fields);
            }
            let mut view = workflow_log_event_from_record(
                record,
                run.id,
                run.workflow_id,
                workflow_name.map(str::to_string),
                temporal_linkage,
            );
            if !holds_output {
                // A repository row holds its fields one level down, and is
                // read with its agent's id, so that is taken out after.
                let rows = view.details.as_object_mut().into_iter();
                for row in rows.flat_map(|details| details.values_mut()) {
                    take_out(row, &EVENT_OUTPUT);
                }
            }
            view
        })
        .collect();
    let mut answer = serde_json::json!({
        "execution_id": run.id.0,
        "count": events.len(),
        "events": events,
        "total": page.total,
        "limit": page.limit,
        "offset": page.offset,
        "has_more": page.has_more,
    });
    if !holds_output {
        answer["left_out"] = left_out(&fields);
    }
    answer
}

/// GET /v1/workflows/executions/:execution_id/logs - List workflow log events
pub(crate) async fn get_workflow_logs_handler(
    State(state): State<RunReadsState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(execution_id): Path<Uuid>,
    Query(params): Query<WorkflowLogQuery>,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("workflow:read")?;
    let tenant_id = tenant_for_request(
        identity.as_ref().map(|identity| &identity.0),
        workspace.as_ref().map(|w| &w.0),
    );
    let execution_id = ExecutionId(execution_id);
    let execution = match state
        .workflow_execution_repo
        .find_by_id_for_tenant(&tenant_id, execution_id)
        .await
    {
        Ok(Some(execution)) => execution,
        Ok(None) => {
            return Ok((
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "workflow execution not found"})),
            )
                .into_response());
        }
        Err(error) => {
            return Ok((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": error.to_string()})),
            )
                .into_response());
        }
    };

    let workflow = state
        .workflow_repo
        .find_by_id_visible(&tenant_id, execution.workflow_id)
        .await
        .ok()
        .flatten();
    let workflow_name = state
        .workflow_repo
        .name_visible(&tenant_id, execution.workflow_id)
        .await
        .ok()
        .flatten();
    let temporal_linkage =
        workflow_execution_temporal_linkage(state.db_pool.as_ref(), execution.id.0)
            .await
            .ok()
            .flatten();
    match read_workflow_log_page(
        state.workflow_execution_repo.as_ref(),
        execution.id,
        &params,
    )
    .await
    {
        Ok(page) => Ok((
            StatusCode::OK,
            Json(logs_answer(
                &scope_guard,
                &execution,
                workflow.as_ref(),
                workflow_name.as_deref(),
                temporal_linkage.as_ref(),
                page,
            )),
        )
            .into_response()),
        Err(error) => Ok((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": error.to_string()})),
        )
            .into_response()),
    }
}

#[cfg(test)]
mod workflow_log_page_tests {
    //! `GET /v1/workflows/executions/{id}/logs` pages a run's events by its
    //! `limit` and `offset`, in sequence order, and answers the values it
    //! applied with the run's total and whether more follow.

    use super::{read_workflow_log_page, workflow_log_event_from_record, WorkflowLogQuery};
    use aegis_orchestrator_core::domain::agent::AgentId;
    use aegis_orchestrator_core::domain::events::ExecutionEvent;
    use aegis_orchestrator_core::domain::execution::ExecutionId;
    use aegis_orchestrator_core::domain::git_repo::TreeReset;
    use aegis_orchestrator_core::domain::repository::{
        RepositoryError, WorkflowExecutionRepository,
    };
    use aegis_orchestrator_core::domain::tenant::TenantId;
    use aegis_orchestrator_core::domain::workflow::{
        WorkflowExecution, WorkflowExecutionEventRecord, WorkflowId,
    };

    /// A run's event trail of `events` events, sequences 1 to `events`; the
    /// repository pages it as the Postgres query does.
    struct Trail(Vec<WorkflowExecutionEventRecord>);

    impl Trail {
        fn of(events: i64) -> Self {
            Self(
                (1..=events)
                    .map(|sequence| WorkflowExecutionEventRecord {
                        sequence,
                        event_type: "WorkflowStateEntered".to_string(),
                        state_name: None,
                        iteration_number: None,
                        payload: serde_json::json!({}),
                        recorded_at: chrono::Utc::now(),
                    })
                    .collect(),
            )
        }
    }

    #[async_trait::async_trait]
    impl WorkflowExecutionRepository for Trail {
        async fn add_running_state(
            &self,
            _tenant_id: &aegis_orchestrator_core::domain::tenant::TenantId,
            _execution_id: aegis_orchestrator_core::domain::execution::ExecutionId,
            _state: &aegis_orchestrator_core::domain::workflow::StateName,
        ) -> Result<(), aegis_orchestrator_core::domain::repository::RepositoryError> {
            Ok(())
        }

        async fn remove_running_state(
            &self,
            _tenant_id: &aegis_orchestrator_core::domain::tenant::TenantId,
            _execution_id: aegis_orchestrator_core::domain::execution::ExecutionId,
            _state: &aegis_orchestrator_core::domain::workflow::StateName,
        ) -> Result<(), aegis_orchestrator_core::domain::repository::RepositoryError> {
            Ok(())
        }
        async fn save_for_tenant(
            &self,
            _: &TenantId,
            _: &WorkflowExecution,
        ) -> Result<(), RepositoryError> {
            unreachable!("not read by the logs page")
        }
        async fn find_by_id_for_tenant(
            &self,
            _: &TenantId,
            _: ExecutionId,
        ) -> Result<Option<WorkflowExecution>, RepositoryError> {
            unreachable!("not read by the logs page")
        }
        async fn find_active_for_tenant(
            &self,
            _: &TenantId,
        ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
            unreachable!("not read by the logs page")
        }
        async fn find_by_workflow_for_tenant(
            &self,
            _: &TenantId,
            _: WorkflowId,
            _: usize,
            _: usize,
        ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
            unreachable!("not read by the logs page")
        }
        async fn list_paginated_for_tenant(
            &self,
            _: &TenantId,
            _: usize,
            _: usize,
        ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
            unreachable!("not read by the logs page")
        }
        async fn list_paginated_all(
            &self,
            _: usize,
            _: usize,
        ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
            unreachable!("not read by the logs page")
        }
        async fn count_by_workflow_for_tenant(
            &self,
            _: &TenantId,
            _: WorkflowId,
        ) -> Result<i64, RepositoryError> {
            unreachable!("not read by the logs page")
        }
        async fn update_temporal_linkage_for_tenant(
            &self,
            _: &TenantId,
            _: ExecutionId,
            _: &str,
            _: &str,
        ) -> Result<(), RepositoryError> {
            unreachable!("not read by the logs page")
        }
        async fn append_event(
            &self,
            _: ExecutionId,
            _: i64,
            _: String,
            _: serde_json::Value,
            _: Option<u8>,
        ) -> Result<(), RepositoryError> {
            unreachable!("not read by the logs page")
        }
        async fn find_events_by_execution(
            &self,
            _: ExecutionId,
            limit: usize,
            offset: usize,
        ) -> Result<Vec<WorkflowExecutionEventRecord>, RepositoryError> {
            Ok(self.0.iter().skip(offset).take(limit).cloned().collect())
        }
        async fn find_tenant_id_by_execution(
            &self,
            _: ExecutionId,
        ) -> Result<Option<TenantId>, RepositoryError> {
            unreachable!("not read by the logs page")
        }
    }

    fn query(limit: Option<usize>, offset: Option<usize>) -> WorkflowLogQuery {
        WorkflowLogQuery { limit, offset }
    }

    fn sequences(page: &super::WorkflowLogPage) -> Vec<i64> {
        page.records.iter().map(|record| record.sequence).collect()
    }

    #[tokio::test]
    async fn limit_one_answers_one_event_and_says_more_follow() {
        let page = read_workflow_log_page(&Trail::of(7), ExecutionId::new(), &query(Some(1), None))
            .await
            .unwrap();
        println!("limit=1 over seven events answered {page:?}");
        assert_eq!(sequences(&page), vec![1], "one event, the first");
        assert_eq!(page.limit, 1, "the limit applied is echoed");
        assert_eq!(page.offset, 0);
        assert_eq!(page.total, 7, "the run's total, not the page's length");
        assert!(page.has_more, "six more events follow");
    }

    #[tokio::test]
    async fn offset_five_answers_the_events_from_sequence_six() {
        let page = read_workflow_log_page(&Trail::of(7), ExecutionId::new(), &query(None, Some(5)))
            .await
            .unwrap();
        println!("offset=5 over seven events answered {page:?}");
        assert_eq!(sequences(&page), vec![6, 7]);
        assert_eq!(page.offset, 5);
        assert_eq!(page.total, 7);
        assert!(!page.has_more, "the last event is in the page");
    }

    #[tokio::test]
    async fn no_limit_answers_fifty_and_a_larger_limit_is_bounded_at_two_hundred() {
        let trail = Trail::of(250);
        let page = read_workflow_log_page(&trail, ExecutionId::new(), &query(None, None))
            .await
            .unwrap();
        println!(
            "no limit over 250 events: limit {}, {} events, total {}, has_more {}",
            page.limit,
            page.records.len(),
            page.total,
            page.has_more
        );
        assert_eq!(page.limit, 50, "the default limit");
        assert_eq!(page.records.len(), 50);
        assert_eq!(page.total, 250);
        assert!(page.has_more);

        let page = read_workflow_log_page(&trail, ExecutionId::new(), &query(Some(500), None))
            .await
            .unwrap();
        assert_eq!(page.limit, 200, "the limit is bounded at 200");
        assert_eq!(page.records.len(), 200);
        assert!(page.has_more);
    }

    /// AEGIS ADR-141's Update of 2026-10-15 (2): the run `40e66741`'s
    /// repository line reached no surface. Its row, stored under the
    /// workflow execution as the persister writes it, is answered by the
    /// run's logs route as one `repository_prepared` event whose `message`
    /// is the orchestrator's line and whose `details` are the stored row.
    #[tokio::test]
    async fn the_workflow_logs_carry_the_runs_repository_row() {
        let run = ExecutionId::new();
        let sha = "2c665dff0123456789abcdef0123456789abcdef";
        let branch = format!("aegis/{}", &run.0.to_string()[..8]);
        let prepared = ExecutionEvent::RepositoryPrepared {
            execution_id: run,
            agent_id: AgentId::new(),
            label: "aegis-examples".to_string(),
            branch: branch.clone(),
            started_from: sha.to_string(),
            created: true,
            tree_reset: TreeReset::Hard,
            removed: vec!["test/".to_string()],
            removed_count: None,
            tests: Some(Vec::new()),
            remote_used: None,
            prepared_at: chrono::Utc::now(),
        };
        let mut trail = Trail::of(1);
        trail.0.push(WorkflowExecutionEventRecord {
            sequence: 1_000_000_000_000,
            event_type: "repository_prepared".to_string(),
            state_name: None,
            iteration_number: None,
            payload: serde_json::to_value(&prepared).unwrap(),
            recorded_at: chrono::Utc::now(),
        });
        let page = read_workflow_log_page(&trail, run, &query(None, None))
            .await
            .unwrap();
        let events: Vec<super::WorkflowLogEventView> = page
            .records
            .into_iter()
            .map(|record| {
                workflow_log_event_from_record(
                    record,
                    run,
                    WorkflowId::new(),
                    Some("the-forge".to_string()),
                    None,
                )
            })
            .collect();
        println!(
            "the run's logs answered {}",
            serde_json::to_string(&events).unwrap()
        );

        let repository: Vec<&super::WorkflowLogEventView> = events
            .iter()
            .filter(|event| event.event_type == "repository_prepared")
            .collect();
        let line = format!(
            "Prepared repository aegis-examples at /workspace/aegis-examples: branch {branch} created from {sha}; removed 1 paths (test/)"
        );
        assert_eq!(
            repository
                .iter()
                .map(|event| event.message.as_str())
                .collect::<Vec<_>>(),
            vec![line.as_str()],
            "the run's logs do not carry its repository row with the line"
        );
        assert_eq!(repository[0].execution_id, run.0);
        assert_eq!(
            repository[0].details["RepositoryPrepared"]["label"], "aegis-examples",
            "the event's details are not the stored row"
        );
        assert_eq!(events.len(), 2, "the run's own row is answered beside it");
    }

    #[tokio::test]
    async fn an_offset_past_the_end_answers_no_events_and_the_run_total() {
        let page = read_workflow_log_page(&Trail::of(7), ExecutionId::new(), &query(None, Some(9)))
            .await
            .unwrap();
        assert!(page.records.is_empty());
        assert_eq!(page.total, 7);
        assert!(!page.has_more);
    }
}

/// How long a run's live log hears nothing before the run's record is asked
/// whether the run has ended.
const LIVE_LOG_ASKS_RECORD_AFTER: Duration = Duration::from_secs(15);

/// One reader's live log of a workflow run.
pub(crate) struct LiveLog {
    repo: Arc<dyn WorkflowExecutionRepository>,
    tenant_id: TenantId,
    execution_id: ExecutionId,
    workflow_id: WorkflowId,
    workflow_name: Option<String>,
    temporal_linkage: Option<WorkflowExecutionTemporalLinkage>,
    asks_record_after: Duration,
}

impl LiveLog {
    /// The run's events as this node hears them, until the run has ended. An
    /// end it did not hear is told from what is stored.
    fn follow(self, event_bus: &EventBus) -> impl futures::Stream<Item = WorkflowLogEventView> {
        let mut receiver = event_bus.subscribe_workflow_execution(self.execution_id);
        let log = self;
        async_stream::stream! {
            loop {
                match tokio::time::timeout(log.asks_record_after, receiver.recv()).await {
                    Ok(Ok(event)) => {
                        let ended = matches!(
                            event,
                            WorkflowEvent::WorkflowExecutionCompleted { .. }
                                | WorkflowEvent::WorkflowExecutionFailed { .. }
                                | WorkflowEvent::WorkflowExecutionCancelled { .. }
                        );
                        yield workflow_event_view_from_domain(
                            &event,
                            log.workflow_name.clone(),
                            Some(log.workflow_id.0),
                            log.temporal_linkage.as_ref(),
                        );
                        if ended {
                            break;
                        }
                    }
                    Ok(Err(aegis_orchestrator_core::infrastructure::event_bus::EventBusError::Closed)) => break,
                    Ok(Err(_)) => continue,
                    Err(_) => match log.stored_end().await {
                        Ok(Some(end)) => {
                            yield end;
                            break;
                        }
                        Ok(None) => {}
                        Err(e) => {
                            tracing::warn!(execution_id = %log.execution_id, error = %e, "a followed run's record could not be read");
                        }
                    },
                }
            }
        }
    }

    /// The run's end as its trail holds it, or as its record does where the
    /// trail has no row for it. `None` while the run goes on.
    async fn stored_end(
        &self,
    ) -> Result<
        Option<WorkflowLogEventView>,
        aegis_orchestrator_core::domain::repository::RepositoryError,
    > {
        use aegis_orchestrator_core::domain::execution::ExecutionStatus;

        let Some(execution) = self
            .repo
            .find_by_id_for_tenant(&self.tenant_id, self.execution_id)
            .await?
        else {
            return Ok(None);
        };
        let event_type = match execution.status {
            ExecutionStatus::Pending | ExecutionStatus::Running => return Ok(None),
            ExecutionStatus::Completed => "WorkflowExecutionCompleted",
            ExecutionStatus::Failed => "WorkflowExecutionFailed",
            ExecutionStatus::Cancelled => "WorkflowExecutionCancelled",
        };
        let mut offset = 0;
        let mut end = None;
        loop {
            let page = self
                .repo
                .find_events_by_execution(self.execution_id, WORKFLOW_LOG_COUNT_PAGE, offset)
                .await?;
            let read = page.len();
            offset += read;
            if let Some(row) = page.into_iter().rfind(|row| row.event_type == event_type) {
                end = Some(row);
            }
            if read < WORKFLOW_LOG_COUNT_PAGE {
                break;
            }
        }
        Ok(Some(match end {
            Some(row) => workflow_log_event_from_record(
                row,
                self.execution_id,
                self.workflow_id,
                self.workflow_name.clone(),
                self.temporal_linkage.as_ref(),
            ),
            None => workflow_log_event_from_payload(
                self.execution_id,
                self.workflow_id.0,
                self.workflow_name.clone(),
                TemporalEventPayload {
                    event_type: event_type.to_string(),
                    execution_id: self.execution_id.to_string(),
                    workflow_id: Some(self.workflow_id.to_string()),
                    timestamp: execution.last_transition_at.to_rfc3339(),
                    ..Default::default()
                },
                self.temporal_linkage.as_ref(),
            ),
        }))
    }
}

/// GET /v1/workflows/executions/:execution_id/logs/stream - Stream workflow log events
pub(crate) async fn stream_workflow_logs_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(execution_id): Path<Uuid>,
) -> axum::response::Response {
    if let Err(e) = scope_guard.require("workflow:logs") {
        return e.into_response();
    }

    let mk_sse = |stream: std::pin::Pin<
        Box<
            dyn futures::Stream<
                    Item = std::result::Result<axum::response::sse::Event, anyhow::Error>,
                > + Send,
        >,
    >| {
        Sse::new(stream)
            .keep_alive(axum::response::sse::KeepAlive::default())
            .into_response()
    };

    let tenant_id = tenant_for_request(
        identity.as_ref().map(|identity| &identity.0),
        workspace.as_ref().map(|w| &w.0),
    );
    let execution_id = ExecutionId(execution_id);
    let execution = match state
        .workflow_execution_repo
        .find_by_id_for_tenant(&tenant_id, execution_id)
        .await
    {
        Ok(Some(execution)) => execution,
        _ => {
            let stream = async_stream::stream! {
                yield Ok::<_, anyhow::Error>(Event::default().data(
                    serde_json::json!({"error": "workflow execution not found"}).to_string()
                ));
            };
            return mk_sse(Box::pin(stream));
        }
    };

    let workflow_name = state
        .workflow_repo
        .name_visible(&tenant_id, execution.workflow_id)
        .await
        .ok()
        .flatten();
    let temporal_linkage =
        workflow_execution_temporal_linkage(state.db_pool.as_ref(), execution.id.0)
            .await
            .ok()
            .flatten();
    let events = LiveLog {
        repo: state.workflow_execution_repo.clone(),
        tenant_id,
        execution_id: execution.id,
        workflow_id: execution.workflow_id,
        workflow_name,
        temporal_linkage,
        asks_record_after: LIVE_LOG_ASKS_RECORD_AFTER,
    }
    .follow(&state.event_bus);

    mk_sse(Box::pin(futures::StreamExt::map(events, |event| {
        Ok::<_, anyhow::Error>(Event::default().data(serde_json::to_string(&event)?))
    })))
}

/// `POST /v1/workflows/executions/{id}/cancel`'s cancel (AEGIS ADR-131
/// U33a): the workflow execution is cancelled (or its cancel requested of
/// Temporal), and when it is bound to an open goal the goal is closed
/// `cancelled` before the route answers.
pub(crate) async fn cancel_workflow_ending_its_goal(
    run_control: &dyn TemporalRunControl,
    workflow_execution_repo: &Arc<dyn WorkflowExecutionRepository>,
    event_bus: &Arc<EventBus>,
    run_agents: &Arc<dyn RunAgentsCanceller>,
    goals: Option<&GoalService>,
    tenant_id: &TenantId,
    execution_id: ExecutionId,
) -> Result<CancelOutcome, CancelPathError<anyhow::Error>> {
    cancel_ending_its_goal(
        goals,
        tenant_id,
        execution_id,
        cancel_workflow_run(
            run_control,
            workflow_execution_repo,
            event_bus,
            run_agents,
            tenant_id,
            execution_id,
            "Cancelled by aegis workflow cancel",
        ),
    )
    .await
}

pub(crate) async fn cancel_workflow_execution_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(execution_id): Path<Uuid>,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("workflow:cancel")?;
    // Audit 002 §4.5: tenant-scoped ownership check before issuing the cancel.
    // Cross-tenant denial of service (any caller with workflow:cancel could
    // cancel any tenant's running workflow given the UUID) was previously
    // possible. Return 404 on mismatch — never 403.
    let tenant_id = tenant_for_request(
        identity.as_ref().map(|identity| &identity.0),
        workspace.as_ref().map(|w| &w.0),
    );
    match state
        .workflow_execution_repo
        .find_by_id_for_tenant(&tenant_id, ExecutionId(execution_id))
        .await
    {
        Ok(Some(_)) => {}
        Ok(None) => {
            return Ok((
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "workflow execution not found"})),
            )
                .into_response());
        }
        Err(error) => {
            return Ok((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": error.to_string()})),
            )
                .into_response());
        }
    }
    if let Err(error) = temporal_namespace(&state.config) {
        return Ok((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error": error.to_string()})),
        )
            .into_response());
    }

    match cancel_workflow_ending_its_goal(
        &TemporalGrpcRunControl {
            config: &state.config,
        },
        &state.workflow_execution_repo,
        &state.event_bus,
        &state.run_agents,
        state
            .tool_invocation_service
            .goal_service()
            .map(|goals| goals.as_ref()),
        &tenant_id,
        ExecutionId(execution_id),
    )
    .await
    {
        Ok(CancelOutcome::CancelRequested) => Ok((
            StatusCode::ACCEPTED,
            Json(serde_json::json!({
                "status": "cancel_requested",
                "execution_id": execution_id
            })),
        )
            .into_response()),
        Ok(CancelOutcome::Ended) => Ok((
            StatusCode::OK,
            Json(serde_json::json!({
                "status": "cancelled",
                "execution_id": execution_id
            })),
        )
            .into_response()),
        Err(error) => Ok((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": error.to_string()})),
        )
            .into_response()),
    }
}

/// A 500 of the removal route that says `error` and nothing of its cause,
/// which is in the log.
fn removal_failed(error: &'static str) -> axum::response::Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(serde_json::json!({ "error": error })),
    )
        .into_response()
}

/// The answer when the record of this run may not go: the tenant has no such
/// run, the caller may not remove it, which is answered alike, or the run has
/// not ended.
async fn removal_refusal(
    runs: &dyn WorkflowExecutionRepository,
    tenant_id: &TenantId,
    caller: Option<&UserIdentity>,
    execution_id: ExecutionId,
) -> Option<axum::response::Response> {
    let run = match runs.find_by_id_for_tenant(tenant_id, execution_id).await {
        Ok(run) => run,
        Err(error) => {
            tracing::error!(%error, execution = %execution_id, "a run to remove could not be read");
            return Some(removal_failed("The run could not be read."));
        }
    };
    let (status, error) = match run {
        Some(run)
            if may_remove_run(caller, false, tenant_id, run.initiating_user_sub.as_deref())
                .await =>
        {
            if run.status.has_ended() {
                return None;
            }
            (StatusCode::CONFLICT, ExecutionError::NotEnded.to_string())
        }
        _ => (
            StatusCode::NOT_FOUND,
            "workflow execution not found".to_string(),
        ),
    };
    Some((status, Json(serde_json::json!({ "error": error }))).into_response())
}

pub(crate) async fn remove_workflow_execution_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(execution_id): Path<Uuid>,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("workflow:cancel")?;
    // Audit 002 §4.6: tenant-scoped ownership check before issuing a
    // destructive DELETE. Previously the DELETE statement carried no tenant
    // predicate so any caller with workflow:cancel scope plus a UUID could
    // wipe another tenant's workflow execution row. Return 404 on mismatch.
    let identity = identity.as_ref().map(|identity| &identity.0);
    let tenant_id = tenant_for_request(identity, workspace.as_ref().map(|w| &w.0));
    if let Some(refusal) = removal_refusal(
        state.workflow_execution_repo.as_ref(),
        &tenant_id,
        identity,
        ExecutionId(execution_id),
    )
    .await
    {
        return Ok(refusal);
    }
    let namespace = match temporal_namespace(&state.config) {
        Ok(namespace) => namespace,
        Err(error) => {
            return Ok((
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"error": error.to_string()})),
            )
                .into_response());
        }
    };

    let temporal_result = match connect_temporal_workflow_client(&state.config).await {
        Ok(mut client) => {
            let request = DeleteWorkflowExecutionRequest {
                namespace,
                workflow_execution: Some(TemporalWorkflowExecution {
                    workflow_id: execution_id.to_string(),
                    run_id: String::new(),
                }),
            };
            client.delete_workflow_execution(request).await.map(|_| ())
        }
        Err(error) => Err(tonic::Status::unavailable(error.to_string())),
    };

    if let Err(error) = temporal_result {
        tracing::error!(%error, %execution_id, "Temporal did not delete a run");
        return Ok(removal_failed("The run could not be deleted."));
    }

    // On the daemon's core pool, never one opened for this request
    // (zaru ITEM-1461).
    let db_cleanup = if let Some(pool) = state.db_pool.as_ref() {
        PostgresWorkflowExecutionRepository::new(pool.clone())
            .delete_for_tenant(&tenant_id, ExecutionId(execution_id))
            .await
    } else {
        Ok(())
    };

    match db_cleanup {
        Ok(()) => Ok((
            StatusCode::OK,
            Json(serde_json::json!({
                "status": "removed",
                "execution_id": execution_id
            })),
        )
            .into_response()),
        Err(error) => {
            tracing::error!(%error, %execution_id, "a run deleted in Temporal kept its record");
            Ok(removal_failed(
                "The run was deleted in Temporal, but its record could not be deleted.",
            ))
        }
    }
}

#[cfg(test)]
mod cancel_ends_goal_tests {
    //! AEGIS ADR-131 U33a: `POST /v1/workflows/executions/{id}/cancel`
    //! cancels the workflow execution (here an open Temporal run, whose
    //! cancel is requested) and closes the open goal it is bound to
    //! `cancelled`, with the reason naming it, before it answers; a following
    //! starting call is refused `goal_not_open`.

    use super::cancel_workflow_ending_its_goal;
    use crate::daemon::ports::tests::AskedAgents;
    use crate::daemon::ports::{CancelOutcome, TemporalRun, TemporalRunControl};
    use aegis_orchestrator_core::application::goal_service::{GoalCaller, GoalService};
    use aegis_orchestrator_core::domain::execution::ExecutionId;
    use aegis_orchestrator_core::domain::goal::{
        BoundKind, GoalChannel, GoalRepository, GoalState,
    };
    use aegis_orchestrator_core::domain::node_config::GoalsConfig;
    use aegis_orchestrator_core::domain::repository::WorkflowExecutionRepository;
    use aegis_orchestrator_core::domain::tenant::TenantId;
    use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
    use aegis_orchestrator_core::infrastructure::repositories::postgres_goal::InMemoryGoalRepository;
    use aegis_orchestrator_core::infrastructure::repositories::InMemoryWorkflowExecutionRepository;
    use std::sync::{Arc, Mutex};

    /// An open Temporal run; each cancel request is recorded.
    #[derive(Default)]
    struct OpenRun(Mutex<Vec<ExecutionId>>);

    #[async_trait::async_trait]
    impl TemporalRunControl for OpenRun {
        async fn run(&self, _: ExecutionId) -> anyhow::Result<TemporalRun> {
            Ok(TemporalRun::Open)
        }
        async fn request_cancel(&self, execution_id: ExecutionId, _: &str) -> anyhow::Result<()> {
            self.0.lock().unwrap().push(execution_id);
            Ok(())
        }
    }

    #[tokio::test]
    async fn the_rest_cancel_of_a_bound_workflow_execution_closes_its_goal_before_it_answers() {
        let tenant = TenantId::for_consumer_user("owner-sub").unwrap();
        let caller = GoalCaller {
            tenant_id: tenant.clone(),
            user_sub: "owner-sub".to_string(),
        };
        let repo = Arc::new(InMemoryGoalRepository::new());
        let bus = Arc::new(EventBus::new(16));
        let goals = GoalService::new(repo.clone(), bus.clone(), GoalsConfig::default());
        let goal = goals
            .create(
                &caller,
                "Run the pipeline.",
                "conversation-1",
                GoalChannel::Web,
            )
            .await
            .unwrap();
        let id = ExecutionId::new();
        goals.bind(goal.id, id, BoundKind::Workflow).await.unwrap();
        let run = OpenRun::default();
        let workflows: Arc<dyn WorkflowExecutionRepository> =
            Arc::new(InMemoryWorkflowExecutionRepository::new());

        let outcome = cancel_workflow_ending_its_goal(
            &run,
            &workflows,
            &bus,
            &AskedAgents::port(),
            Some(&goals),
            &tenant,
            id,
        )
        .await
        .unwrap();

        assert_eq!(outcome, CancelOutcome::CancelRequested);
        assert_eq!(
            *run.0.lock().unwrap(),
            vec![id],
            "Temporal is asked to cancel"
        );
        let stored = repo.find_goal(goal.id).await.unwrap().unwrap();
        println!(
            "after POST /v1/workflows/executions/{id}/cancel: the goal is {} ({:?})",
            stored.state.as_str(),
            stored.closed_reason
        );
        assert_eq!(
            stored.state,
            GoalState::Cancelled,
            "the REST cancel ends the goal"
        );
        assert_eq!(
            stored.closed_reason,
            Some(format!("its execution {id} was cancelled"))
        );
        let refused = goals.open_goal_for(&caller, goal.id).await.unwrap_err();
        assert_eq!(
            refused.code(),
            "goal_not_open",
            "a following starting call is refused"
        );
    }
}

#[cfg(test)]
mod run_answer_tests {
    use super::*;
    use aegis_orchestrator_core::domain::workflow::WorkflowExecution;
    use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;

    /// zaru ITEM-1939: Zaru Web's run page reads this route, so the steps
    /// that wait for room on a server are in its answer.
    /// The run's edge host is in it too, and null for a hosted run.
    #[test]
    fn a_runs_answer_says_which_steps_wait_for_room_and_where_it_runs() {
        let workflow = WorkflowParser::parse_yaml(
            r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: ci
  version: "1.0.0"
spec:
  initial_state: CHECK
  states:
    CHECK:
      kind: Agent
      agent: coder-v1
      input: "check"
      transitions: []
"#,
        )
        .expect("the fixture workflow parses");
        let mut run = WorkflowExecution::new(
            &workflow,
            ExecutionId::new(),
            serde_json::json!({}),
            "aegis-system-operator".to_string(),
        );
        let waiting = vec![serde_json::json!({
            "state": "CHECK",
            "sentence": "Step CHECK waits for a server with 8 GiB and 4 CPUs free.",
        })];

        let answer = run_answer(&run, Some("ci".to_string()), None, waiting.clone(), None);
        println!("GET /v1/workflows/executions/{{id}}: {answer}");
        assert_eq!(answer["waiting_for_room"], serde_json::json!(waiting));
        assert_eq!(answer["workflow_name"], "ci");
        assert_eq!(answer["current_state"], "CHECK");
        let runner = answer.get("waiting_for_runner");
        assert_eq!(runner, Some(&serde_json::Value::Null));

        let off = serde_json::json!({ "since": "2026-12-29T00:00:00Z", "sentence": "off" });
        let answer = run_answer(&run, None, None, Vec::new(), Some(off.clone()));
        assert_eq!(answer["waiting_for_runner"], off);
        assert_eq!(answer["waiting_for_room"], serde_json::json!([]));
        assert_eq!(answer.get("edge_id"), Some(&serde_json::Value::Null));

        let edge = Uuid::new_v4();
        run.edge_id = Some(edge);
        let answer = run_answer(&run, None, None, Vec::new(), None);
        assert_eq!(answer["edge_id"], edge.to_string());
        let instead = answer.get("hosted_instead");
        assert_eq!(instead, Some(&serde_json::Value::Null));

        let why = serde_json::json!({ "since": "2026-12-30T00:00:00Z", "sentence": "off" });
        run.input = serde_json::json!({ "edge_run_hosted_instead": why });
        let answer = run_answer(&run, None, None, Vec::new(), None);
        assert_eq!(answer["hosted_instead"], why);
    }

    fn a_run() -> WorkflowExecution {
        let workflow = WorkflowParser::parse_yaml(
            r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: ci
  version: "1.0.0"
spec:
  initial_state: CHECK
  states:
    CHECK:
      kind: Agent
      agent: coder-v1
      input: "check"
      transitions: []
"#,
        )
        .expect("the fixture workflow parses");
        WorkflowExecution::new(
            &workflow,
            ExecutionId::new(),
            serde_json::json!({}),
            "aegis-system-operator".to_string(),
        )
    }

    /// The record of a run goes only after the run has ended.
    #[tokio::test]
    async fn only_a_run_that_has_ended_may_be_removed() {
        use crate::daemon::handlers::test_support::service_account;
        use aegis_orchestrator_core::domain::execution::ExecutionStatus;
        use aegis_orchestrator_core::infrastructure::repositories::InMemoryWorkflowExecutionRepository;

        let caller = service_account();
        let tenant = TenantId::consumer();
        let repo = InMemoryWorkflowExecutionRepository::new();
        let mut run = a_run();
        for (status, answer) in [
            (ExecutionStatus::Pending, Some(StatusCode::CONFLICT)),
            (ExecutionStatus::Running, Some(StatusCode::CONFLICT)),
            (ExecutionStatus::Completed, None),
            (ExecutionStatus::Failed, None),
            (ExecutionStatus::Cancelled, None),
        ] {
            run.status = status.clone();
            repo.save_for_tenant(&tenant, &run).await.unwrap();
            let refusal = removal_refusal(&repo, &tenant, Some(&caller), run.id).await;
            assert_eq!(refusal.map(|r| r.status()), answer, "{status:?}");
        }
        let unknown = removal_refusal(&repo, &tenant, Some(&caller), ExecutionId::new()).await;
        assert_eq!(unknown.map(|r| r.status()), Some(StatusCode::NOT_FOUND));
    }

    /// The right to the run is asked first and whether it has ended second:
    /// to a caller who may not remove it, a run, going or ended, is one that
    /// does not exist.
    #[tokio::test]
    async fn a_running_run_is_told_only_to_those_who_may_remove_it() {
        use crate::daemon::handlers::test_support::{
            consumer, operator, service_account, tenant_user,
        };
        use aegis_orchestrator_core::domain::execution::ExecutionStatus;
        use aegis_orchestrator_core::domain::iam::AegisRole;
        use aegis_orchestrator_core::infrastructure::repositories::InMemoryWorkflowExecutionRepository;

        async fn read(refusal: Option<axum::response::Response>) -> Option<(StatusCode, String)> {
            let refusal = refusal?;
            let status = refusal.status();
            let body = axum::body::to_bytes(refusal.into_body(), usize::MAX)
                .await
                .expect("a body");
            Some((status, String::from_utf8_lossy(&body).into_owned()))
        }

        let team = TenantId::new("t-465fa94f-36a6-464b-b82d-88f2bc07b03e").unwrap();
        let company = TenantId::from_realm_slug("acme").unwrap();
        for (tenant, caller, may) in [
            (&team, Some(consumer("starter")), true),
            (&team, Some(consumer("colleague")), false),
            (&team, Some(operator(AegisRole::Operator)), true),
            (&team, Some(operator(AegisRole::Readonly)), false),
            (&team, Some(service_account()), true),
            (&team, None, false),
            (&company, Some(tenant_user("starter", "acme")), true),
            (&company, Some(tenant_user("colleague", "acme")), false),
        ] {
            let repo = InMemoryWorkflowExecutionRepository::new();
            let mut run = a_run();
            run.initiating_user_sub = Some("starter".to_string());
            let caller = caller.as_ref();
            let unknown = removal_refusal(&repo, tenant, caller, ExecutionId::new()).await;
            let unknown = read(unknown).await;
            for status in [ExecutionStatus::Running, ExecutionStatus::Completed] {
                run.status = status.clone();
                repo.save_for_tenant(tenant, &run).await.unwrap();
                let refusal = read(removal_refusal(&repo, tenant, caller, run.id).await).await;
                if !may {
                    assert_eq!(refusal, unknown, "{status:?} {caller:?}");
                } else if status == ExecutionStatus::Running {
                    let (status, body) = refusal.expect("a run that goes on keeps its record");
                    assert_eq!(status, StatusCode::CONFLICT, "{caller:?}");
                    assert!(body.contains("Cancel it first"), "{caller:?}: {body}");
                } else {
                    assert_eq!(refusal, None, "{caller:?}");
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "run_steps_routes_tests.rs"]
mod run_steps_routes_tests;

#[cfg(test)]
#[path = "run_list_route_tests.rs"]
mod run_list_route_tests;

#[cfg(test)]
#[path = "run_output_scope_tests.rs"]
mod run_output_scope_tests;

#[cfg(test)]
#[path = "run_reads_routes_tests.rs"]
mod run_reads_routes_tests;

#[cfg(test)]
mod live_log_tests {
    //! A run's live log ends when the run has ended, also when its end was
    //! not among the events this node heard.

    use super::{LiveLog, TemporalEventPayload, ENDED_BY_ENGINE_SEQUENCE};
    use aegis_orchestrator_core::domain::execution::{ExecutionId, ExecutionStatus};
    use aegis_orchestrator_core::domain::repository::WorkflowExecutionRepository;
    use aegis_orchestrator_core::domain::tenant::TenantId;
    use aegis_orchestrator_core::domain::workflow::WorkflowExecution;
    use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
    use aegis_orchestrator_core::infrastructure::repositories::InMemoryWorkflowExecutionRepository;
    use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;
    use futures::StreamExt;
    use std::sync::Arc;
    use std::time::Duration;

    const WORKFLOW: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: followed
  version: "1.0.0"
spec:
  initial_state: CHECK
  states:
    CHECK:
      kind: ContainerRun
      name: check
      image: "docker.io/library/busybox:1"
      command: ["true"]
      transitions: []
"#;

    async fn log_of(
        status: ExecutionStatus,
    ) -> (Arc<InMemoryWorkflowExecutionRepository>, LiveLog) {
        let tenant_id = TenantId::for_consumer_user("owner-sub").unwrap();
        let workflow = WorkflowParser::parse_yaml(WORKFLOW).expect("the workflow parses");
        let mut execution = WorkflowExecution::new(
            &workflow,
            ExecutionId::new(),
            serde_json::json!({}),
            "zaru-free".to_string(),
        );
        execution.status = status;
        let repo = Arc::new(InMemoryWorkflowExecutionRepository::new());
        repo.save_for_tenant(&tenant_id, &execution).await.unwrap();
        let log = LiveLog {
            repo: repo.clone(),
            tenant_id,
            execution_id: execution.id,
            workflow_id: execution.workflow_id,
            workflow_name: Some("followed".to_string()),
            temporal_linkage: None,
            asks_record_after: Duration::from_millis(10),
        };
        (repo, log)
    }

    #[tokio::test]
    async fn the_log_of_a_run_that_goes_on_stays_open() {
        let (_repo, log) = log_of(ExecutionStatus::Running).await;
        let bus = EventBus::new(16);
        let mut events = Box::pin(log.follow(&bus));
        let next = tokio::time::timeout(Duration::from_millis(200), events.next()).await;
        assert!(next.is_err(), "a run that goes on was told {next:?}");
    }

    #[tokio::test]
    async fn an_end_the_log_did_not_hear_is_told_from_the_runs_trail() {
        let (repo, log) = log_of(ExecutionStatus::Failed).await;
        let run = log.execution_id;
        let failed = TemporalEventPayload {
            event_type: "WorkflowExecutionFailed".to_string(),
            execution_id: run.to_string(),
            temporal_sequence_number: 3,
            error: Some("the check did not pass".to_string()),
            timestamp: chrono::Utc::now().to_rfc3339(),
            ..Default::default()
        };
        repo.append_event(
            run,
            3,
            failed.event_type.clone(),
            serde_json::to_value(&failed).unwrap(),
            None,
        )
        .await
        .unwrap();
        let bus = EventBus::new(16);
        let told: Vec<_> = tokio::time::timeout(Duration::from_secs(5), log.follow(&bus).collect())
            .await
            .expect("the log of an ended run stays open");
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(
            told[0].message,
            "Workflow execution failed: the check did not pass"
        );
    }

    /// zaru ITEM-2062: a run's end that was taken past missing events.
    #[tokio::test]
    async fn the_log_names_the_events_that_were_missing_when_a_run_ended() {
        let (repo, log) = log_of(ExecutionStatus::Failed).await;
        let run = log.execution_id;
        let end = serde_json::json!({
            "event_type": "WorkflowExecutionFailed",
            "execution_id": run.to_string(),
            "temporal_sequence_number": 9,
            "error": "the check did not pass",
            "timestamp": chrono::Utc::now().to_rfc3339(),
            "missing_events": [{"first": 3, "last": 3}, {"first": 5, "last": 7}],
        });
        repo.append_event(run, 9, "WorkflowExecutionFailed".to_string(), end, None)
            .await
            .unwrap();
        let bus = EventBus::new(16);
        let told: Vec<_> = tokio::time::timeout(Duration::from_secs(5), log.follow(&bus).collect())
            .await
            .expect("the log of an ended run stays open");
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(
            told[0].message,
            "Workflow execution failed: the check did not pass. Missing when it ended: event 3, \
             events 5 to 7"
        );
    }

    /// zaru ITEM-2062: an end the run did not report, recorded after the
    /// workflow engine was asked, says so in the run's log.
    #[tokio::test]
    async fn the_log_says_when_an_end_was_recorded_after_asking_the_engine() {
        for (event_type, status, error, said) in [
            (
                "WorkflowExecutionCompleted",
                ExecutionStatus::Completed,
                None,
                "Workflow execution completed. Recorded after the workflow engine was asked: \
                 the run did not report its end",
            ),
            (
                "WorkflowExecutionFailed",
                ExecutionStatus::Failed,
                Some("The check did not pass."),
                "Workflow execution failed: The check did not pass. Recorded after the \
                 workflow engine was asked: the run did not report its end",
            ),
        ] {
            let (repo, log) = log_of(status).await;
            let run = log.execution_id;
            let end = TemporalEventPayload {
                event_type: event_type.to_string(),
                execution_id: run.to_string(),
                temporal_sequence_number: ENDED_BY_ENGINE_SEQUENCE,
                error: error.map(str::to_string),
                timestamp: chrono::Utc::now().to_rfc3339(),
                ..Default::default()
            };
            repo.append_event(
                run,
                ENDED_BY_ENGINE_SEQUENCE,
                end.event_type.clone(),
                serde_json::to_value(&end).unwrap(),
                None,
            )
            .await
            .unwrap();
            let bus = EventBus::new(16);
            let told: Vec<_> =
                tokio::time::timeout(Duration::from_secs(5), log.follow(&bus).collect())
                    .await
                    .expect("the log of an ended run stays open");
            assert_eq!(told.len(), 1, "{told:?}");
            assert_eq!(told[0].message, said);
        }
    }

    #[tokio::test]
    async fn an_end_with_no_row_in_the_trail_is_told_from_the_runs_record() {
        let (_repo, log) = log_of(ExecutionStatus::Cancelled).await;
        let bus = EventBus::new(16);
        let told: Vec<_> = tokio::time::timeout(Duration::from_secs(5), log.follow(&bus).collect())
            .await
            .expect("the log of an ended run stays open");
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(told[0].event_type, "WorkflowExecutionCancelled");
    }
}

/// zaru ITEM-1461 follow-up: the workflow execution handlers query on the
/// daemon's core pool (`AppState::db_pool`) and never open a pool of their
/// own per request.
#[cfg(test)]
mod core_pool_tests {
    #[test]
    fn the_workflow_execution_handlers_open_no_pool_of_their_own() {
        let source = include_str!("workflow_executions.rs");
        for needle in [
            concat!("PgPool", "Options"),
            concat!(".connect(&database", "_url)"),
        ] {
            assert!(
                !source.contains(needle),
                "workflow_executions.rs still opens its own pool: {needle}"
            );
        }
    }
}

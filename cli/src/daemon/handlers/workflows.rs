// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Workflow CRUD handlers: register, execute, list, get, delete, scope, run (legacy).

use std::sync::Arc;

use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use tracing::warn;
use uuid::Uuid;

use aegis_orchestrator_core::application::register_workflow::RegisterWorkflowUseCase;
use aegis_orchestrator_core::application::start_workflow_execution::{
    StartWorkflowExecutionRequest, StartWorkflowExecutionUseCase,
};
use aegis_orchestrator_core::application::workflow_scope::ScopeChangeError;
use aegis_orchestrator_core::domain::global_scope::{
    append_after_write, GlobalScopeAction, GlobalScopeAuditRow,
};
use aegis_orchestrator_core::domain::iam::UserIdentity;
use aegis_orchestrator_core::domain::repository::{RepositoryError, WorkflowRepository};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::{Workflow, WorkflowScope};
use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;
use aegis_orchestrator_core::presentation::keycloak_auth::ScopeGuard;

use crate::daemon::handlers::{is_operator, tenant_for_request};
use crate::daemon::state::AppState;

#[derive(serde::Deserialize, Default)]
pub(crate) struct RegisterWorkflowQuery {
    #[serde(default)]
    force: bool,
    /// Optional workflow scope override (user, tenant, global). Default: tenant.
    scope: Option<String>,
    /// The warned tools whose warning the registering person was shown and
    /// acknowledged, comma-separated, for a version that runs them
    /// `unattended` (AEGIS ADR-164, Update of 2026-12-16, item 3).
    #[serde(default)]
    acknowledged_warnings: Option<String>,
}

/// Whether the registering person holds the authority of `tenant` to
/// consent to its runs' unattended calls: the person of their own personal
/// tenant, an owner or admin of a team's, an operator. Anyone else, and any
/// caller this cannot tell, does not.
async fn registration_authority(
    state: &AppState,
    identity: Option<&UserIdentity>,
    tenant: &TenantId,
) -> bool {
    let Some(identity) = identity else {
        return false;
    };
    if is_operator(Some(identity)) {
        return true;
    }
    aegis_orchestrator_core::application::registration_authority::holds_registration_authority(
        state.team_repo.as_deref(),
        state.membership_repo.as_deref(),
        &identity.sub,
        tenant,
    )
    .await
}

/// POST /v1/workflows/temporal/register - Register a workflow with Temporal
/// The tenant and scope a registration writes: `scope=global` writes the
/// platform-wide row, an operator's alone (AEGIS security-audits/020);
/// anything else writes the caller's tenant.
fn register_target(
    scope: Option<&str>,
    identity: Option<&UserIdentity>,
    workspace: Option<&TenantId>,
) -> Result<
    (
        TenantId,
        aegis_orchestrator_core::domain::workflow::WorkflowScope,
    ),
    (StatusCode, Json<serde_json::Value>),
> {
    use aegis_orchestrator_core::domain::workflow::WorkflowScope;
    if scope == Some("global") {
        super::refuse_global_write(true, identity)?;
        return Ok((TenantId::system(), WorkflowScope::Global));
    }
    Ok((
        tenant_for_request(identity, workspace),
        WorkflowScope::Tenant,
    ))
}

/// The audit row of a registration that wrote a global workflow, a new row
/// or an overwrite (AEGIS security-audits/020); `None` for a tenant's own.
fn global_register_audit_row(
    identity: Option<&UserIdentity>,
    scope: &aegis_orchestrator_core::domain::workflow::WorkflowScope,
    name: &str,
    version: &str,
    force: bool,
) -> Option<GlobalScopeAuditRow> {
    if *scope != aegis_orchestrator_core::domain::workflow::WorkflowScope::Global {
        return None;
    }
    Some(GlobalScopeAuditRow::workflow(
        identity.map(|i| i.sub.clone()).unwrap_or_default(),
        GlobalScopeAction::WorkflowRegister,
        name,
        version,
        force,
        None,
    ))
}

pub(crate) async fn register_temporal_workflow_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    axum::extract::Query(query): axum::extract::Query<RegisterWorkflowQuery>,
    body: String,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("workflow:deploy")?;
    use aegis_orchestrator_core::domain::workflow::WorkflowScope;

    // Resolve scope and tenant_id together before registration so the correct
    // values are baked into domain_json at INSERT time. The post-hoc update_scope
    // pattern is removed because it left domain_json with the wrong scope.
    let (tenant_id, scope) = register_target(
        query.scope.as_deref(),
        identity.as_ref().map(|identity| &identity.0),
        workspace.as_ref().map(|w| &w.0),
    )?;

    // The manifest's `spec.profile`, when it parses; one that does not is
    // refused by the registration with its own sentence.
    let profile = serde_yaml::from_str::<serde_json::Value>(&body)
        .ok()
        .and_then(|manifest| {
            manifest
                .get("spec")?
                .get("profile")?
                .as_str()
                .and_then(|profile| uuid::Uuid::parse_str(profile).ok())
        });
    super::refuse_definition_profile(
        &state,
        &tenant_id,
        identity.as_ref().map(|identity| &identity.0),
        profile,
        matches!(scope, WorkflowScope::Global),
    )
    .await?;

    let consent = aegis_orchestrator_core::domain::workflow::RegistrationConsent {
        authority: registration_authority(
            &state,
            identity.as_ref().map(|identity| &identity.0),
            &tenant_id,
        )
        .await,
        acknowledged_warnings: query
            .acknowledged_warnings
            .as_deref()
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|tool| !tool.is_empty())
            .map(str::to_string)
            .collect(),
    };
    match state
        .register_workflow_use_case
        .register_workflow_for_tenant(&tenant_id, &body, query.force, scope.clone(), &consent)
        .await
    {
        Ok(res) => {
            if let Some(row) = global_register_audit_row(
                identity.as_ref().map(|identity| &identity.0),
                &scope,
                &res.name,
                &res.version,
                query.force,
            ) {
                append_after_write(state.global_scope_audit.as_ref(), row).await;
            }
            Ok((StatusCode::OK, Json(res)).into_response())
        }
        Err(e) => {
            use aegis_orchestrator_core::domain::workflow::RegistrationRefusal;
            match e.downcast_ref::<RegistrationRefusal>() {
                Some(RegistrationRefusal::NoAuthority(sentence)) => {
                    return Ok((
                        StatusCode::FORBIDDEN,
                        Json(serde_json::json!({
                            "error": "unattended_needs_authority",
                            "message": sentence,
                        })),
                    )
                        .into_response())
                }
                Some(RegistrationRefusal::Unacknowledged(warnings)) => {
                    return Ok((
                        StatusCode::CONFLICT,
                        Json(serde_json::json!({
                            "error": "standing_allow_warning",
                            "message": e.to_string(),
                            "warnings": warnings,
                        })),
                    )
                        .into_response())
                }
                None => {}
            }
            if let Some((status, body)) = platform_registration_fault(&e) {
                return Ok((status, Json(body)).into_response());
            }
            Ok((
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "error": format!("Failed to register workflow: {}", e)
                })),
            )
                .into_response())
        }
    }
}

/// The answer to a registration that failed for a fault of the platform:
/// 503, with the sentence that says the workflow is not at fault (zaru
/// ITEM-1463). `None` for any other failure.
fn platform_registration_fault(error: &anyhow::Error) -> Option<(StatusCode, serde_json::Value)> {
    let fault = error
        .downcast_ref::<aegis_orchestrator_core::application::ports::WorkflowWorkerUnavailable>()?;
    Some((
        StatusCode::SERVICE_UNAVAILABLE,
        serde_json::json!({
            "error": "workflow_engine_unavailable",
            "message": fault.to_string(),
        }),
    ))
}

/// The workflow-run routes' own narrow state: the use case that starts a
/// run, and nothing else of `AppState` (aegis-architecture ITEM-83).
#[derive(Clone)]
pub(crate) struct WorkflowRunState {
    pub(crate) start_workflow_execution: Arc<dyn StartWorkflowExecutionUseCase>,
}

/// `POST /v1/workflows/temporal/execute` and the legacy
/// `POST /v1/workflows/{name}/run`, merged into the daemon router by
/// `router::create_router` beneath the same layers as every other route.
/// They hold the one use case a run needs rather than the whole `AppState`,
/// so their regression tests drive them over HTTP (AEGIS ADR-072 §9;
/// aegis-architecture ITEM-83).
pub(crate) fn workflow_run_router(state: WorkflowRunState) -> Router {
    Router::new()
        .route(
            "/v1/workflows/{name}/run",
            post(run_workflow_legacy_handler),
        )
        .route(
            "/v1/workflows/temporal/execute",
            post(execute_temporal_workflow_handler),
        )
        .with_state(state)
}

/// POST /v1/workflows/temporal/execute - Start a workflow execution
pub(crate) async fn execute_temporal_workflow_handler(
    State(state): State<WorkflowRunState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Json(mut request): Json<StartWorkflowExecutionRequest>,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("workflow:run")?;
    workflow_run_caller(identity.as_ref().map(|identity| &identity.0), &mut request)?;
    // Audit 002 §4.8: NEVER trust body-supplied `tenant_id`. The authenticated
    // JWT identity is the only source of truth for the executing tenant.
    // A body that carries `tenant_id` for tenant-B while the JWT belongs to
    // tenant-A previously executed under tenant-B's quota and security
    // context — a cross-tenant privilege escalation. Overwrite
    // unconditionally with the JWT-derived tenant.
    let tenant_id = resolve_execute_tenant(
        identity.as_ref().map(|identity| &identity.0),
        workspace.as_ref().map(|w| &w.0),
        &mut request,
    );
    match state
        .start_workflow_execution
        .start_execution_for_tenant(&tenant_id, request, identity.as_ref().map(|ext| &ext.0))
        .await
    {
        Ok(res) => Ok((StatusCode::OK, Json(res)).into_response()),
        Err(e) => {
            let (status, headers, body) = workflow_start_failure(&e);
            Ok((status, headers, Json(body)).into_response())
        }
    }
}

/// The answer of `POST /v1/workflows/temporal/execute` (and the legacy
/// `POST /v1/workflows/{name}/run`) when the run did not start: its status,
/// its headers and its body.
fn workflow_start_failure(
    e: &anyhow::Error,
) -> (StatusCode, axum::http::HeaderMap, serde_json::Value) {
    use aegis_orchestrator_core::domain::execution::ExecutionError;
    // AEGIS ADR-072 §9: an exhausted rate limit is 429 with its headers.
    if let Some(limited) = super::agents::rate_limit_refusal(e) {
        return limited;
    }
    // AEGIS ADR-148, A10: a run naming an archived version is
    // refused 409 with the name's active version.
    if let Some(archived) =
        e.downcast_ref::<aegis_orchestrator_core::domain::repository::ArchivedTarget>()
    {
        return (
            StatusCode::CONFLICT,
            axum::http::HeaderMap::new(),
            serde_json::json!({
                "error": archived.to_string(),
                "active_version": archived.active_version,
            }),
        );
    }
    let error_str = e.to_string();
    // AEGIS ADR-092 D7: an input the workflow's input_schema refuses is 422.
    let unfit = matches!(
        e.downcast_ref::<ExecutionError>(),
        Some(ExecutionError::InvalidExecutionInput(_))
    );
    let status = if unfit {
        StatusCode::UNPROCESSABLE_ENTITY
    } else {
        StatusCode::BAD_REQUEST
    };
    (
        status,
        axum::http::HeaderMap::new(),
        serde_json::json!({
            "error": format!("Failed to start workflow execution: {}", error_str)
        }),
    )
}

/// Resolve the executing tenant for `execute_temporal_workflow_handler`.
///
/// Audit 002 §4.8: The JWT identity's tenant is the only source of truth.
/// Any `tenant_id` carried in the request body is *unconditionally
/// overwritten* with the JWT-derived tenant. Returning early without
/// overwriting (e.g. via `get_or_insert_with`) lets a tenant-A caller
/// execute under tenant-B's quota and security context.
/// A workflow run acts as its caller, in the caller's context (AEGIS
/// security-audits/015, G): the body's `security_context_name` is never
/// trusted, and a run with no identity is answered 401.
fn workflow_run_caller(
    identity: Option<&UserIdentity>,
    request: &mut StartWorkflowExecutionRequest,
) -> Result<(), (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    let identity = identity.ok_or_else(|| {
        (
            axum::http::StatusCode::UNAUTHORIZED,
            axum::Json(
                serde_json::json!({"error": "a workflow run needs an authenticated caller"}),
            ),
        )
    })?;
    request.security_context_name = Some(identity.to_security_context_name());
    Ok(())
}

fn resolve_execute_tenant(
    identity: Option<&UserIdentity>,
    workspace: Option<&TenantId>,
    request: &mut StartWorkflowExecutionRequest,
) -> TenantId {
    let tenant_id = tenant_for_request(identity, workspace);
    request.tenant_id = Some(tenant_id.clone());
    tenant_id
}

/// POST /v1/workflows/:name/run - Execute a workflow (Legacy endpoint for CLI)
#[derive(serde::Deserialize)]
pub(crate) struct RunWorkflowLegacyRequest {
    input: serde_json::Value,
    #[serde(default)]
    blackboard: Option<serde_json::Value>,
    #[serde(default)]
    intent: Option<String>,
}

#[derive(serde::Deserialize, Default)]
pub(crate) struct RunWorkflowQuery {
    version: Option<String>,
}

pub(crate) async fn run_workflow_legacy_handler(
    State(state): State<WorkflowRunState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(name): Path<String>,
    Query(query): Query<RunWorkflowQuery>,
    Json(request): Json<RunWorkflowLegacyRequest>,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("workflow:run")?;
    let req = StartWorkflowExecutionRequest {
        key_scopes: None,
        workload_initiator: None,
        seal_attestation: None,
        workflow_id: name,
        input: request.input,
        blackboard: request.blackboard,
        version: query.version,
        tenant_id: Some(tenant_for_request(
            identity.as_ref().map(|identity| &identity.0),
            workspace.as_ref().map(|w| &w.0),
        )),
        security_context_name: identity
            .as_ref()
            .map(|ext| ext.0.to_security_context_name()),
        intent: request.intent,
    };
    // Re-use execute handler but bypass the scope check (already checked above)
    let bypass_guard = ScopeGuard(vec!["workflow:run".to_string()]);
    execute_temporal_workflow_handler(State(state), bypass_guard, identity, workspace, Json(req))
        .await
}

#[derive(serde::Deserialize, Default)]
pub(crate) struct ListWorkflowsQuery {
    scope: Option<String>,
    #[serde(default)]
    visible: Option<bool>,
    /// `active` (the default), `archived` or `all` (AEGIS ADR-148).
    status: Option<String>,
    /// Also the versions registered from inline specs, each marked
    /// `ephemeral: true` (AEGIS ADR-173 D6).
    #[serde(default)]
    include_ephemeral: bool,
}

/// `row`, saying `ephemeral: true` where it is an inline spec's version
/// (AEGIS ADR-173 D6). Any other row is answered as it is.
fn marked(mut row: serde_json::Value, ephemeral: bool) -> serde_json::Value {
    if ephemeral {
        row["ephemeral"] = serde_json::Value::Bool(true);
    }
    row
}

/// How many workflows' executions a list counts at once.
const COUNTS_AT_ONCE: usize = 16;

/// GET /v1/workflows - List all workflows
pub(crate) async fn list_workflows_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    axum::extract::Query(query): axum::extract::Query<ListWorkflowsQuery>,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("workflow:list")?;
    let identity_ref = identity.as_ref().map(|identity| &identity.0);
    let tenant_id = tenant_for_request(identity_ref, workspace.as_ref().map(|w| &w.0));

    use aegis_orchestrator_core::domain::repository::{
        StatusFilter, WorkflowListing, STATUS_FILTER_REFUSAL,
    };
    let Ok(filter) = StatusFilter::parse(query.status.as_deref()) else {
        return Ok((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": STATUS_FILTER_REFUSAL})),
        )
            .into_response());
    };

    // Operator cross-tenant aggregation (ADR-097): when caller is an operator
    // and no explicit scope filter is supplied, return every workflow across
    // every tenant — each carries its own `tenant_id` in the projection.
    let listing = if is_operator(identity_ref) && query.scope.as_deref() != Some("global") {
        WorkflowListing::All
    } else if query.scope.as_deref() == Some("global") {
        WorkflowListing::Global
    } else if query.visible.unwrap_or(false) {
        WorkflowListing::Visible(&tenant_id)
    } else {
        WorkflowListing::Tenant(&tenant_id)
    };
    let workflows = match state
        .workflow_repo
        .list_shown(listing, filter, query.include_ephemeral)
        .await
    {
        Ok(workflows) => workflows,
        Err(err) => {
            warn!(
                "Failed to list workflows for tenant_id={}: {}",
                tenant_id, err
            );
            Vec::new()
        }
    };

    let counts: Vec<i64> = {
        let futs: Vec<_> = workflows
            .iter()
            .map(|(w, ephemeral)| {
                let repo = state.workflow_execution_repo.clone();
                let workflows = state.workflow_repo.clone();
                let ephemeral = *ephemeral;
                let tid = w.tenant_id.clone();
                let wid = w.id;
                let name = w.metadata.name.clone();
                async move {
                    // A name's executions across its versions (AEGIS
                    // ADR-148); an ephemeral version counts its own.
                    let ids = if ephemeral {
                        vec![wid]
                    } else {
                        match workflows.version_ids_visible(&tid, &name).await {
                            Ok(ids) if !ids.is_empty() => ids,
                            _ => vec![wid],
                        }
                    };
                    match repo.count_by_workflows_for_tenant(&tid, &ids).await {
                        Ok(count) => count,
                        Err(err) => {
                            warn!(
                                workflow_id = %wid.0,
                                tenant_id = %tid,
                                error = %err,
                                "Failed to fetch workflow execution count; defaulting to 0"
                            );
                            0
                        }
                    }
                }
            })
            .collect();
        // A few at a time: with the ephemeral versions a list can be long.
        use futures::StreamExt;
        futures::stream::iter(futs)
            .buffered(COUNTS_AT_ONCE)
            .collect()
            .await
    };
    let workflow_list: Vec<serde_json::Value> = workflows
        .iter()
        .enumerate()
        .map(|(idx, (w, ephemeral))| {
            let row = serde_json::json!({
                "id": w.id.0,
                "name": w.metadata.name,
                "version": w.metadata.version,
                "description": w.metadata.description,
                "scope": w.scope.to_string(),
                "status": w.status.as_db_str(),
                "labels": w.metadata.labels,
                "created_at": w.created_at.to_rfc3339(),
                "updated_at": w.updated_at.map(|t| t.to_rfc3339()),
                "tenant_id": w.tenant_id.as_str(),
                "input_schema": w.metadata.input_schema,
                "execution_count": counts[idx],
            });
            marked(row, *ephemeral)
        })
        .collect();

    Ok((StatusCode::OK, Json(workflow_list)).into_response())
}

/// GET /v1/workflows/:name - Get workflow details
pub(crate) async fn get_workflow_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(name): Path<String>,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("workflow:read")?;
    let identity_ref = identity.as_ref().map(|identity| &identity.0);
    let tenant_id = tenant_for_request(identity_ref, workspace.as_ref().map(|w| &w.0));

    // Operator cross-tenant fetch (ADR-097): scan `list_all` and find the
    // first workflow whose name matches. A `find_by_name_unscoped` repo
    // method can replace this in a follow-up if perf demands it.
    let workflow_lookup = if is_operator(identity_ref) {
        match state.workflow_repo.list_all().await {
            Ok(workflows) => Ok(workflows.into_iter().find(|w| w.metadata.name == name)),
            Err(e) => Err(e),
        }
    } else {
        state
            .workflow_repo
            .find_by_name_visible(&tenant_id, &name)
            .await
    };

    match workflow_lookup {
        Ok(Some(workflow)) => {
            let manifest_yaml = match WorkflowParser::to_yaml(&workflow) {
                Ok(yaml) => yaml,
                Err(err) => {
                    warn!(
                        workflow_name = %workflow.metadata.name,
                        workflow_id = %workflow.id.0,
                        error = %err,
                        "Failed to serialize workflow to YAML in get_workflow_handler"
                    );
                    String::new()
                }
            };
            Ok((
                StatusCode::OK,
                Json(serde_json::json!({
                    "id": workflow.id.0,
                    "name": workflow.metadata.name,
                    "version": workflow.metadata.version,
                    "description": workflow.metadata.description,
                    "scope": workflow.scope.to_string(),
                    "status": workflow.status.as_db_str(),
                    "labels": workflow.metadata.labels,
                    "created_at": workflow.created_at.to_rfc3339(),
                    "updated_at": workflow.updated_at.map(|t| t.to_rfc3339()),
                    "tenant_id": workflow.tenant_id.as_str(),
                    "input_schema": workflow.metadata.input_schema,
                    "manifest_yaml": manifest_yaml,
                })),
            )
                .into_response())
        }
        _ => Ok((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "error": format!("Workflow '{name}' not found")
            })),
        )
            .into_response()),
    }
}

/// The query of `GET /v1/workflows/{name}/versions`.
#[derive(serde::Deserialize, Default)]
pub(crate) struct ListWorkflowVersionsQuery {
    /// As [`ListWorkflowsQuery::include_ephemeral`].
    #[serde(default)]
    include_ephemeral: bool,
}

/// GET /v1/workflows/:name/versions - List all versions of a workflow
pub(crate) async fn list_workflow_versions_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(name): Path<String>,
    Query(query): Query<ListWorkflowVersionsQuery>,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("workflow:list")?;
    let tenant_id = tenant_for_request(
        identity.as_ref().map(|identity| &identity.0),
        workspace.as_ref().map(|w| &w.0),
    );
    // The tenant's rows of the name and, for a tenant other than the
    // system's, the built-in's global rows, any status (AEGIS ADR-148).
    let rows = workflow_versions_shown(
        state.workflow_repo.as_ref(),
        &tenant_id,
        &name,
        query.include_ephemeral,
    )
    .await;
    match rows {
        Ok(workflows) => {
            let versions: Vec<serde_json::Value> = workflows
                .iter()
                .map(|(w, ephemeral)| {
                    let row = serde_json::json!({
                        "id": w.id.0,
                        "name": w.metadata.name,
                        "version": w.metadata.version,
                        "description": w.metadata.description,
                        "scope": w.scope.to_string(),
                        "status": w.status.as_db_str(),
                        "created_at": w.created_at.to_rfc3339(),
                        "tenant_id": w.tenant_id.as_str(),
                    });
                    marked(row, *ephemeral)
                })
                .collect();
            Ok((StatusCode::OK, Json(serde_json::json!(versions))))
        }
        Err(e) => Ok((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e.to_string()})),
        )),
    }
}

/// What the versions list of `name` shows: the rows of
/// [`workflow_versions_for_tenant`] and, where `include_ephemeral` asks for
/// them, the tenant's ephemeral versions of it (AEGIS ADR-173 D6), newest
/// first. Each row says whether it is an ephemeral version.
pub(crate) async fn workflow_versions_shown(
    repo: &dyn WorkflowRepository,
    tenant_id: &TenantId,
    name: &str,
    include_ephemeral: bool,
) -> Result<Vec<(Workflow, bool)>, RepositoryError> {
    use aegis_orchestrator_core::domain::repository::{StatusFilter, WorkflowListing};

    let rows = workflow_versions_for_tenant(repo, tenant_id, name).await?;
    let mut shown: Vec<(Workflow, bool)> = rows.into_iter().map(|w| (w, false)).collect();
    if include_ephemeral {
        let own = WorkflowListing::Tenant(tenant_id);
        let rows = repo
            .list_ephemeral(own, StatusFilter::All, Some(name))
            .await?;
        shown.extend(rows.into_iter().map(|w| (w, true)));
        shown.sort_by_key(|(w, _)| std::cmp::Reverse(w.created_at));
    }
    Ok(shown)
}

/// The tenant's rows of `name` and, for a tenant other than the system's,
/// the built-in's global rows, any status (AEGIS ADR-148). Each row once,
/// newest first.
pub(crate) async fn workflow_versions_for_tenant(
    repo: &dyn WorkflowRepository,
    tenant_id: &TenantId,
    name: &str,
) -> Result<Vec<Workflow>, RepositoryError> {
    let mut rows = repo.list_by_name_for_tenant(tenant_id, name).await?;
    if !tenant_id.is_system() {
        rows.extend(
            repo.list_by_name_for_tenant(&TenantId::system(), name)
                .await?
                .into_iter()
                .filter(|w| w.scope == WorkflowScope::Global),
        );
    }
    // A repository's read for a tenant may already hold the system's global
    // rows, so the second read can answer a row the first did: each row is
    // kept once, by its id, as `version_ids_visible` keeps them.
    let mut seen = std::collections::HashSet::new();
    rows.retain(|w| seen.insert(w.id.0));
    rows.sort_by_key(|w| std::cmp::Reverse(w.created_at));
    Ok(rows)
}

/// The body of `POST /v1/workflows/{id_or_name}/status` and
/// `POST /v1/agents/{id_or_name}/status` (AEGIS ADR-148).
#[derive(serde::Deserialize)]
pub(crate) struct SetStatusBody {
    /// `active` or `archived`.
    pub(crate) status: String,
    /// The version, when a name has several.
    #[serde(default)]
    pub(crate) version: Option<String>,
}

/// POST /v1/workflows/:id_or_name/status - Archive or unarchive a workflow
/// version of the caller's tenant (AEGIS ADR-148). A built-in is
/// refused 403: its status is set by its deploy. A name with several
/// versions and no `version` is refused 409.
pub(crate) async fn set_workflow_status_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(id_or_name): Path<String>,
    Json(body): Json<SetStatusBody>,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("workflow:deploy")?;
    use aegis_orchestrator_core::domain::repository::{StatusChange, BUILTIN_STATUS_REFUSAL};
    use aegis_orchestrator_core::domain::workflow::WorkflowStatus;

    let Some(status) = WorkflowStatus::from_db_str(body.status.trim()) else {
        return Ok((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "status must be one of: active, archived"})),
        ));
    };
    let tenant_id = tenant_for_request(
        identity.as_ref().map(|identity| &identity.0),
        workspace.as_ref().map(|w| &w.0),
    );
    match state
        .workflow_repo
        .change_status(&tenant_id, &id_or_name, body.version.as_deref(), status)
        .await
    {
        Ok(StatusChange::Changed(workflow)) => Ok((
            StatusCode::OK,
            Json(serde_json::json!({
                "id": workflow.id.0,
                "name": workflow.metadata.name,
                "version": workflow.metadata.version,
                "status": workflow.status.as_db_str(),
            })),
        )),
        Ok(StatusChange::NotFound) => Ok((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": format!("workflow '{id_or_name}' not found")})),
        )),
        Ok(StatusChange::Global) => Ok((
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error": BUILTIN_STATUS_REFUSAL})),
        )),
        Ok(StatusChange::Ambiguous { name, versions }) => Ok((
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": StatusChange::<()>::ambiguous_sentence(&name, versions)
            })),
        )),
        Err(e) => Ok((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e.to_string()})),
        )),
    }
}

/// The answer to a scope change that was not made.
fn scope_change_refusal(refusal: ScopeChangeError) -> (StatusCode, Json<serde_json::Value>) {
    match refusal {
        ScopeChangeError::NameCollision {
            existing_id,
            name,
            version,
        } => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": format!("Name collision: workflow '{name}' v{version} already exists at target scope"),
                "existing_id": existing_id.0,
            })),
        ),
        ScopeChangeError::Unauthorized { reason } => (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error": reason})),
        ),
        e @ ScopeChangeError::NotFound => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": e.to_string()})),
        ),
        e @ ScopeChangeError::InvalidTransition { .. } => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": e.to_string()})),
        ),
        e @ ScopeChangeError::Repository(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e.to_string()})),
        ),
    }
}

/// POST /v1/workflows/:id_or_name/scope - Change workflow scope (promote/demote)
pub(crate) async fn update_workflow_scope_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(id_or_name): Path<String>,
    Json(body): Json<serde_json::Value>,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("workflow:deploy")?;
    use aegis_orchestrator_core::domain::workflow::WorkflowScope;

    let tenant_id = tenant_for_request(
        identity.as_ref().map(|identity| &identity.0),
        workspace.as_ref().map(|w| &w.0),
    );
    // Parse target_scope from body
    let target_scope_str = match body.get("target_scope").and_then(|v| v.as_str()) {
        Some(s) => s.to_string(),
        None => {
            return Ok((
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "missing 'target_scope' field"})),
            )
                .into_response());
        }
    };

    let target_scope = match target_scope_str.as_str() {
        "global" => WorkflowScope::Global,
        "tenant" => WorkflowScope::Tenant,
        other => {
            return Ok((
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": format!("invalid scope: '{other}'. Valid values: global, tenant")})),
            )
                .into_response());
        }
    };

    // Resolve workflow by UUID or name
    let workflow = if let Ok(uuid) = id_or_name.parse::<Uuid>() {
        let wf_id = aegis_orchestrator_core::domain::workflow::WorkflowId(uuid);
        state
            .workflow_repo
            .find_by_id_for_tenant(&tenant_id, wf_id)
            .await
    } else {
        state
            .workflow_repo
            .find_by_name_for_tenant(&tenant_id, &id_or_name)
            .await
    };

    let workflow = match workflow {
        Ok(Some(w)) => w,
        Ok(None) => {
            return Ok((
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": format!("workflow '{}' not found", id_or_name)})),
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

    // Every scope change is to or from global: an operator's alone (AEGIS
    // security-audits/020).
    super::refuse_global_write(
        matches!(target_scope, WorkflowScope::Global)
            || matches!(workflow.scope, WorkflowScope::Global),
        identity.as_ref().map(|identity| &identity.0),
    )?;

    let previous_scope = workflow.scope.to_string();
    let workflow_id = workflow.id;

    let requester =
        super::scope_change_requester(identity.as_ref().map(|identity| &identity.0), tenant_id);

    match state
        .workflow_scope_service
        .change_scope(workflow_id, target_scope.clone(), &requester)
        .await
    {
        Ok(()) => Ok((
            StatusCode::OK,
            Json(serde_json::json!({
                "workflow_id": workflow_id.0,
                "previous_scope": previous_scope,
                "new_scope": target_scope.to_string(),
            })),
        )
            .into_response()),
        Err(e) => Ok(scope_change_refusal(e).into_response()),
    }
}

#[cfg(test)]
mod tests {
    //! Audit 002 §4.8 regression tests: `execute_temporal_workflow_handler`
    //! must NEVER trust body-supplied `tenant_id`. The JWT identity is the
    //! only source of truth.

    use super::*;
    use aegis_orchestrator_core::domain::iam::{IdentityKind, UserIdentity, ZaruTier};
    use aegis_orchestrator_core::domain::tenant::TenantId;

    /// A workflow that could not be registered for a fault of the platform
    /// answers 503 with the sentence that says so; any other failure is left
    /// to the route's 400.
    #[test]
    fn a_registration_the_platform_failed_answers_503() {
        use aegis_orchestrator_core::application::ports::WorkflowWorkerUnavailable;
        for fault in [
            WorkflowWorkerUnavailable::NotAdmitted,
            WorkflowWorkerUnavailable::NotReady,
        ] {
            let (status, body) =
                platform_registration_fault(&fault.into()).expect("a fault of the platform");
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
            assert_eq!(body["error"], "workflow_engine_unavailable");
            assert_eq!(body["message"], fault.to_string());
        }
        assert!(platform_registration_fault(&anyhow::anyhow!("a parse error")).is_none());
    }

    /// AEGIS ADR-072 §9 (aegis-architecture ITEM-83): a workflow run an
    /// exhausted window refuses answers 429 with `Retry-After` and the
    /// `X-RateLimit-*` headers, and a body naming the resource, the window
    /// and the retry time, never a 400.
    #[test]
    fn a_rate_limited_workflow_run_answers_429_with_its_limit() {
        let refused: anyhow::Error =         aegis_orchestrator_core::domain::rate_limit::RateLimitExceeded {
            resource_type: aegis_orchestrator_core::domain::rate_limit::RateLimitResourceType::WorkflowExecution,
            scope: aegis_orchestrator_core::domain::rate_limit::RateLimitScope::Tenant {
                tenant_id: TenantId::consumer(),
            },
            bucket: Some(aegis_orchestrator_core::domain::rate_limit::RateLimitBucket::PerMinute),
            limit: 10,
            remaining: 0,
            retry_after_seconds: 42,
        }
        .into();
        let (status, headers, body) = workflow_start_failure(&refused);
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
        for name in [
            "retry-after",
            "x-ratelimit-limit",
            "x-ratelimit-remaining",
            "x-ratelimit-reset",
        ] {
            assert!(headers.contains_key(name), "no {name}: {headers:?}");
        }
        assert_eq!(headers["retry-after"], "42");
        assert_eq!(
            (
                &body["resource"],
                &body["window"],
                &body["retry_after_seconds"]
            ),
            (
                &serde_json::json!("workflow_execution"),
                &serde_json::json!("per_minute"),
                &serde_json::json!(42)
            ),
            "{body}"
        );
    }

    /// AEGIS ADR-092 D7: a workflow run whose input the `input_schema`
    /// refuses answers 422 with the validation's sentence; any other failure
    /// to start stays a 400.
    #[test]
    fn a_workflow_run_with_an_input_the_schema_refuses_answers_422() {
        use aegis_orchestrator_core::domain::execution::ExecutionError;
        let unmet = "Input validation failed: \"branch\" is a required property";
        let unfit: anyhow::Error = ExecutionError::InvalidExecutionInput(unmet.into()).into();
        let (status, _, body) = workflow_start_failure(&unfit);
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|told| told.contains(unmet)),
            "{body}"
        );
        let (status, _, body) = workflow_start_failure(&anyhow::anyhow!("no such workflow"));
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }

    fn run_naming_context(context: Option<&str>) -> StartWorkflowExecutionRequest {
        StartWorkflowExecutionRequest {
            key_scopes: None,
            workload_initiator: None,
            seal_attestation: None,
            workflow_id: "outreach".to_string(),
            input: serde_json::json!({}),
            blackboard: None,
            version: None,
            tenant_id: None,
            security_context_name: context.map(str::to_string),
            intent: None,
        }
    }

    /// AEGIS security-audits/015, G: a workflow run with no identity is
    /// refused, never run in the operator's context.
    #[test]
    fn workflow_run_without_identity_is_refused() {
        let mut request = run_naming_context(None);
        let (status, _) =
            workflow_run_caller(None, &mut request).expect_err("a run with no identity is refused");
        assert_eq!(status, axum::http::StatusCode::UNAUTHORIZED);
    }

    /// AEGIS security-audits/015, G: the body's context is not trusted; the
    /// run takes its caller's, whatever the body names or omits.
    #[test]
    fn a_body_security_context_is_not_trusted() {
        let consumer = consumer_user_identity("u-consumer");
        let tenant_user = tenant_user_identity("acme");
        for (caller, expected) in [
            (&consumer, "zaru-free"),
            (&tenant_user, "aegis-tenant-user"),
        ] {
            for named in [
                Some("aegis-system-operator"),
                Some("aegis-tenant-user"),
                None,
            ] {
                let mut request = run_naming_context(named);
                workflow_run_caller(Some(caller), &mut request).unwrap();
                assert_eq!(
                    request.security_context_name.as_deref(),
                    Some(expected),
                    "{named:?}"
                );
            }
        }
    }

    fn tenant_user_identity(slug: &str) -> UserIdentity {
        UserIdentity {
            sub: format!("user-{slug}"),
            realm_slug: format!("tenant-{slug}"),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::TenantUser {
                tenant_slug: slug.into(),
            },
        }
    }

    fn consumer_user_identity(sub: &str) -> UserIdentity {
        UserIdentity {
            sub: sub.into(),
            realm_slug: "zaru-consumer".into(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::ConsumerUser {
                zaru_tier: ZaruTier::Free,
                tenant_id: TenantId::consumer(),
            },
        }
    }

    fn empty_request_with_body_tenant(t: TenantId) -> StartWorkflowExecutionRequest {
        StartWorkflowExecutionRequest {
            key_scopes: None,
            workload_initiator: None,
            seal_attestation: None,
            workflow_id: "wf-x".into(),
            input: serde_json::json!({}),
            blackboard: None,
            version: None,
            tenant_id: Some(t),
            security_context_name: None,
            intent: None,
        }
    }

    /// Audit 002 §4.8: tenant-A caller submits a body claiming tenant-B.
    /// The handler MUST overwrite the body's tenant_id with tenant-A
    /// (the JWT-derived tenant) and MUST return tenant-A as the dispatch
    /// tenant. Before the fix, `get_or_insert_with` accepted the body
    /// value and tenant-A would have executed against tenant-B's quota.
    #[test]
    fn execute_handler_ignores_body_tenant_id_when_jwt_is_tenant_user() {
        let identity = tenant_user_identity("acme");
        let attacker_target = TenantId::from_realm_slug("victim").unwrap();
        let mut request = empty_request_with_body_tenant(attacker_target.clone());
        // Sanity: the body claims tenant-B.
        assert_eq!(request.tenant_id.as_ref().unwrap(), &attacker_target);

        let resolved = resolve_execute_tenant(Some(&identity), None, &mut request);

        // Resolved dispatch tenant is tenant-A (from JWT), not tenant-B (from body).
        assert_eq!(resolved.as_str(), "acme");
        // Body's tenant_id has been *overwritten* with tenant-A — downstream
        // `start_execution_for_tenant` MUST receive only the JWT tenant.
        assert_eq!(request.tenant_id.as_ref().unwrap().as_str(), "acme");
        assert_ne!(request.tenant_id.as_ref().unwrap(), &attacker_target);
    }

    /// Audit 002 §4.8: tenant-A consumer caller submits a body claiming
    /// another consumer's per-user tenant. The handler MUST overwrite with
    /// the JWT-derived per-user tenant (ADR-097) — never the body value.
    #[test]
    fn execute_handler_ignores_body_tenant_id_when_jwt_is_consumer() {
        let identity = consumer_user_identity("user-alice");
        let alice_tenant = TenantId::for_consumer_user("user-alice").unwrap();
        let bob_tenant = TenantId::for_consumer_user("user-bob").unwrap();
        let mut request = empty_request_with_body_tenant(bob_tenant.clone());

        let resolved = resolve_execute_tenant(Some(&identity), None, &mut request);

        assert_eq!(resolved, alice_tenant);
        assert_eq!(request.tenant_id.as_ref().unwrap(), &alice_tenant);
        assert_ne!(request.tenant_id.as_ref().unwrap(), &bob_tenant);
    }

    /// Audit 002 §4.8: even when the body carries no tenant_id at all, the
    /// handler must populate it from the JWT (so the inner use case never
    /// hits its `tenant_id is required` guard for an authenticated path).
    #[test]
    fn execute_handler_populates_tenant_from_jwt_when_body_is_missing() {
        let identity = tenant_user_identity("acme");
        let mut request = StartWorkflowExecutionRequest {
            key_scopes: None,
            workload_initiator: None,
            seal_attestation: None,
            workflow_id: "wf-x".into(),
            input: serde_json::json!({}),
            blackboard: None,
            version: None,
            tenant_id: None,
            security_context_name: None,
            intent: None,
        };

        let resolved = resolve_execute_tenant(Some(&identity), None, &mut request);

        assert_eq!(resolved.as_str(), "acme");
        assert_eq!(request.tenant_id.as_ref().unwrap().as_str(), "acme");
    }
}

/// AEGIS security-audits/020: `POST /v1/workflows?scope=global` and
/// `POST /v1/workflows/{name}/scope` write a global workflow for an operator
/// alone, and each global registration is recorded.
#[cfg(test)]
mod global_scope_tests {
    use super::*;
    use crate::daemon::handlers::global_scope_identities::{
        assert_refused, non_operators, operator, readonly_operator,
    };
    use aegis_orchestrator_core::domain::global_scope::GlobalScopeAction;
    use aegis_orchestrator_core::domain::workflow::WorkflowScope;

    #[test]
    fn registering_with_scope_global_is_refused_to_every_non_operator() {
        for who in non_operators() {
            assert_refused(
                register_target(Some("global"), who.as_ref(), None).expect_err("refused"),
            );
        }
    }

    /// AEGIS DEC-97 c4 (Jeshua, Q-4; ITEM-227): `POST /v1/workflows?scope=global`
    /// by an `aegis:readonly` operator holding `workflow:deploy` is refused,
    /// 403; it still registers in its own tenant.
    #[test]
    fn a_readonly_operator_registers_no_global_workflow() {
        assert_refused(
            register_target(Some("global"), Some(&readonly_operator()), None).expect_err("refused"),
        );
        let (_, scope) =
            register_target(None, Some(&readonly_operator()), None).expect("own tenant");
        assert_eq!(scope, WorkflowScope::Tenant);
    }

    #[test]
    fn an_operator_registers_with_scope_global_in_the_system_tenant() {
        let (tenant, scope) =
            register_target(Some("global"), Some(&operator()), None).expect("an operator");
        assert!(tenant.is_system());
        assert_eq!(scope, WorkflowScope::Global);
    }

    #[test]
    fn anyone_registers_in_their_own_tenant() {
        for who in non_operators().into_iter().chain([Some(operator())]) {
            let (_, scope) = register_target(None, who.as_ref(), None).expect("own tenant");
            assert_eq!(scope, WorkflowScope::Tenant);
        }
    }

    #[test]
    fn a_global_registration_is_recorded_with_its_writer_version_and_force() {
        let row = global_register_audit_row(
            Some(&operator()),
            &WorkflowScope::Global,
            "builtin-workflow-generator",
            "1.0.0",
            true,
        )
        .expect("a global registration is recorded");
        assert_eq!(row.actor_id, "sub-1");
        assert_eq!(row.action, GlobalScopeAction::WorkflowRegister);
        assert_eq!(
            row.target_resource,
            "workflow:builtin-workflow-generator@1.0.0"
        );
        assert_eq!(row.after_state["force"], true);
        assert!(global_register_audit_row(
            Some(&operator()),
            &WorkflowScope::Tenant,
            "mine",
            "1.0.0",
            false
        )
        .is_none());
    }
}

/// What `POST /v1/workflows/{name}/scope` answers when the scope was not
/// changed.
#[cfg(test)]
mod scope_change_refusals {
    use super::{scope_change_refusal, ScopeChangeError};
    use aegis_orchestrator_core::domain::repository::RepositoryError;
    use aegis_orchestrator_core::domain::workflow::WorkflowId;
    use axum::http::StatusCode;

    /// A workflow that is gone when its scope is written answers 404, as an
    /// agent does.
    #[test]
    fn a_workflow_that_is_gone_answers_404() {
        let (status, body) = scope_change_refusal(ScopeChangeError::NotFound);
        assert_eq!(status, StatusCode::NOT_FOUND, "{body:?}");
        assert_eq!(body["error"], "Workflow not found");
    }

    /// A store that cannot be read or written is no mistake of the caller: it
    /// answers 500, as an agent's scope change does.
    #[test]
    fn a_store_that_fails_answers_500() {
        let (status, body) = scope_change_refusal(ScopeChangeError::Repository(
            RepositoryError::Database("no connection".to_string()),
        ));
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body:?}");
    }

    #[test]
    fn the_other_refusals_keep_their_answers() {
        let existing_id = WorkflowId::new();
        let (status, body) = scope_change_refusal(ScopeChangeError::NameCollision {
            existing_id,
            name: "report".to_string(),
            version: "1.0.0".to_string(),
        });
        assert_eq!(status, StatusCode::CONFLICT, "{body:?}");
        assert_eq!(body["existing_id"], existing_id.0.to_string());

        let (status, body) = scope_change_refusal(ScopeChangeError::Unauthorized {
            reason: "operators only".to_string(),
        });
        assert_eq!(status, StatusCode::FORBIDDEN, "{body:?}");
        assert_eq!(body["error"], "operators only");

        let (status, body) = scope_change_refusal(ScopeChangeError::InvalidTransition {
            from: "global".to_string(),
            to: "global".to_string(),
        });
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
    }
}

/// A built-in version list for a tenant other than the system tenant.
///
/// `list_by_name_for_tenant` already returns the system's global rows to
/// every tenant. The versions handler then asks for those same rows again.
/// Each stored version must appear once.
#[cfg(test)]
mod versions_listed_once {
    use super::workflow_versions_for_tenant;

    use aegis_orchestrator_core::domain::tenant::TenantId;
    use aegis_orchestrator_core::domain::workflow::WorkflowScope;
    use aegis_orchestrator_core::infrastructure::repositories::postgres_workflow::PostgresWorkflowRepository;
    use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;
    use chrono::{DateTime, Utc};
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
    use sqlx::PgPool;
    use uuid::Uuid;

    fn postgres_url() -> Option<String> {
        match std::env::var("AEGIS_TEST_POSTGRES_URL") {
            Ok(url) if !url.is_empty() => Some(url),
            _ if std::env::var_os("CI").is_some() => {
                panic!(
                    "AEGIS_TEST_POSTGRES_URL is not set; in CI these tests must reach PostgreSQL"
                )
            }
            _ => {
                eprintln!("skipped: AEGIS_TEST_POSTGRES_URL is not set");
                None
            }
        }
    }

    struct TestDb {
        server: PgPool,
        name: String,
        pool: PgPool,
    }

    impl TestDb {
        async fn create() -> Option<Self> {
            let url = postgres_url()?;
            let server = PgPoolOptions::new()
                .max_connections(1)
                .connect(&url)
                .await
                .expect("connect to the test PostgreSQL");
            let name = format!("aegis_versions_{}", Uuid::new_v4().simple());
            sqlx::query(&format!("CREATE DATABASE {name}"))
                .execute(&server)
                .await
                .expect("create the test database");
            let options: PgConnectOptions =
                url.parse::<PgConnectOptions>().unwrap().database(&name);
            let pool = PgPoolOptions::new()
                .max_connections(4)
                .connect_with(options)
                .await
                .expect("connect to the test database");
            crate::daemon::migrations::MIGRATOR
                .run(&pool)
                .await
                .expect("apply every migration");
            Some(Self { server, name, pool })
        }

        async fn remove(self) {
            self.pool.close().await;
            sqlx::query(&format!("DROP DATABASE {} WITH (FORCE)", self.name))
                .execute(&self.server)
                .await
                .expect("drop the test database");
        }
    }

    async fn store_global(pool: &PgPool, version: &str, created_at: &str) -> Uuid {
        let yaml = format!(
            r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: listed-twice
  version: "{version}"
spec:
  initial_state: START
  states:
    START:
      kind: Agent
      agent: coder-v1
      input: "{{{{input}}}}"
      transitions:
        - condition: always
          target: END
    END:
      kind: Action
      action: update_blackboard
      args:
        note: done
      transitions: []
"#
        );
        let mut workflow = WorkflowParser::parse_yaml(&yaml).expect("the fixture workflow parses");
        workflow.scope = WorkflowScope::Global;
        workflow.tenant_id = TenantId::system();
        let id = workflow.id.0;
        let domain = serde_json::to_value(&workflow).expect("the workflow serializes");
        let created: DateTime<Utc> = created_at.parse().expect("a timestamp");
        sqlx::query(
            r#"
            INSERT INTO workflows (
                id, tenant_id, name, version, scope, description,
                yaml_source, domain_json, temporal_def_json, status, created_at
            )
            VALUES (
                $1, 'aegis-system', 'listed-twice', $2, 'global', NULL,
                $3, $4, '{}'::jsonb, 'active', $5
            )
            "#,
        )
        .bind(id)
        .bind(version)
        .bind(&yaml)
        .bind(&domain)
        .bind(created)
        .execute(pool)
        .await
        .expect("store one global version");
        id
    }

    #[tokio::test]
    async fn a_builtin_versions_list_returns_each_version_once_for_another_tenant() {
        let Some(db) = TestDb::create().await else {
            return;
        };
        let older = store_global(&db.pool, "2.0.1", "2026-12-01T00:00:00Z").await;
        // One active global name is the stored rule. The older row is archived
        // the way a later deploy leaves it, and the versions list still shows it.
        sqlx::query("UPDATE workflows SET status = 'archived' WHERE id = $1")
            .bind(older)
            .execute(&db.pool)
            .await
            .expect("archive the older global version");
        let newer = store_global(&db.pool, "2.0.2", "2026-12-02T00:00:00Z").await;

        let caller = TenantId::new("t-other").expect("a tenant slug");
        sqlx::query(
            "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
             VALUES ($1, $1, 'zaru-consumer', $1)",
        )
        .bind(caller.as_str())
        .execute(&db.pool)
        .await
        .expect("insert the calling tenant");

        let repo = PostgresWorkflowRepository::new_with_pool(db.pool.clone());
        let rows = workflow_versions_for_tenant(&repo, &caller, "listed-twice")
            .await
            .expect("list the versions");
        let times = |id: Uuid| rows.iter().filter(|row| row.id.0 == id).count();
        assert_eq!(
            times(older),
            1,
            "version 2.0.1 is listed {} times",
            times(older)
        );
        assert_eq!(
            times(newer),
            1,
            "version 2.0.2 is listed {} times",
            times(newer)
        );
        db.remove().await;
    }
}

/// AEGIS ADR-173 D6: the versions of a name leave an inline spec's version
/// out unless `include_ephemeral` asks for it, and its row is marked.
#[cfg(test)]
mod inline_versions_shown_when_asked {
    use super::{marked, workflow_versions_shown, ListWorkflowsQuery, WorkflowRepository};

    use aegis_orchestrator_core::domain::repository::EphemeralWorkflowVersion;
    use aegis_orchestrator_core::domain::tenant::TenantId;
    use aegis_orchestrator_core::infrastructure::repositories::InMemoryWorkflowRepository;
    use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;
    use serde_json::json;

    const NAME: &str = "repos/site/ci";
    const SPEC: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: ci
  version: "1.0.0"
spec:
  initial_state: START
  states:
    START:
      kind: Agent
      agent: coder-v1
      input: "{{input}}"
      transitions: []
"#;

    #[tokio::test]
    async fn a_names_versions_show_an_inline_specs_version_only_when_asked() {
        let repo = InMemoryWorkflowRepository::new();
        let tenant = TenantId::consumer();
        let mut workflow = WorkflowParser::parse_yaml(SPEC).expect("the fixture workflow parses");
        workflow.metadata.name = NAME.to_string();
        repo.save_ephemeral_for_tenant(
            &tenant,
            &EphemeralWorkflowVersion {
                workflow,
                source: SPEC.to_string(),
                content_sha256: "0f1e".to_string(),
                registered_by: "person-1".to_string(),
            },
        )
        .await
        .expect("store the version");

        let left_out = workflow_versions_shown(&repo, &tenant, NAME, false)
            .await
            .expect("list the versions");
        assert!(left_out.is_empty());
        let shown = workflow_versions_shown(&repo, &tenant, NAME, true)
            .await
            .expect("list the versions");
        assert_eq!(shown.len(), 1);
        assert!(shown[0].1, "the row says that it is ephemeral");
    }

    #[test]
    fn only_an_ephemeral_row_is_marked() {
        assert_eq!(
            marked(json!({"name": NAME}), true),
            json!({"name": NAME, "ephemeral": true})
        );
        assert_eq!(marked(json!({"name": NAME}), false), json!({"name": NAME}));
    }

    #[test]
    fn the_list_query_takes_include_ephemeral() {
        let asked: ListWorkflowsQuery =
            serde_json::from_value(json!({"include_ephemeral": true})).expect("a query");
        assert!(asked.include_ephemeral);
        assert!(!ListWorkflowsQuery::default().include_ephemeral);
    }
}

/// `POST /v1/workflows/temporal/execute` and the legacy
/// `POST /v1/workflows/{name}/run` driven over HTTP through
/// [`workflow_run_router`], beneath the daemon's authentication stack and
/// with no `AppState`: a run an exhausted window refuses is answered 429
/// with its limit at the route (AEGIS ADR-072 §9; aegis-architecture
/// ITEM-83).
#[cfg(test)]
mod workflow_run_route_tests {
    use super::*;
    use crate::daemon::handlers::test_support::{
        consumer, identity_provider, send_with_headers, serve,
    };
    use aegis_orchestrator_core::application::start_workflow_execution::StartedWorkflowExecution;
    use aegis_orchestrator_core::domain::execution::ExecutionError;
    use aegis_orchestrator_core::domain::rate_limit::{
        RateLimitBucket, RateLimitExceeded, RateLimitResourceType, RateLimitScope,
    };

    const TOKEN: &str = "Wr4-workflow-run-token";
    const SUB: &str = "5d0f6c1e-8a43-4f0b-9c2e-7b1a3e9d4c55";

    /// A tenant whose per-minute workflow window is exhausted: every start
    /// is refused with the typed refusal the use case returns.
    struct Exhausted;

    #[async_trait::async_trait]
    impl StartWorkflowExecutionUseCase for Exhausted {
        async fn start_execution_for_tenant(
            &self,
            tenant_id: &TenantId,
            _request: StartWorkflowExecutionRequest,
            _identity: Option<&UserIdentity>,
        ) -> anyhow::Result<StartedWorkflowExecution> {
            Err(RateLimitExceeded {
                resource_type: RateLimitResourceType::WorkflowExecution,
                scope: RateLimitScope::Tenant {
                    tenant_id: tenant_id.clone(),
                },
                bucket: Some(RateLimitBucket::PerMinute),
                limit: 10,
                remaining: 0,
                retry_after_seconds: 42,
            }
            .into())
        }
    }

    async fn serve_runs() -> String {
        serve(
            workflow_run_router(WorkflowRunState {
                start_workflow_execution: Arc::new(Exhausted),
            }),
            Some(identity_provider(&[(TOKEN, consumer(SUB), "workflow:run")])),
            None,
        )
        .await
    }

    /// The 429 the route answered, with `Retry-After`, the three
    /// `X-RateLimit-*` headers and the body naming the resource, the window
    /// and the retry time.
    fn assert_rate_limited(
        status: u16,
        headers: &reqwest::header::HeaderMap,
        body: &serde_json::Value,
    ) {
        assert_eq!(
            status, 429,
            "a rate-limited run was answered {status}: {body}"
        );
        assert_eq!(headers["retry-after"], "42", "{headers:?}");
        assert_eq!(headers["x-ratelimit-limit"], "10", "{headers:?}");
        assert_eq!(headers["x-ratelimit-remaining"], "0", "{headers:?}");
        assert!(
            headers.contains_key("x-ratelimit-reset"),
            "no x-ratelimit-reset: {headers:?}"
        );
        assert_eq!(
            (
                &body["resource"],
                &body["window"],
                &body["retry_after_seconds"]
            ),
            (
                &serde_json::json!("workflow_execution"),
                &serde_json::json!("per_minute"),
                &serde_json::json!(42)
            ),
            "{body}"
        );
    }

    #[tokio::test]
    async fn a_rate_limited_workflow_execute_is_answered_429_at_the_route() {
        let base = serve_runs().await;
        let (status, headers, body) = send_with_headers(
            &base,
            &reqwest::Method::POST,
            "/v1/workflows/temporal/execute",
            &Some(serde_json::json!({"workflow_id": "outreach", "input": {}})),
            Some(TOKEN),
        )
        .await;
        assert_rate_limited(status, &headers, &body);
    }

    #[tokio::test]
    async fn a_rate_limited_legacy_workflow_run_is_answered_429_at_the_route() {
        let base = serve_runs().await;
        let (status, headers, body) = send_with_headers(
            &base,
            &reqwest::Method::POST,
            "/v1/workflows/outreach/run",
            &Some(serde_json::json!({"input": {}})),
            Some(TOKEN),
        )
        .await;
        assert_rate_limited(status, &headers, &body);
    }

    const BRANCH_UNMET: &str = "Input validation failed: \"branch\" is a required property";

    /// A workflow whose `input_schema` requires `branch`: a start whose input
    /// lacks it is refused with the typed refusal the use case returns
    /// (AEGIS ADR-092 D7). Any other start fails for want of an engine.
    struct RequiresBranch;

    #[async_trait::async_trait]
    impl StartWorkflowExecutionUseCase for RequiresBranch {
        async fn start_execution_for_tenant(
            &self,
            _tenant_id: &TenantId,
            request: StartWorkflowExecutionRequest,
            _identity: Option<&UserIdentity>,
        ) -> anyhow::Result<StartedWorkflowExecution> {
            if request.input.get("branch").is_none() {
                return Err(ExecutionError::InvalidExecutionInput(BRANCH_UNMET.into()).into());
            }
            anyhow::bail!("no engine in this test")
        }
    }

    async fn serve_runs_requiring_branch() -> String {
        serve(
            workflow_run_router(WorkflowRunState {
                start_workflow_execution: Arc::new(RequiresBranch),
            }),
            Some(identity_provider(&[(TOKEN, consumer(SUB), "workflow:run")])),
            None,
        )
        .await
    }

    /// The 422 the route answered, with the validation's sentence.
    fn assert_input_refused(status: u16, body: &serde_json::Value) {
        assert_eq!(
            status, 422,
            "a run whose input the schema refuses was answered {status}: {body}"
        );
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|told| told.contains(BRANCH_UNMET)),
            "{body}"
        );
    }

    #[tokio::test]
    async fn a_workflow_execute_missing_a_required_input_is_answered_422_at_the_route() {
        let base = serve_runs_requiring_branch().await;
        let (status, _, body) = send_with_headers(
            &base,
            &reqwest::Method::POST,
            "/v1/workflows/temporal/execute",
            &Some(serde_json::json!({"workflow_id": "outreach", "input": {}})),
            Some(TOKEN),
        )
        .await;
        assert_input_refused(status, &body);
        // Any other failure to start stays the route's 400.
        let (status, _, body) = send_with_headers(
            &base,
            &reqwest::Method::POST,
            "/v1/workflows/temporal/execute",
            &Some(serde_json::json!({"workflow_id": "outreach", "input": {"branch": "main"}})),
            Some(TOKEN),
        )
        .await;
        assert_eq!(status, 400, "{body}");
    }

    #[tokio::test]
    async fn a_legacy_workflow_run_missing_a_required_input_is_answered_422_at_the_route() {
        let base = serve_runs_requiring_branch().await;
        let (status, _, body) = send_with_headers(
            &base,
            &reqwest::Method::POST,
            "/v1/workflows/outreach/run",
            &Some(serde_json::json!({"input": {}})),
            Some(TOKEN),
        )
        .await;
        assert_input_refused(status, &body);
    }
}

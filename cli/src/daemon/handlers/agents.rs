// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Agent lifecycle handlers: deploy, execute, list, get, delete, lookup, stream.

use std::sync::Arc;

use axum::extract::{Extension, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, Sse};
use axum::response::IntoResponse;
use axum::Json;
use futures::StreamExt;
use uuid::Uuid;

use aegis_orchestrator_core::application::agent::AgentLifecycleService;
use aegis_orchestrator_core::application::execution::ExecutionService;
use aegis_orchestrator_core::application::scope_requester::ScopeChangeRequester;
use aegis_orchestrator_core::domain::agent::{AgentId, AgentScope};
use aegis_orchestrator_core::domain::execution::ExecutionInput;
use aegis_orchestrator_core::domain::iam::{IdentityKind, UserIdentity};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::presentation::keycloak_auth::ScopeGuard;

use crate::daemon::handlers::{
    is_operator, tenant_id_from_identity, tenant_id_from_request, TENANT_DELEGATION_HEADER,
};
use crate::daemon::state::AppState;

#[derive(serde::Deserialize, Default)]
pub(crate) struct DeployAgentQuery {
    /// Set to `true` to overwrite an existing agent that has the same name and version.
    #[serde(default)]
    force: bool,
    /// Optional scope override (user, tenant, global). Default: tenant.
    scope: Option<String>,
}

#[derive(serde::Deserialize)]
pub(crate) struct ExecuteRequest {
    input: serde_json::Value,
    #[serde(default)]
    intent: Option<String>,
    #[serde(default)]
    context_overrides: Option<serde_json::Value>,
    /// Structured attachments (ADR-113). Carried into `ExecutionInput.attachments`
    /// verbatim so the dispatch path matches the SEAL JSON-RPC invoke shape.
    #[serde(default)]
    attachments: Vec<aegis_orchestrator_core::domain::execution::AttachmentRef>,
    /// The caller's choice of a credential binding per remote tool server,
    /// `{"<server>": "<binding id>" | null}` (Zaru ADR-0055 D14), carried
    /// unchanged into the execution input's reserved key `contexts`.
    #[serde(default)]
    contexts: Option<serde_json::Value>,
    /// The run's repositories, `[{"binding_id": "<git repository binding
    /// id>", "branch": "<work branch>"?}]` (AEGIS ADR-136 G3), carried
    /// unchanged into the execution input's reserved key `repositories`; the
    /// start refuses any other shape.
    #[serde(default)]
    repositories: Option<serde_json::Value>,
    /// The person's profile the run carries, one profile id (AEGIS ADR-140
    /// D6), carried unchanged into the reserved key `profile`; the start
    /// reads it as the person's, and `contexts` beside it may name only
    /// some of its connections.
    #[serde(default)]
    profile: Option<serde_json::Value>,
}

/// The execution input the execute route builds: the caller's input, its
/// overrides and the tenant, with `contexts`, `repositories` and `profile`
/// carried unchanged into their reserved keys.
fn execute_input_value(
    input: serde_json::Value,
    context_overrides: Option<serde_json::Value>,
    tenant_id: &TenantId,
    contexts: Option<serde_json::Value>,
    repositories: Option<serde_json::Value>,
    profile: Option<serde_json::Value>,
) -> serde_json::Value {
    let mut value = serde_json::json!({
        "input": input,
        "context_overrides": context_overrides,
        "tenant_id": tenant_id.to_string(),
    });
    if let Some(map) = value.as_object_mut() {
        if let Some(contexts) = contexts {
            map.insert(
                aegis_orchestrator_core::domain::execution::CONTEXTS_INPUT_KEY.to_string(),
                contexts,
            );
        }
        if let Some(repositories) = repositories {
            map.insert(
                aegis_orchestrator_core::domain::git_repo::REPOSITORIES_INPUT_KEY.to_string(),
                repositories,
            );
        }
        if let Some(profile) = profile {
            map.insert(
                aegis_orchestrator_core::domain::execution::PROFILE_INPUT_KEY.to_string(),
                profile,
            );
        }
    }
    value
}

#[derive(serde::Deserialize, Default)]
pub(crate) struct ExecuteAgentQuery {
    version: Option<String>,
}

/// A manifest sent as JSON, refusing the retired `spec.schedule` (AEGIS
/// ADR-139 N12) rather than dropping it unread; anything else deserializes
/// as the typed body did.
fn manifest_refusing_spec_schedule(
    raw: serde_json::Value,
) -> Result<aegis_orchestrator_sdk::AgentManifest, (StatusCode, Json<serde_json::Value>)> {
    if raw.get("spec").and_then(|s| s.get("schedule")).is_some() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": aegis_orchestrator_core::domain::schedule::SPEC_SCHEDULE_REFUSAL
            })),
        ));
    }
    serde_json::from_value(raw).map_err(|e| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({
                "error": format!("Failed to deserialize the JSON body into the target type: {e}")
            })),
        )
    })
}

pub(crate) async fn deploy_agent_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<DeployAgentQuery>,
    Json(raw): Json<serde_json::Value>,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("agent:deploy")?;
    let manifest = manifest_refusing_spec_schedule(raw)?;
    // An agent's model is a language model, never an image generation alias
    // of the node (AEGIS ADR-143 I1).
    aegis_orchestrator_core::infrastructure::agent_manifest_parser::AgentManifestParser::refuse_image_model(
        &manifest,
        &state.llm_registry.image_generation_aliases(),
    )
    .map_err(|refusal| {
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": refusal.to_string()})),
        )
    })?;
    let delegation = headers
        .get(TENANT_DELEGATION_HEADER)
        .and_then(|v| v.to_str().ok());
    let tenant_id = tenant_id_from_request(identity.as_ref().map(|e| &e.0), delegation);

    let agent_scope = match query.scope.as_deref() {
        Some("global") => AgentScope::Global,
        _ => AgentScope::Tenant,
    };

    super::refuse_definition_profile(
        &state,
        &tenant_id,
        identity.as_ref().map(|e| &e.0),
        manifest.spec.profile,
        matches!(agent_scope, AgentScope::Global),
    )
    .await?;

    let effective_tenant_id = if matches!(agent_scope, AgentScope::Global) {
        TenantId::system()
    } else {
        tenant_id
    };

    match state
        .agent_service
        .deploy_agent_for_tenant(
            &effective_tenant_id,
            manifest,
            query.force,
            agent_scope,
            identity.as_ref().map(|e| &e.0),
        )
        .await
    {
        Ok(id) => Ok((StatusCode::OK, Json(serde_json::json!({"agent_id": id.0})))),
        Err(e) => Ok((
            agent_write_refusal_status(&e),
            Json(serde_json::json!({"error": e.to_string()})),
        )),
    }
}

/// The status an agent create or update answers when the lifecycle refuses
/// it: 400 for a bound under two whole tries (AEGIS ADR-141, Update of
/// 2026-10-21, clause 12), whose `error` is the refusal's sentence; 500
/// otherwise.
fn agent_write_refusal_status(error: &anyhow::Error) -> StatusCode {
    if error
        .downcast_ref::<aegis_orchestrator_core::domain::supervisor::TwoTriesRefusal>()
        .is_some()
    {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    }
}

pub(crate) async fn execute_agent_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    headers: HeaderMap,
    Path(agent_id): Path<Uuid>,
    Query(query): Query<ExecuteAgentQuery>,
    Json(request): Json<ExecuteRequest>,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("agent:execute")?;
    let delegation = headers
        .get(TENANT_DELEGATION_HEADER)
        .and_then(|v| v.to_str().ok());
    let tenant_id = tenant_id_from_request(identity.as_ref().map(|e| &e.0), delegation);

    // If a version query parameter is provided, verify the agent's manifest version matches
    if let Some(ref requested_version) = query.version {
        match state
            .agent_service
            .get_agent_for_tenant(&tenant_id, AgentId(agent_id))
            .await
        {
            Ok(agent) => {
                if agent.manifest.metadata.version != *requested_version {
                    return Ok((
                        StatusCode::CONFLICT,
                        Json(serde_json::json!({
                            "error": format!(
                                "Version mismatch: requested '{}' but agent has '{}'",
                                requested_version, agent.manifest.metadata.version
                            )
                        })),
                    ));
                }
            }
            Err(e) => {
                return Ok((
                    StatusCode::NOT_FOUND,
                    Json(serde_json::json!({"error": e.to_string()})),
                ));
            }
        }
    }

    super::refuse_contexts_outside_profile(
        &state,
        &tenant_id,
        identity.as_ref().map(|e| &e.0),
        request.profile.as_ref(),
        request.contexts.as_ref(),
    )
    .await?;

    let input = ExecutionInput {
        intent: request.intent,
        input: execute_input_value(
            request.input,
            request.context_overrides,
            &tenant_id,
            request.contexts,
            request.repositories,
            request.profile,
        ),
        workspace_volume_id: None,
        workspace_volume_mount_path: None,
        workspace_remote_path: None,
        workflow_execution_id: None,
        attachments: request.attachments,
    };

    // ADR-083: derive security context from authenticated identity
    let security_context_name = identity
        .as_ref()
        .map(|ext| ext.0.to_security_context_name())
        .unwrap_or_else(|| "aegis-system-operator".to_string());

    match state
        .execution_service
        .start_execution(
            AgentId(agent_id),
            input,
            security_context_name,
            identity.as_ref().map(|ext| &ext.0),
        )
        .await
    {
        Ok(id) => Ok((
            StatusCode::OK,
            Json(serde_json::json!({"execution_id": id.0})),
        )),
        Err(e) => {
            let (status, body) = execute_start_failure(&e);
            Ok((status, Json(body)))
        }
    }
}

/// The answer of `POST /v1/agents/{agent_id}/execute` when the execution did
/// not start.
fn execute_start_failure(e: &anyhow::Error) -> (StatusCode, serde_json::Value) {
    use aegis_orchestrator_core::domain::execution::ExecutionError;
    // AEGIS ADR-005 O6: an agent O4 or O5 refuses is refused at start, 422.
    if let Some(refused @ ExecutionError::Refused(_)) = e.downcast_ref::<ExecutionError>() {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            serde_json::json!({"error": refused.to_string()}),
        );
    }
    // AEGIS ADR-148, A10: a run naming an archived version is refused 409
    // with the name's active version.
    if let Some(archived) =
        e.downcast_ref::<aegis_orchestrator_core::domain::repository::ArchivedTarget>()
    {
        return (
            StatusCode::CONFLICT,
            serde_json::json!({
                "error": archived.to_string(),
                "active_version": archived.active_version,
            }),
        );
    }
    let error_str = e.to_string();
    let status = if error_str.contains("InvalidExecutionInput") {
        StatusCode::UNPROCESSABLE_ENTITY
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    };
    (status, serde_json::json!({"error": error_str}))
}

pub(crate) async fn stream_agent_events_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    Path(agent_id): Path<Uuid>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    if let Err(e) = scope_guard.require("agent:logs") {
        return e.into_response();
    }
    let follow = params.get("follow").map(|v| v != "false").unwrap_or(false);
    let verbose = params.get("verbose").map(|v| v == "true").unwrap_or(false);
    let aid = aegis_orchestrator_core::domain::agent::AgentId(agent_id);
    let tenant_id = tenant_id_from_identity(identity.as_ref().map(|identity| &identity.0));
    let activity_service = state.correlated_activity_stream_service.clone();

    let stream = async_stream::stream! {
        if follow {
            let mut activity_stream = activity_service.stream_agent_activity(aid, &tenant_id, verbose).await?;
            while let Some(activity) = activity_stream.next().await {
                let payload = serde_json::to_string(&activity?)?;
                yield Ok::<_, anyhow::Error>(Event::default().data(payload));
            }
        } else {
            for activity in activity_service.agent_history(aid, &tenant_id, verbose).await? {
                let payload = serde_json::to_string(&activity)?;
                yield Ok::<_, anyhow::Error>(Event::default().data(payload));
            }
        }
    };

    Sse::new(stream)
        .keep_alive(axum::response::sse::KeepAlive::default())
        .into_response()
}

#[derive(serde::Deserialize, Default)]
pub(crate) struct ListAgentsQuery {
    scope: Option<String>,
    #[serde(default)]
    visible: Option<bool>,
    /// `active` (the default: every row not archived), `archived` or `all`
    /// (AEGIS ADR-148).
    status: Option<String>,
}

pub(crate) async fn list_agents_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<ListAgentsQuery>,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("agent:list")?;
    let delegation = headers
        .get(TENANT_DELEGATION_HEADER)
        .and_then(|v| v.to_str().ok());
    let identity_ref = identity.as_ref().map(|e| &e.0);
    let tenant_id = tenant_id_from_request(identity_ref, delegation);

    // Operator cross-tenant aggregation (ADR-097): when the caller is an
    // operator and no explicit `?scope=global` filter is supplied, return
    // every agent across every tenant — each carries its own `tenant_id`
    // in the projection below. Future `?tenant=<slug>` pivot composes
    // cleanly onto the tenant-scoped branch.
    use aegis_orchestrator_core::domain::repository::{
        AgentListing, StatusFilter, STATUS_FILTER_REFUSAL,
    };
    let filter = match StatusFilter::parse(query.status.as_deref()) {
        Ok(filter) => filter,
        Err(_) => {
            return Ok((
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": STATUS_FILTER_REFUSAL})),
            ))
        }
    };
    let system_tenant = TenantId::system();
    let listing = if is_operator(identity_ref) && query.scope.as_deref() != Some("global") {
        AgentListing::All
    } else if query.scope.as_deref() == Some("global") {
        AgentListing::Tenant(&system_tenant)
    } else if query.visible.unwrap_or(true) {
        AgentListing::Visible(&tenant_id)
    } else {
        AgentListing::Tenant(&tenant_id)
    };
    let list_result = state
        .agent_service
        .list_agents_by_status(listing, filter)
        .await;

    match list_result {
        Ok(agents) => {
            let counts: Vec<i64> = {
                let futs: Vec<_> = agents
                    .iter()
                    .map(|agent| {
                        let repo = state.execution_repo.clone();
                        let service = state.agent_service.clone();
                        let tid = agent.tenant_id.clone();
                        let aid = agent.id;
                        let name = agent.name.clone();
                        async move {
                            // A name's executions across its versions (AEGIS ADR-148).
                            let mut ids: Vec<AgentId> = service
                                .list_agent_versions_by_name(&tid, &name)
                                .await
                                .map(|rows| rows.into_iter().map(|a| a.id).collect())
                                .unwrap_or_default();
                            if !ids.contains(&aid) {
                                ids.push(aid);
                            }
                            let mut total = 0;
                            for id in ids {
                                total +=
                                    repo.count_by_agent_for_tenant(&tid, id).await.unwrap_or(0);
                            }
                            total
                        }
                    })
                    .collect();
                futures::future::join_all(futs).await
            };
            let json_agents: Vec<serde_json::Value> = agents
                .iter()
                .enumerate()
                .map(|(idx, agent)| {
                    let mut entry = serde_json::json!({
                        "id": agent.id.0,
                        "name": agent.manifest.metadata.name,
                        "version": agent.manifest.metadata.version,
                        "description": agent.manifest.metadata.description.clone().unwrap_or_default(),
                        "status": format!("{:?}", agent.status).to_lowercase(),
                        "labels": agent.manifest.metadata.labels,
                        "scope": agent.scope.to_string(),
                        "created_at": agent.created_at.to_rfc3339(),
                        "updated_at": agent.updated_at.to_rfc3339(),
                        "tenant_id": agent.tenant_id.as_str(),
                        "execution_count": counts[idx],
                    });
                    if let Some(schema) = &agent.manifest.spec.input_schema {
                        entry["input_schema"] = serde_json::json!(schema);
                    }
                    entry
                })
                .collect();
            Ok((StatusCode::OK, Json(serde_json::json!(json_agents))))
        }
        // Audit 002 §4.37.6 — surface backend failures as 500, not 200 with
        // an `{"error":...}` body. Returning 200 makes every client treat
        // database/repository errors as a successful (empty) response.
        Err(e) => Ok((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e.to_string()})),
        )),
    }
}

pub(crate) async fn delete_agent_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    headers: HeaderMap,
    Path(agent_id): Path<Uuid>,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("agent:delete")?;
    let delegation = headers
        .get(TENANT_DELEGATION_HEADER)
        .and_then(|v| v.to_str().ok());
    let tenant_id = tenant_id_from_request(identity.as_ref().map(|e| &e.0), delegation);

    // Check scope authorization before deleting
    let aid = AgentId(agent_id);
    match state
        .agent_service
        .get_agent_for_tenant(&tenant_id, aid)
        .await
    {
        Ok(agent) => {
            let roles = build_roles(&identity);
            let authorized = agent_admin_authorized(&agent.scope, &roles);

            if !authorized {
                // Audit 002 §4.37.7 — for Global-scope agents, an unauthorised
                // tenant user cannot prove the agent exists by probing the
                // delete endpoint. Returning 403 leaks the existence of the
                // Global agent (the only branch that returns 404 is "agent
                // not visible to this tenant"). Collapse the unauthorised
                // case into the same 404 the lookup path returns so an
                // attacker cannot distinguish "exists but I can't touch it"
                // from "doesn't exist".
                tracing::warn!(
                    agent_id = %agent_id,
                    scope = ?agent.scope,
                    "rejected delete on Global agent without operator/admin role; surfacing as 404"
                );
                return Ok((
                    StatusCode::NOT_FOUND,
                    Json(serde_json::json!({"error": "Agent not found"})),
                ));
            }

            match state
                .agent_service
                .delete_agent_for_tenant(&tenant_id, aid)
                .await
            {
                Ok(_) => Ok((StatusCode::OK, Json(serde_json::json!({"success": true})))),
                Err(e) => Ok((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"error": e.to_string()})),
                )),
            }
        }
        Err(_) => Ok((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "Agent not found"})),
        )),
    }
}

/// Audit 002 §4.37.7 — decide whether `roles` are sufficient to administer an
/// agent of the given `scope`. Pure function so the policy can be unit-tested
/// without spinning up the full handler. A `Tenant`-scoped agent is always
/// administrable by the caller (tenant isolation already enforced upstream by
/// `get_agent_for_tenant`); a `Global` agent requires `aegis:operator` or
/// `aegis:admin`.
fn agent_admin_authorized(scope: &AgentScope, roles: &[String]) -> bool {
    match scope {
        AgentScope::Global => roles
            .iter()
            .any(|r| r == "aegis:operator" || r == "aegis:admin"),
        AgentScope::Tenant => true,
    }
}

/// Build the list of roles asserted by the request's authenticated identity.
///
/// SECURITY (audit 4.36, BC-13): when identity is absent — i.e. a route was
/// reached without identity middleware attaching a `UserIdentity` — this
/// function MUST return an empty role set. Any caller that gates an
/// operator-tier action must therefore fail closed against the empty set.
/// Defaulting to `aegis:operator` (the prior behavior) silently grants
/// operator privileges to any misconfigured route and is a privilege-
/// escalation surface.
fn build_roles(identity: &Option<Extension<UserIdentity>>) -> Vec<String> {
    let Some(ext) = identity.as_ref() else {
        // Fail closed. The absence of an identity extension is a
        // configuration anomaly worth surfacing in logs, but it MUST NOT
        // grant any roles.
        tracing::warn!(
            "build_roles called without identity extension; returning empty role set \
             (route is missing identity middleware or token validation failed silently)"
        );
        return Vec::new();
    };
    match &ext.0.identity_kind {
        IdentityKind::Operator { aegis_role } => vec![aegis_role.as_claim_str().to_string()],
        IdentityKind::ServiceAccount { .. } => vec!["aegis:operator".to_string()],
        IdentityKind::TenantUser { .. } => vec!["tenant:admin".to_string()],
        IdentityKind::ConsumerUser { .. } => vec!["user".to_string()],
    }
}

pub(crate) async fn get_agent_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("agent:read")?;
    let delegation = headers
        .get(TENANT_DELEGATION_HEADER)
        .and_then(|v| v.to_str().ok());
    let identity_ref = identity.as_ref().map(|e| &e.0);
    let tenant_id = tenant_id_from_request(identity_ref, delegation);
    let agent_result = if is_operator(identity_ref) {
        // Operator cross-tenant fetch (ADR-097). Returns the agent regardless
        // of which tenant owns it; projection includes `tenant_id`.
        match state.agent_service.find_by_id_unscoped(AgentId(id)).await {
            Ok(Some(a)) => Ok(a),
            Ok(None) => Err(anyhow::anyhow!("Agent not found")),
            Err(e) => Err(e),
        }
    } else {
        state
            .agent_service
            .get_agent_visible(&tenant_id, AgentId(id))
            .await
    };
    match agent_result {
        Ok(agent) => {
            let manifest_yaml = serde_yaml::to_string(&agent.manifest).unwrap_or_default();
            let mut response = serde_json::json!({
                "id": agent.id.0,
                "name": agent.manifest.metadata.name,
                "version": agent.manifest.metadata.version,
                "description": agent.manifest.metadata.description.clone().unwrap_or_default(),
                "status": format!("{:?}", agent.status).to_lowercase(),
                "labels": agent.manifest.metadata.labels,
                "scope": agent.scope.to_string(),
                "created_at": agent.created_at.to_rfc3339(),
                "updated_at": agent.updated_at.to_rfc3339(),
                "tenant_id": agent.tenant_id.as_str(),
                "manifest": serde_json::to_value(&agent.manifest).unwrap_or_default(),
                "manifest_yaml": manifest_yaml,
            });
            if let Some(schema) = &agent.manifest.spec.input_schema {
                response["input_schema"] = serde_json::json!(schema);
            }
            Ok((StatusCode::OK, Json(response)))
        }
        // Audit 002 §4.37.6 — return 404 (not-found / not-visible folds into
        // the same opaque code per the visibility-isolation contract) so the
        // client sees a real HTTP error code rather than a 200 with an error
        // body.
        Err(e) => {
            tracing::debug!(error = %e, agent_id = %id, "get_agent failed");
            Ok((
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "Agent not found"})),
            ))
        }
    }
}

pub(crate) async fn list_agent_versions_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    headers: HeaderMap,
    Path(agent_id): Path<Uuid>,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("agent:read")?;
    let delegation = headers
        .get(TENANT_DELEGATION_HEADER)
        .and_then(|v| v.to_str().ok());
    let tenant_id = tenant_id_from_request(identity.as_ref().map(|e| &e.0), delegation);
    match state
        .agent_service
        .list_versions_for_tenant(&tenant_id, AgentId(agent_id))
        .await
    {
        Ok(versions) => Ok((
            StatusCode::OK,
            Json(serde_json::to_value(versions).unwrap_or_default()),
        )),
        // Audit 002 §4.37.6 — return 500 on backend errors instead of 200.
        Err(e) => Ok((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e.to_string()})),
        )),
    }
}

/// POST /v1/agents/:id_or_name/status - Archive or unarchive an agent
/// version of the caller's tenant (AEGIS ADR-148). A built-in is refused
/// 403: its status is set by its deploy. A name with several versions and no
/// `version` is refused 409.
pub(crate) async fn set_agent_status_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    headers: HeaderMap,
    Path(id_or_name): Path<String>,
    Json(body): Json<crate::daemon::handlers::workflows::SetStatusBody>,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("agent:deploy")?;
    use aegis_orchestrator_core::domain::agent::AgentStatus;
    use aegis_orchestrator_core::domain::repository::{StatusChange, BUILTIN_STATUS_REFUSAL};

    let status = match body.status.trim() {
        "active" => AgentStatus::Active,
        "archived" => AgentStatus::Archived,
        _ => {
            return Ok((
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "status must be one of: active, archived"})),
            ))
        }
    };
    let delegation = headers
        .get(TENANT_DELEGATION_HEADER)
        .and_then(|v| v.to_str().ok());
    let tenant_id = tenant_id_from_request(identity.as_ref().map(|e| &e.0), delegation);
    match state
        .agent_service
        .change_agent_status(&tenant_id, &id_or_name, body.version.as_deref(), status)
        .await
    {
        Ok(StatusChange::Changed(agent)) => Ok((
            StatusCode::OK,
            Json(serde_json::json!({
                "id": agent.id.0,
                "name": agent.name,
                "version": agent.manifest.metadata.version,
                "status": format!("{:?}", agent.status).to_lowercase(),
            })),
        )),
        Ok(StatusChange::NotFound) => Ok((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": format!("agent '{id_or_name}' not found")})),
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

pub(crate) async fn lookup_agent_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("agent:read")?;
    let delegation = headers
        .get(TENANT_DELEGATION_HEADER)
        .and_then(|v| v.to_str().ok());
    let tenant_id = tenant_id_from_request(identity.as_ref().map(|e| &e.0), delegation);
    match state
        .agent_service
        .lookup_agent_visible_for_tenant(&tenant_id, &name)
        .await
    {
        Ok(Some(id)) => Ok((StatusCode::OK, Json(serde_json::json!({"id": id.0})))),
        Ok(None) => Ok((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "Agent not found"})),
        )),
        Err(e) => Ok((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e.to_string()})),
        )),
    }
}

/// PATCH /v1/agents/:id - Update agent manifest with scope authorization check
pub(crate) async fn update_agent_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    headers: HeaderMap,
    Path(agent_id): Path<Uuid>,
    Json(raw): Json<serde_json::Value>,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("agent:deploy")?;
    let manifest = manifest_refusing_spec_schedule(raw)?;
    // An agent's model is a language model, never an image generation alias
    // of the node (AEGIS ADR-143 I1).
    aegis_orchestrator_core::infrastructure::agent_manifest_parser::AgentManifestParser::refuse_image_model(
        &manifest,
        &state.llm_registry.image_generation_aliases(),
    )
    .map_err(|refusal| {
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": refusal.to_string()})),
        )
    })?;
    let delegation = headers
        .get(TENANT_DELEGATION_HEADER)
        .and_then(|v| v.to_str().ok());
    let tenant_id = tenant_id_from_request(identity.as_ref().map(|e| &e.0), delegation);
    let aid = AgentId(agent_id);

    // Load agent to check scope authorization
    match state
        .agent_service
        .get_agent_for_tenant(&tenant_id, aid)
        .await
    {
        Ok(agent) => {
            let roles = build_roles(&identity);
            let authorized = agent_admin_authorized(&agent.scope, &roles);

            if !authorized {
                // Audit 002 §4.37.7 — same info-leak fix as `delete_agent_handler`.
                // Collapse 403-on-Global to 404 so the existence of a Global
                // agent cannot be probed by an unauthorised tenant.
                tracing::warn!(
                    agent_id = %agent_id,
                    scope = ?agent.scope,
                    "rejected update on Global agent without operator/admin role; surfacing as 404"
                );
                return Ok((
                    StatusCode::NOT_FOUND,
                    Json(serde_json::json!({"error": "Agent not found"})),
                )
                    .into_response());
            }
            if let Err(refusal) = super::refuse_definition_profile(
                &state,
                &tenant_id,
                identity.as_ref().map(|e| &e.0),
                manifest.spec.profile,
                matches!(agent.scope, AgentScope::Global),
            )
            .await
            {
                return Ok(refusal.into_response());
            }

            match state
                .agent_service
                .update_agent_for_tenant(&tenant_id, aid, manifest)
                .await
            {
                Ok(_) => Ok(
                    (StatusCode::OK, Json(serde_json::json!({"success": true}))).into_response()
                ),
                Err(e) => Ok((
                    agent_write_refusal_status(&e),
                    Json(serde_json::json!({"error": e.to_string()})),
                )
                    .into_response()),
            }
        }
        Err(_) => Ok((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "Agent not found"})),
        )
            .into_response()),
    }
}

/// POST /v1/agents/:id/scope - Change agent scope (promote/demote)
pub(crate) async fn update_agent_scope_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    headers: HeaderMap,
    Path(agent_id): Path<Uuid>,
    Json(body): Json<serde_json::Value>,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("agent:deploy")?;
    use aegis_orchestrator_core::application::agent_scope::AgentScopeChangeError;

    let delegation = headers
        .get(TENANT_DELEGATION_HEADER)
        .and_then(|v| v.to_str().ok());
    let tenant_id = tenant_id_from_request(identity.as_ref().map(|e| &e.0), delegation);
    let user_id = identity
        .as_ref()
        .map(|ext| ext.0.sub.clone())
        .unwrap_or_default();

    let roles = build_roles(&identity);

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
        "global" => AgentScope::Global,
        "tenant" => AgentScope::Tenant,
        other => {
            return Ok((
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": format!("invalid scope: '{other}'. Valid values: global, tenant")})),
            )
                .into_response());
        }
    };

    let aid = AgentId(agent_id);
    let requester = ScopeChangeRequester {
        user_id,
        roles,
        tenant_id,
    };

    match state
        .agent_scope_service
        .change_scope(aid, target_scope.clone(), &requester)
        .await
    {
        Ok(()) => Ok((
            StatusCode::OK,
            Json(serde_json::json!({
                "success": true,
                "new_scope": target_scope.to_string(),
            })),
        )
            .into_response()),
        Err(AgentScopeChangeError::NotFound) => Ok((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "agent not found"})),
        )
            .into_response()),
        Err(AgentScopeChangeError::Unauthorized { reason }) => Ok((
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error": reason})),
        )
            .into_response()),
        Err(AgentScopeChangeError::InvalidTransition { from, to }) => Ok((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": format!("invalid transition from '{from}' to '{to}': must traverse through Tenant")})),
        )
            .into_response()),
        Err(AgentScopeChangeError::NameCollision { name, .. }) => Ok((
            StatusCode::CONFLICT,
            Json(serde_json::json!({"error": format!("name collision: agent '{name}' already exists at target scope")})),
        )
            .into_response()),
        Err(e) => Ok((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": e.to_string()})),
        )
            .into_response()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aegis_orchestrator_core::domain::iam::AegisRole;

    /// Audit finding 4.36 (BC-13 / BC-1) regression test.
    ///
    /// `build_roles` previously returned `vec!["aegis:operator"]` when the
    /// `Option<Extension<UserIdentity>>` was `None`. That meant any route
    /// that reached this function without identity middleware silently
    /// granted operator privileges. After the fix, missing identity MUST
    /// resolve to the empty role set, and any operator-tier check must
    /// fail closed against it.
    /// AEGIS ADR-139 N12: a manifest deployed or updated as JSON that still
    /// carries `spec.schedule` is refused with its sentence, never dropped
    /// unread; one without it deserializes, its `spec.default_schedule` kept.
    #[test]
    fn a_json_manifest_carrying_spec_schedule_is_refused() {
        let manifest = |extra: serde_json::Value| {
            let mut spec = serde_json::json!({
                "runtime": { "language": "python", "version": "3.11" },
                "task": { "instruction": "Triage the inbox." },
            });
            spec.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            serde_json::json!({
                "apiVersion": "100monkeys.ai/v1",
                "kind": "Agent",
                "metadata": { "name": "mail-triage", "version": "1.0.0" },
                "spec": spec,
            })
        };
        let refused = manifest_refusing_spec_schedule(manifest(serde_json::json!({
            "schedule": { "type": "cron", "cron": "0 * * * *", "timezone": "UTC" }
        })))
        .expect_err("a manifest with spec.schedule deserialized");
        assert_eq!(
            (refused.0, refused.1 .0["error"].clone()),
            (
                StatusCode::BAD_REQUEST,
                serde_json::json!(aegis_orchestrator_core::domain::schedule::SPEC_SCHEDULE_REFUSAL)
            ),
            "the refusal of spec.schedule"
        );
        let kept = manifest_refusing_spec_schedule(manifest(serde_json::json!({
            "default_schedule": { "cron": "0 15 * * 1-5" }
        })))
        .expect("a manifest without spec.schedule deserializes");
        assert_eq!(
            kept.spec.default_schedule.map(|d| d.cron),
            Some("0 15 * * 1-5".to_string())
        );
    }

    #[test]
    fn build_roles_without_identity_returns_empty_role_set_not_operator() {
        let roles = build_roles(&None);
        assert!(
            roles.is_empty(),
            "audit 4.36: missing identity MUST yield empty role set, got {:?}",
            roles
        );
        assert!(
            !roles.iter().any(|r| r == "aegis:operator"),
            "audit 4.36: missing identity MUST NOT grant aegis:operator (privilege escalation)"
        );
    }

    // ─── Audit 002 §4.37.7 — Global-agent existence info-leak ───────────────
    //
    // The previous code returned 403 FORBIDDEN when a tenant user without
    // operator/admin role attempted to delete or update a Global-scope
    // agent. That distinguished "agent exists but you can't touch it" from
    // "agent doesn't exist", letting an attacker enumerate Global agent ids
    // by probing for 403s. The fix collapses unauthorised Global access to
    // 404 NOT_FOUND so the response is indistinguishable from a missing
    // agent. The pure-function `agent_admin_authorized` carries the policy
    // so the regression test pins the decision matrix without spinning up
    // the full HTTP handler.

    #[test]
    fn agent_admin_authorized_global_requires_operator_or_admin() {
        // Tenant user with no operator-tier role MUST NOT be able to admin
        // a Global agent. Caller folds this `false` into a 404 response.
        assert!(!agent_admin_authorized(&AgentScope::Global, &[]));
        assert!(!agent_admin_authorized(
            &AgentScope::Global,
            &["tenant:admin".to_string()]
        ));
        assert!(!agent_admin_authorized(
            &AgentScope::Global,
            &["user".to_string()]
        ));

        // Operator and admin are both allowed.
        assert!(agent_admin_authorized(
            &AgentScope::Global,
            &["aegis:operator".to_string()]
        ));
        assert!(agent_admin_authorized(
            &AgentScope::Global,
            &["aegis:admin".to_string()]
        ));
    }

    #[test]
    fn agent_admin_authorized_tenant_always_passes_after_isolation_check() {
        // Tenant-scope agents are gated by tenant isolation in the
        // repository call; once the agent is loaded for the caller's
        // tenant, no additional role check is needed.
        assert!(agent_admin_authorized(&AgentScope::Tenant, &[]));
        assert!(agent_admin_authorized(
            &AgentScope::Tenant,
            &["user".to_string()]
        ));
    }

    /// AEGIS ADR-005 O6: an execution the start path refuses answers 422 with
    /// the refusal as `error`, the whole sentence.
    #[test]
    fn execute_of_a_refused_agent_answers_422_with_the_refusal() {
        use aegis_orchestrator_core::domain::execution::ExecutionError;
        let sentence = "Agent 'unit-conversion-agent' is refused (tool-requirement/no-volume): it \
                        declares fs.write and no read-write volume, so those tools have nothing \
                        to write to in a run of its own. Declare a read-write volume with \
                        mount_path /workspace; inside a workflow it yields to the workflow's \
                        workspace.";
        let refused: anyhow::Error = ExecutionError::Refused(sentence.to_string()).into();
        let (status, body) = execute_start_failure(&refused);
        assert_eq!(
            (status, body),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                serde_json::json!({ "error": format!("Execution refused: {sentence}") })
            )
        );
    }

    /// AEGIS ADR-136 G3: the execute route keeps the caller's `repositories`
    /// in the execution input's reserved key, beside `contexts`.
    #[test]
    fn execute_route_keeps_repositories_in_the_reserved_key() {
        let repositories = serde_json::json!([
            { "binding_id": "4f6b1c1e-2d3a-4b5c-8d7e-9f0a1b2c3d4e", "branch": "fix/x" }
        ]);
        let request: ExecuteRequest = serde_json::from_value(serde_json::json!({
            "input": "fix the bug",
            "repositories": repositories,
        }))
        .unwrap();
        let input = execute_input_value(
            request.input,
            request.context_overrides,
            &TenantId::consumer(),
            request.contexts,
            request.repositories,
            request.profile,
        );
        assert_eq!(
            input.get("repositories"),
            Some(&repositories),
            "the execute route dropped the caller's repositories"
        );
    }

    /// AEGIS ADR-140 D6: the execute route keeps the caller's `profile` in
    /// the execution input's reserved key, beside `contexts`.
    #[test]
    fn execute_route_keeps_the_profile_in_the_reserved_key() {
        let profile = "2b7e4c1a-9d3f-4e5a-8b6c-7d8e9f0a1b2c";
        let request: ExecuteRequest = serde_json::from_value(serde_json::json!({
            "input": "triage my inbox",
            "profile": profile,
        }))
        .unwrap();
        let input = execute_input_value(
            request.input,
            request.context_overrides,
            &TenantId::consumer(),
            request.contexts,
            request.repositories,
            request.profile,
        );
        assert_eq!(
            input.get("profile"),
            Some(&serde_json::json!(profile)),
            "the execute route dropped the caller's profile"
        );
    }

    /// Confirms the operator path still resolves correctly when identity IS
    /// attached — the fix must only close the empty-identity hole.
    #[test]
    fn build_roles_with_operator_identity_returns_operator_role() {
        let identity = Extension(UserIdentity {
            sub: "op-sub".to_string(),
            realm_slug: "aegis-system".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::Operator {
                aegis_role: AegisRole::Operator,
            },
        });
        let roles = build_roles(&Some(identity));
        assert_eq!(roles, vec!["aegis:operator".to_string()]);
    }
}

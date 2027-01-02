// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Agent lifecycle handlers: deploy, execute, list, get, delete, lookup, stream.

use std::sync::Arc;

use axum::extract::{Extension, FromRef, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, Sse};
use axum::response::IntoResponse;
use axum::Json;
use futures::StreamExt;
use uuid::Uuid;

use aegis_orchestrator_core::application::active_member::acts_in_workspace_now;
use aegis_orchestrator_core::application::agent::AgentLifecycleService;
use aegis_orchestrator_core::application::execution::ExecutionService;
use aegis_orchestrator_core::application::run_access::{who_asks, Asker, RunsShown};
use aegis_orchestrator_core::application::CorrelatedActivityStreamService;
use aegis_orchestrator_core::domain::agent::{AgentId, AgentScope};
use aegis_orchestrator_core::domain::execution::ExecutionInput;
use aegis_orchestrator_core::domain::global_scope::{
    append_after_write, GlobalScopeAction, GlobalScopeAuditRow,
};
use aegis_orchestrator_core::domain::iam::UserIdentity;
use aegis_orchestrator_core::domain::team::{MembershipRepository, TeamRepository};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::presentation::keycloak_auth::ScopeGuard;

use crate::daemon::handlers::executions::{refuse_non_member, MEMBERSHIP_ASKED_EVERY};
use crate::daemon::handlers::{
    is_operator, tenant_for_request, tenant_id_from_request, TENANT_DELEGATION_HEADER,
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
/// ADR-139 N12) and a field `spec.security` does not have (AEGIS ADR-169 D1)
/// rather than dropping them unread; anything else deserializes as the typed
/// body did.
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
    let security = raw
        .get("spec")
        .and_then(|spec| spec.get("security"))
        .and_then(serde_json::Value::as_object);
    let named = security
        .into_iter()
        .flat_map(|fields| fields.keys().map(String::as_str));
    if let Some(refusal) = aegis_orchestrator_core::domain::agent::unknown_security_field(named) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": refusal })),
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

/// The tenant an agent request acts in: the team workspace the tenant
/// middleware admitted for the request (`workspace`, from `X-Tenant-Id`),
/// which it admits only for an active member of the team and refuses for
/// anyone else (ADR-111); otherwise the caller's own tenant, with a service
/// account's `X-Tenant-Id` delegation honoured (ADR-100). Without the team,
/// `aegis agent deploy --workspace <team>` landed in the person's own tenant.
pub(crate) fn agent_request_tenant(
    identity: Option<&UserIdentity>,
    workspace: Option<&TenantId>,
    delegation: Option<&str>,
) -> TenantId {
    match workspace {
        Some(team) if team.is_team() => team.clone(),
        _ => tenant_id_from_request(identity, delegation),
    }
}

pub(crate) async fn deploy_agent_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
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
    let tenant_id = agent_request_tenant(
        identity.as_ref().map(|e| &e.0),
        workspace.as_ref().map(|w| &w.0),
        delegation,
    );

    let agent_scope = deploy_scope(query.scope.as_deref(), identity.as_ref().map(|e| &e.0))?;
    let audited = (
        manifest.metadata.name.clone(),
        manifest.metadata.version.clone(),
    );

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
            agent_scope.clone(),
            identity.as_ref().map(|e| &e.0),
        )
        .await
    {
        Ok(id) => {
            if matches!(agent_scope, AgentScope::Global) {
                append_after_write(
                    state.global_scope_audit.as_ref(),
                    global_agent_audit_row(
                        identity.as_ref().map(|e| &e.0),
                        GlobalScopeAction::AgentRegister,
                        &audited.0,
                        &audited.1,
                        query.force,
                    ),
                )
                .await;
            }
            Ok((StatusCode::OK, Json(serde_json::json!({"agent_id": id.0}))).into_response())
        }
        Err(e) => Ok(failure_answer(
            &e,
            (
                agent_write_refusal_status(&e),
                Json(serde_json::json!({"error": e.to_string()})),
            ),
        )),
    }
}

/// `answer`, made of the failure `e`, marked where the sentence of `e` is for
/// people.
fn failure_answer(e: &anyhow::Error, answer: impl IntoResponse) -> axum::response::Response {
    use aegis_orchestrator_core::domain::for_people::ForPeople;
    use aegis_orchestrator_core::domain::supervisor::LaterTryRefusal;
    use aegis_orchestrator_core::domain::tool_requirement::ToolRequirementRefusal;
    let is_for_people = e.downcast_ref::<ForPeople>().is_some()
        || e.downcast_ref::<LaterTryRefusal>().is_some()
        || e.downcast_ref::<ToolRequirementRefusal>().is_some();
    if is_for_people {
        crate::daemon::fault_answer::for_people(answer)
    } else {
        answer.into_response()
    }
}

/// The status an agent create or update answers when the lifecycle refuses
/// it: 422 for a manifest its own rules refuse, its runtime's shape among
/// them (ITEM-65), and for an agent past the plan's cap (ADR-056);
/// 400 for a bound under two whole tries (AEGIS ADR-141,
/// Update of 2026-10-21, clause 12) and for a security context the registry
/// does not hold, 403 for one the caller may not name (AEGIS ADR-102 D3,
/// ITEM-1472); the `error` is the refusal's sentence; 500 otherwise.
fn agent_write_refusal_status(error: &anyhow::Error) -> StatusCode {
    if error
        .downcast_ref::<aegis_orchestrator_core::domain::tenancy::PlanQuotaReached>()
        .is_some()
    {
        return StatusCode::UNPROCESSABLE_ENTITY;
    }
    if error
        .downcast_ref::<aegis_orchestrator_core::domain::agent::ManifestRefusal>()
        .is_some()
    {
        return StatusCode::UNPROCESSABLE_ENTITY;
    }
    match error.downcast_ref::<aegis_orchestrator_core::domain::agent::ContextRefusal>() {
        Some(aegis_orchestrator_core::domain::agent::ContextRefusal::Unknown(_)) => {
            return StatusCode::BAD_REQUEST;
        }
        Some(aegis_orchestrator_core::domain::agent::ContextRefusal::Forbidden(_)) => {
            return StatusCode::FORBIDDEN;
        }
        None => {}
    }
    if error
        .downcast_ref::<aegis_orchestrator_core::domain::supervisor::TwoTriesRefusal>()
        .is_some()
    {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    }
}

/// The context a REST execute starts in: the caller's (ADR-083). A request
/// with no identity is answered 401 (AEGIS security-audits/015, A).
fn execute_security_context(
    identity: Option<&UserIdentity>,
) -> Result<String, (StatusCode, Json<serde_json::Value>)> {
    identity
        .map(|identity| identity.to_security_context_name())
        .ok_or_else(|| {
            (
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({"error": "an execution needs an authenticated caller"})),
            )
        })
}

pub(crate) async fn execute_agent_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: ScopeGuard,
    // The caller and the team workspace the tenant middleware admitted, as
    // one extractor so the handler stays within seven arguments.
    (identity, workspace): (Option<Extension<UserIdentity>>, Option<Extension<TenantId>>),
    headers: HeaderMap,
    Path(agent_id): Path<Uuid>,
    Query(query): Query<ExecuteAgentQuery>,
    Json(request): Json<ExecuteRequest>,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("agent:execute")?;
    let delegation = headers
        .get(TENANT_DELEGATION_HEADER)
        .and_then(|v| v.to_str().ok());
    let tenant_id = agent_request_tenant(
        identity.as_ref().map(|e| &e.0),
        workspace.as_ref().map(|w| &w.0),
        delegation,
    );

    // If a version query parameter is provided, verify the agent's manifest version matches
    if let Some(ref requested_version) = query.version {
        if let Some((status, body)) = pinned_version_refusal(
            state.agent_service.as_ref(),
            &tenant_id,
            AgentId(agent_id),
            requested_version,
        )
        .await
        {
            return Ok((status, Json(body)).into_response());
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
    let security_context_name = execute_security_context(identity.as_ref().map(|ext| &ext.0))?;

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
        )
            .into_response()),
        Err(e) => {
            let (status, headers, body) = execute_start_failure(&e);
            Ok(failure_answer(&e, (status, headers, Json(body))))
        }
    }
}

/// The refusal of `POST /v1/agents/{agent_id}/execute?version=<v>` before the
/// execution starts: 404 when the caller cannot see the agent, 409 when its
/// manifest version is not the one requested; `None` when the run may start.
/// The agent is found with the visible lookup (the caller's tenant, then the
/// global agents of `aegis-system`), the scope the unpinned run resolves in
/// (AEGIS DEC-95 clause 2/3, DEC-96 clause 3: no tenant-only lookup on an
/// execution path), so pinning a version neither hides a global agent nor
/// reveals another tenant's.
async fn pinned_version_refusal(
    agents: &dyn AgentLifecycleService,
    tenant_id: &TenantId,
    agent_id: AgentId,
    requested_version: &str,
) -> Option<(StatusCode, serde_json::Value)> {
    match agents.get_agent_visible(tenant_id, agent_id).await {
        Ok(agent) if agent.manifest.metadata.version != requested_version => Some((
            StatusCode::CONFLICT,
            serde_json::json!({
                "error": format!(
                    "Version mismatch: requested '{}' but agent has '{}'",
                    requested_version, agent.manifest.metadata.version
                )
            }),
        )),
        Ok(_) => None,
        Err(e) => Some((
            StatusCode::NOT_FOUND,
            serde_json::json!({"error": e.to_string()}),
        )),
    }
}

/// The 429 of a start an exhausted rate-limit window refused (AEGIS ADR-072
/// §9): `Retry-After`, `X-RateLimit-Limit`, `X-RateLimit-Remaining` and
/// `X-RateLimit-Reset` (the window's close, in Unix seconds), as the SEAL
/// REST path answers them, and a body naming the resource, the window and
/// the retry time. A start whose limit could not be checked is 503 with
/// `Retry-After` (aegis-architecture ITEM-297). `None` when `e` is neither.
pub(super) fn rate_limit_refusal(
    e: &anyhow::Error,
) -> Option<(StatusCode, HeaderMap, serde_json::Value)> {
    use aegis_orchestrator_core::domain::rate_limit::{RateLimitExceeded, RateLimitUnchecked};
    if let Some(unchecked) = e
        .chain()
        .find_map(|cause| cause.downcast_ref::<RateLimitUnchecked>())
    {
        let mut headers = HeaderMap::new();
        if let Ok(value) =
            axum::http::HeaderValue::from_str(&unchecked.retry_after_seconds.to_string())
        {
            headers.insert("retry-after", value);
        }
        return Some((
            StatusCode::SERVICE_UNAVAILABLE,
            headers,
            serde_json::json!({
                "error": unchecked.to_string(),
                "resource": unchecked.resource_name(),
                "retry_after_seconds": unchecked.retry_after_seconds,
            }),
        ));
    }
    let refused = e
        .chain()
        .find_map(|cause| cause.downcast_ref::<RateLimitExceeded>())?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    let reset = now + refused.retry_after_seconds;
    let mut headers = HeaderMap::new();
    for (name, value) in [
        ("retry-after", refused.retry_after_seconds.to_string()),
        ("x-ratelimit-limit", refused.limit.to_string()),
        ("x-ratelimit-remaining", refused.remaining.to_string()),
        ("x-ratelimit-reset", reset.to_string()),
    ] {
        if let Ok(value) = axum::http::HeaderValue::from_str(&value) {
            headers.insert(name, value);
        }
    }
    let mut body = refused.answer_fields(chrono::Utc::now());
    body["error"] = refused.to_string().into();
    body["resource"] = refused.resource_name().into();
    body["window"] = refused.window_name().into();
    body["reset"] = reset.into();
    Some((StatusCode::TOO_MANY_REQUESTS, headers, body))
}

/// The answer of `POST /v1/agents/{agent_id}/execute` when the execution did
/// not start: its status, its headers and its body.
fn execute_start_failure(e: &anyhow::Error) -> (StatusCode, HeaderMap, serde_json::Value) {
    use aegis_orchestrator_core::domain::execution::ExecutionError;
    // AEGIS ADR-072 §9: an exhausted rate limit is 429 with its headers.
    if let Some(limited) = rate_limit_refusal(e) {
        return limited;
    }
    // AEGIS ADR-056: as many runs going as the plan allows at once is 422,
    // as the SEAL route's QUOTA_EXCEEDED is; no window closes to retry at.
    if let Some(reached) =
        e.downcast_ref::<aegis_orchestrator_core::domain::tenancy::PlanQuotaReached>()
    {
        let mut body = reached.answer_fields();
        body["error"] = reached.to_string().into();
        return (StatusCode::UNPROCESSABLE_ENTITY, HeaderMap::new(), body);
    }
    // This node is stopping: the caller tries again and reaches another
    // (aegis-architecture ITEM-501).
    if let Some(draining) = e.chain().find_map(|cause| {
        cause.downcast_ref::<aegis_orchestrator_core::application::execution::NodeDraining>()
    }) {
        let retry_after = axum::http::HeaderValue::from_static("1");
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            HeaderMap::from_iter([(axum::http::header::RETRY_AFTER, retry_after)]),
            serde_json::json!({"error": draining.to_string()}),
        );
    }
    // AEGIS ADR-005 O6: an agent O4 or O5 refuses is refused at start, 422.
    if let Some(refused @ ExecutionError::Refused(_)) = e.downcast_ref::<ExecutionError>() {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            HeaderMap::new(),
            serde_json::json!({"error": refused.to_string()}),
        );
    }
    // AEGIS ADR-092 D7: an input the agent cannot take, its input_schema's
    // refusal among them, is refused 422.
    if let Some(unfit @ ExecutionError::InvalidExecutionInput(_)) =
        e.downcast_ref::<ExecutionError>()
    {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            HeaderMap::new(),
            serde_json::json!({"error": unfit.to_string()}),
        );
    }
    // AEGIS ADR-148, A10: a run naming an archived version is refused 409
    // with the name's active version.
    if let Some(archived) =
        e.downcast_ref::<aegis_orchestrator_core::domain::repository::ArchivedTarget>()
    {
        return (
            StatusCode::CONFLICT,
            HeaderMap::new(),
            serde_json::json!({
                "error": archived.to_string(),
                "active_version": archived.active_version,
            }),
        );
    }
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        HeaderMap::new(),
        serde_json::json!({"error": e.to_string()}),
    )
}

/// What the route of an agent's events reads of the daemon's state. A state
/// of its own, so that a test serves the route itself.
#[derive(Clone)]
pub(crate) struct AgentEventsRoute {
    activity: Arc<CorrelatedActivityStreamService>,
    teams: Option<Arc<dyn TeamRepository>>,
    memberships: Option<Arc<dyn MembershipRepository>>,
}

impl FromRef<Arc<AppState>> for AgentEventsRoute {
    fn from_ref(state: &Arc<AppState>) -> Self {
        Self {
            activity: state.correlated_activity_stream_service.clone(),
            teams: state.team_repo.clone(),
            memberships: state.membership_repo.clone(),
        }
    }
}

/// `GET /v1/agents/{agent_id}/events`: the activity of the agent's runs in
/// the workspace the request names, of those the caller is shown
/// ([`RunsShown`]), and with `follow` what they go on to do. A team's are
/// opened only for somebody who is a member at that moment, and a followed
/// stream ends once its reader may not act in the team any more or nobody can
/// say.
pub(crate) async fn stream_agent_events_handler(
    State(state): State<AgentEventsRoute>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    Path(agent_id): Path<Uuid>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    if let Err(e) = scope_guard.require("agent:logs") {
        return e.into_response();
    }
    let follow = params.get("follow").map(|v| v != "false").unwrap_or(false);
    let verbose = params.get("verbose").map(|v| v == "true").unwrap_or(false);
    let aid = aegis_orchestrator_core::domain::agent::AgentId(agent_id);
    let identity = identity.as_ref().map(|identity| &identity.0);
    let tenant_id = tenant_for_request(identity, workspace.as_ref().map(|w| &w.0));
    let shown = RunsShown::for_caller(identity, &tenant_id);
    // The reader whose membership is asked for now, and again while the
    // stream is followed.
    let member = match who_asks(identity, &tenant_id) {
        Asker::Person(person) if tenant_id.is_team() => Some(person.to_string()),
        _ => None,
    };
    if let Some(member) = &member {
        let asked = refuse_non_member(
            state.teams.as_deref(),
            state.memberships.as_deref(),
            member,
            &tenant_id,
        );
        if let Err(refusal) = asked.await {
            return refusal.into_response();
        }
    }

    let stream = async_stream::stream! {
        if follow {
            let mut activity_stream = state.activity.stream_agent_activity(aid, &tenant_id, &shown, verbose).await?;
            let mut ask_again = tokio::time::interval_at(
                tokio::time::Instant::now() + MEMBERSHIP_ASKED_EVERY,
                MEMBERSHIP_ASKED_EVERY,
            );
            ask_again.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                // `None`: it is time to ask again.
                let next = tokio::select! {
                    biased;
                    _ = ask_again.tick(), if member.is_some() => None,
                    activity = activity_stream.next() => Some(activity),
                };
                match (next, &member) {
                    (Some(Some(activity)), _) => {
                        let payload = serde_json::to_string(&activity?)?;
                        yield Ok::<_, anyhow::Error>(Event::default().data(payload));
                    }
                    (Some(None), _) => break,
                    (None, Some(member)) => {
                        let acts = acts_in_workspace_now(
                            state.teams.as_deref(),
                            state.memberships.as_deref(),
                            &tenant_id,
                            member,
                        )
                        .await;
                        if let Err(why) = acts {
                            tracing::info!(%why, %tenant_id, "a followed stream of an agent ends");
                            break;
                        }
                    }
                    (None, None) => {}
                }
            }
        } else {
            for activity in state.activity.agent_history(aid, &tenant_id, &shown, verbose).await? {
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
    workspace: Option<Extension<TenantId>>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<ListAgentsQuery>,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("agent:list")?;
    let delegation = headers
        .get(TENANT_DELEGATION_HEADER)
        .and_then(|v| v.to_str().ok());
    let identity_ref = identity.as_ref().map(|e| &e.0);
    let tenant_id =
        agent_request_tenant(identity_ref, workspace.as_ref().map(|w| &w.0), delegation);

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

/// Audit 002 §4.37.7 — whether the caller may update an agent of
/// `scope`. A `Tenant`-scoped agent is the caller's own (tenant isolation is
/// enforced upstream by `get_agent_for_tenant`); a `Global` agent is an
/// operator's alone (AEGIS security-audits/020): a service account, a tenant
/// user, a consumer and a request with no identity are each refused, and the
/// caller folds the refusal into the 404 of a missing agent.
fn agent_admin_authorized(scope: &AgentScope, identity: Option<&UserIdentity>) -> bool {
    match scope {
        // An `aegis:operator` or `aegis:admin`, never `aegis:readonly`
        // (AEGIS DEC-97 c4; ITEM-227).
        AgentScope::Global => super::writes_global_definitions(identity),
        AgentScope::Tenant => true,
    }
}

/// The scope a deploy writes: `scope=global` writes the platform-wide agent,
/// an operator's alone (AEGIS security-audits/020).
fn deploy_scope(
    scope: Option<&str>,
    identity: Option<&UserIdentity>,
) -> Result<AgentScope, (StatusCode, Json<serde_json::Value>)> {
    if scope == Some("global") {
        super::refuse_global_write(true, identity)?;
        return Ok(AgentScope::Global);
    }
    Ok(AgentScope::Tenant)
}

/// The audit row of a write to a global agent (AEGIS security-audits/020).
fn global_agent_audit_row(
    identity: Option<&UserIdentity>,
    action: GlobalScopeAction,
    name: &str,
    version: &str,
    force: bool,
) -> GlobalScopeAuditRow {
    GlobalScopeAuditRow::agent(
        identity.map(|i| i.sub.clone()).unwrap_or_default(),
        action,
        name,
        version,
        force,
        None,
    )
}

pub(crate) async fn get_agent_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    workspace: Option<Extension<TenantId>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("agent:read")?;
    let delegation = headers
        .get(TENANT_DELEGATION_HEADER)
        .and_then(|v| v.to_str().ok());
    let identity_ref = identity.as_ref().map(|e| &e.0);
    let tenant_id =
        agent_request_tenant(identity_ref, workspace.as_ref().map(|w| &w.0), delegation);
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
    workspace: Option<Extension<TenantId>>,
    headers: HeaderMap,
    Path(agent_id): Path<Uuid>,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("agent:read")?;
    let delegation = headers
        .get(TENANT_DELEGATION_HEADER)
        .and_then(|v| v.to_str().ok());
    let tenant_id = agent_request_tenant(
        identity.as_ref().map(|e| &e.0),
        workspace.as_ref().map(|w| &w.0),
        delegation,
    );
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
    workspace: Option<Extension<TenantId>>,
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
    let tenant_id = agent_request_tenant(
        identity.as_ref().map(|e| &e.0),
        workspace.as_ref().map(|w| &w.0),
        delegation,
    );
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
    workspace: Option<Extension<TenantId>>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("agent:read")?;
    let delegation = headers
        .get(TENANT_DELEGATION_HEADER)
        .and_then(|v| v.to_str().ok());
    let tenant_id = agent_request_tenant(
        identity.as_ref().map(|e| &e.0),
        workspace.as_ref().map(|w| &w.0),
        delegation,
    );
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
    workspace: Option<Extension<TenantId>>,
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
    let tenant_id = agent_request_tenant(
        identity.as_ref().map(|e| &e.0),
        workspace.as_ref().map(|w| &w.0),
        delegation,
    );
    let aid = AgentId(agent_id);

    // Load agent to check scope authorization
    match state
        .agent_service
        .get_agent_for_tenant(&tenant_id, aid)
        .await
    {
        Ok(agent) => {
            let authorized = agent_admin_authorized(&agent.scope, identity.as_ref().map(|e| &e.0));

            if !authorized {
                // Audit 002 §4.37.7 — an unauthorised caller cannot prove a Global agent exists.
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

            let audited = (
                manifest.metadata.name.clone(),
                manifest.metadata.version.clone(),
            );
            match state
                .agent_service
                .update_agent_as(
                    &tenant_id,
                    aid,
                    manifest,
                    identity.as_ref().map(|e| &e.0.identity_kind),
                )
                .await
            {
                Ok(_) => {
                    if matches!(agent.scope, AgentScope::Global) {
                        append_after_write(
                            state.global_scope_audit.as_ref(),
                            global_agent_audit_row(
                                identity.as_ref().map(|e| &e.0),
                                GlobalScopeAction::AgentUpdate,
                                &audited.0,
                                &audited.1,
                                false,
                            ),
                        )
                        .await;
                    }
                    Ok(
                        (StatusCode::OK, Json(serde_json::json!({"success": true})))
                            .into_response(),
                    )
                }
                Err(e) => Ok(failure_answer(
                    &e,
                    (
                        agent_write_refusal_status(&e),
                        Json(serde_json::json!({"error": e.to_string()})),
                    ),
                )),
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
    workspace: Option<Extension<TenantId>>,
    headers: HeaderMap,
    Path(agent_id): Path<Uuid>,
    Json(body): Json<serde_json::Value>,
) -> Result<impl IntoResponse, (axum::http::StatusCode, axum::Json<serde_json::Value>)> {
    scope_guard.require("agent:deploy")?;
    use aegis_orchestrator_core::application::agent_scope::AgentScopeChangeError;

    let delegation = headers
        .get(TENANT_DELEGATION_HEADER)
        .and_then(|v| v.to_str().ok());
    let tenant_id = agent_request_tenant(
        identity.as_ref().map(|e| &e.0),
        workspace.as_ref().map(|w| &w.0),
        delegation,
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

    // Every scope change is to or from global: an operator's alone (AEGIS
    // security-audits/020).
    super::refuse_global_write(true, identity.as_ref().map(|e| &e.0))?;

    let aid = AgentId(agent_id);
    let requester = super::scope_change_requester(identity.as_ref().map(|e| &e.0), tenant_id);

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
#[path = "agents_team_tests.rs"]
mod agents_team_tests;

#[cfg(test)]
#[path = "agent_events_tests.rs"]
mod agent_events_tests;

#[cfg(test)]
mod tests {
    /// AEGIS security-audits/015, A: an execute with no identity is
    /// answered 401, never started in the operator's context.
    #[test]
    fn execute_without_identity_is_refused_401() {
        let (status, _) = super::execute_security_context(None)
            .expect_err("an execute with no identity is refused");
        assert_eq!(status, axum::http::StatusCode::UNAUTHORIZED);
    }

    /// AEGIS security-audits/015, A: a consumer's execute still starts in
    /// its tier's context.
    #[test]
    fn execute_with_consumer_identity_still_starts_in_its_tier_context() {
        use aegis_orchestrator_core::domain::iam::{IdentityKind, ZaruTier};
        let consumer = UserIdentity {
            sub: "u-consumer".to_string(),
            realm_slug: "zaru-consumer".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::ConsumerUser {
                zaru_tier: ZaruTier::Pro,
                tenant_id: aegis_orchestrator_core::domain::tenant::TenantId::consumer(),
            },
        };
        assert_eq!(
            super::execute_security_context(Some(&consumer)).unwrap(),
            "zaru-pro"
        );
    }

    use super::*;
    use crate::daemon::handlers::global_scope_identities::{
        assert_refused, consumer, non_operators, operator, readonly_operator,
    };

    /// A manifest for the `?version=` tests: `name` at `version`.
    fn pinned_manifest(name: &str, version: &str) -> aegis_orchestrator_sdk::AgentManifest {
        manifest_refusing_spec_schedule(serde_json::json!({
            "apiVersion": "100monkeys.ai/v1",
            "kind": "Agent",
            "metadata": { "name": name, "version": version },
            "spec": {
                "runtime": { "language": "python", "version": "3.11" },
                "task": { "instruction": "Say hello." },
            },
        }))
        .expect("the manifest deserializes")
    }

    /// ITEM-107 (AEGIS DEC-95 clause 2/3, DEC-96 clause 3): `POST
    /// /v1/agents/{id}/execute?version=` checks the version with the visible
    /// lookup the unpinned run uses, so a tenant runs a global agent at its
    /// version; a wrong version is still refused 409, and another tenant's
    /// agent is still not found, so nothing is widened beyond the unpinned run.
    #[tokio::test]
    async fn a_pinned_version_of_a_global_agent_runs_from_any_tenant() {
        use aegis_orchestrator_core::infrastructure::repositories::InMemoryAgentRepository;
        let agents = InMemoryAgentRepository::new();
        let global = agents
            .deploy_agent_for_tenant(
                &TenantId::system(),
                pinned_manifest("global-helper", "1.2.0"),
                false,
                AgentScope::Global,
                None,
            )
            .await
            .expect("the global agent deploys");
        let other_tenant = TenantId::from_realm_slug("acme-corp").unwrap();
        let foreign = agents
            .deploy_agent_for_tenant(
                &other_tenant,
                pinned_manifest("acme-helper", "1.0.0"),
                false,
                AgentScope::Tenant,
                None,
            )
            .await
            .expect("the other tenant's agent deploys");
        let caller = TenantId::consumer();

        let started = pinned_version_refusal(&agents, &caller, global, "1.2.0").await;
        assert!(
            started.is_none(),
            "a tenant's run of the global agent at its own version was refused: {started:?}"
        );

        let mismatch = pinned_version_refusal(&agents, &caller, global, "9.9.9")
            .await
            .map(|(status, _)| status);
        assert_eq!(
            mismatch,
            Some(StatusCode::CONFLICT),
            "a wrong version of the global agent"
        );

        let hidden = pinned_version_refusal(&agents, &caller, foreign, "1.0.0")
            .await
            .map(|(status, _)| status);
        assert_eq!(
            hidden,
            Some(StatusCode::NOT_FOUND),
            "another tenant's agent must stay invisible to a pinned run"
        );
    }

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
        // Nor is a field `spec.security` does not have (AEGIS ADR-169 D1).
        let (status, body) = manifest_refusing_spec_schedule(manifest(serde_json::json!({
            "security": { "network_policy": { "egress": [] } }
        })))
        .expect_err("a manifest with spec.security.network_policy deserialized");
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let why = body.0["error"].to_string();
        assert!(why.contains("spec.security.network_policy"), "{why}");
        let kept = manifest_refusing_spec_schedule(manifest(serde_json::json!({
            "default_schedule": { "cron": "0 15 * * 1-5" }
        })))
        .expect("a manifest without spec.schedule deserializes");
        assert_eq!(
            kept.spec.default_schedule.map(|d| d.cron),
            Some("0 15 * * 1-5".to_string())
        );
    }

    /// ITEM-65 (AEGIS ADR-044 clause 2, ADR-045 clause 3): a manifest the
    /// lifecycle refuses for its runtime shape is answered 422, on create
    /// and on update, never 500.
    #[tokio::test]
    async fn an_invalid_runtime_shape_is_answered_422() {
        use aegis_orchestrator_core::application::lifecycle::StandardAgentLifecycleService;
        let svc = StandardAgentLifecycleService::new(
            Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::InMemoryAgentRepository::new(),
            ),
            Arc::new(aegis_orchestrator_core::infrastructure::event_bus::EventBus::new(64)),
            Arc::new(
                aegis_orchestrator_core::infrastructure::security_context::InMemorySecurityContextRepository::new(),
            ),
        );
        let manifest = |runtime: serde_json::Value| {
            manifest_refusing_spec_schedule(serde_json::json!({
                "apiVersion": "100monkeys.ai/v1",
                "kind": "Agent",
                "metadata": { "name": "shape-agent", "version": "1.0.0" },
                "spec": { "runtime": runtime, "task": { "instruction": "Say hello." } },
            }))
            .expect("the manifest deserializes")
        };
        let tenant = TenantId::consumer();
        let refused = svc
            .deploy_agent_for_tenant(
                &tenant,
                manifest(serde_json::json!({
                    "language": "python", "version": "3.11", "image": "ghcr.io/org/agent:v1"
                })),
                false,
                AgentScope::Tenant,
                None,
            )
            .await
            .expect_err("image with language+version is refused on create");
        assert_eq!(
            agent_write_refusal_status(&refused),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{refused}"
        );

        let id = svc
            .deploy_agent_for_tenant(
                &tenant,
                manifest(serde_json::json!({ "language": "python", "version": "3.11" })),
                true,
                AgentScope::Tenant,
                None,
            )
            .await
            .expect("a standard runtime is accepted");
        let refused = svc
            .update_agent_for_tenant(
                &tenant,
                id,
                manifest(serde_json::json!({ "image": "myimage:latest" })),
            )
            .await
            .expect_err("an unqualified image is refused on update");
        assert_eq!(
            agent_write_refusal_status(&refused),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{refused}"
        );
    }

    /// ITEM-1472 (AEGIS ADR-102 D3): a security context the registry does
    /// not hold is answered 400, and an `aegis-system-*` one named by a
    /// caller who is not an operator or a service account 403, on create
    /// and on update, never 500.
    #[tokio::test]
    async fn a_refused_security_context_is_answered_400_or_403() {
        use aegis_orchestrator_core::application::lifecycle::StandardAgentLifecycleService;
        use aegis_orchestrator_core::domain::iam::{IdentityKind, ZaruTier};
        use aegis_orchestrator_core::domain::security_context::{
            SecurityContext, SecurityContextMetadata, SecurityContextRepository,
        };
        let contexts = Arc::new(
            aegis_orchestrator_core::infrastructure::security_context::InMemorySecurityContextRepository::new(),
        );
        contexts
            .save(SecurityContext {
                name: "aegis-system-operator".to_string(),
                description: String::new(),
                capabilities: vec![],
                deny_list: vec![],
                metadata: SecurityContextMetadata {
                    created_at: chrono::Utc::now(),
                    updated_at: chrono::Utc::now(),
                    version: 1,
                },
            })
            .await
            .expect("the context is saved");
        let svc = StandardAgentLifecycleService::new(
            Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::InMemoryAgentRepository::new(
                ),
            ),
            Arc::new(aegis_orchestrator_core::infrastructure::event_bus::EventBus::new(64)),
            contexts,
        );
        let tenant = TenantId::consumer();
        let consumer = UserIdentity {
            sub: "u-1".to_string(),
            realm_slug: "zaru-consumer".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::ConsumerUser {
                zaru_tier: ZaruTier::Free,
                tenant_id: tenant.clone(),
            },
        };
        let manifest = |context: Option<&str>, version: &str| {
            let mut spec = serde_json::json!({
                "runtime": { "language": "python", "version": "3.11" },
                "task": { "instruction": "Say hello." },
            });
            if let Some(context) = context {
                spec["security_context"] = serde_json::json!(context);
            }
            manifest_refusing_spec_schedule(serde_json::json!({
                "apiVersion": "100monkeys.ai/v1",
                "kind": "Agent",
                "metadata": { "name": "context-agent", "version": version },
                "spec": spec,
            }))
            .expect("the manifest deserializes")
        };
        let mut complaints = Vec::new();
        for (context, status) in [
            ("no-such-context", StatusCode::BAD_REQUEST),
            ("aegis-system-operator", StatusCode::FORBIDDEN),
        ] {
            let refused = svc
                .deploy_agent_for_tenant(
                    &tenant,
                    manifest(Some(context), "1.0.0"),
                    false,
                    AgentScope::Tenant,
                    Some(&consumer),
                )
                .await
                .expect_err("the context is refused on create");
            if agent_write_refusal_status(&refused) != status {
                complaints.push(format!(
                    "create naming {context} answered {}: {refused}",
                    agent_write_refusal_status(&refused)
                ));
            }
        }
        let id = svc
            .deploy_agent_for_tenant(
                &tenant,
                manifest(None, "1.0.0"),
                false,
                AgentScope::Tenant,
                Some(&consumer),
            )
            .await
            .expect("a plain agent deploys");
        for (context, status) in [
            ("no-such-context", StatusCode::BAD_REQUEST),
            ("aegis-system-operator", StatusCode::FORBIDDEN),
        ] {
            let refused = svc
                .update_agent_for_tenant(&tenant, id, manifest(Some(context), "1.0.1"))
                .await
                .expect_err("the context is refused on update");
            if agent_write_refusal_status(&refused) != status {
                complaints.push(format!(
                    "update naming {context} answered {}: {refused}",
                    agent_write_refusal_status(&refused)
                ));
            }
        }
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }

    // ─── Audit 002 §4.37.7 and security-audits/020 — global agents ──────────
    //
    // An unauthorised update or delete of a Global agent answers the 404 of
    // a missing agent, so its existence cannot be probed. Only an operator
    // identity is authorised (security-audits/020): a service account, which
    // was given the role "aegis:operator", is not one, and neither is a
    // request with no identity (audit 4.36).

    #[test]
    fn a_global_agent_is_updated_or_deleted_by_an_operator_alone() {
        for who in non_operators() {
            assert!(
                !agent_admin_authorized(&AgentScope::Global, who.as_ref()),
                "{who:?}"
            );
        }
        assert!(agent_admin_authorized(
            &AgentScope::Global,
            Some(&operator())
        ));
    }

    #[test]
    fn a_tenant_agent_passes_after_the_isolation_check() {
        for who in non_operators() {
            assert!(agent_admin_authorized(&AgentScope::Tenant, who.as_ref()));
        }
    }

    /// AEGIS DEC-97 c4 (Jeshua, Q-4; ITEM-227): an `aegis:readonly` operator
    /// neither deploys an agent with `scope=global` (403) nor updates or
    /// deletes a global one; it still deploys in its own tenant.
    #[test]
    fn a_readonly_operator_deploys_updates_or_deletes_no_global_agent() {
        assert_refused(
            deploy_scope(Some("global"), Some(&readonly_operator())).expect_err("refused"),
        );
        assert!(!agent_admin_authorized(
            &AgentScope::Global,
            Some(&readonly_operator())
        ));
        assert_eq!(
            deploy_scope(None, Some(&readonly_operator())).expect("own tenant"),
            AgentScope::Tenant
        );
    }

    #[test]
    fn deploying_with_scope_global_is_refused_to_every_non_operator() {
        for who in non_operators() {
            assert_refused(deploy_scope(Some("global"), who.as_ref()).expect_err("refused"));
        }
        assert_eq!(
            deploy_scope(Some("global"), Some(&operator())).expect("an operator"),
            AgentScope::Global
        );
        assert_eq!(
            deploy_scope(None, Some(&consumer())).expect("own tenant"),
            AgentScope::Tenant
        );
    }

    #[test]
    fn a_global_agent_write_is_recorded_with_its_writer_version_and_force() {
        let row = global_agent_audit_row(
            Some(&operator()),
            GlobalScopeAction::AgentRegister,
            "agent-creator-agent",
            "1.2.0",
            true,
        );
        assert_eq!(row.actor_id, "sub-1");
        assert_eq!(row.target_resource, "agent:agent-creator-agent@1.2.0");
        assert_eq!(
            row.after_state,
            serde_json::json!({"name": "agent-creator-agent", "version": "1.2.0", "force": true})
        );
    }

    /// AEGIS ADR-072 §9 (aegis-architecture ITEM-83): an execution an
    /// exhausted window refuses answers 429 with `Retry-After`,
    /// `X-RateLimit-Limit`, `X-RateLimit-Remaining` and `X-RateLimit-Reset`,
    /// and a body naming the resource, the window and the retry time, never
    /// a 500 a client cannot tell from a crash.
    #[test]
    fn a_rate_limited_execute_answers_429_with_its_limit() {
        let refused: anyhow::Error =         aegis_orchestrator_core::domain::rate_limit::RateLimitExceeded {
            resource_type: aegis_orchestrator_core::domain::rate_limit::RateLimitResourceType::AgentExecution,
            scope: aegis_orchestrator_core::domain::rate_limit::RateLimitScope::Tenant {
                tenant_id: TenantId::consumer(),
            },
            bucket: Some(aegis_orchestrator_core::domain::rate_limit::RateLimitBucket::PerMinute),
            limit: 10,
            remaining: 0,
            retry_after_seconds: 42,
        }
        .into();
        let (status, headers, body) = execute_start_failure(&refused);
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
        let header = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        assert_eq!(header("retry-after").as_deref(), Some("42"), "{headers:?}");
        assert_eq!(
            header("x-ratelimit-limit").as_deref(),
            Some("10"),
            "{headers:?}"
        );
        assert_eq!(
            header("x-ratelimit-remaining").as_deref(),
            Some("0"),
            "{headers:?}"
        );
        let reset: i64 = header("x-ratelimit-reset")
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| panic!("no X-RateLimit-Reset: {headers:?}"));
        assert_eq!(body["reset"], serde_json::json!(reset), "{body}");
        assert_eq!(
            (
                &body["error"],
                &body["resource"],
                &body["window"],
                &body["retry_after_seconds"],
                &body["limit"],
                &body["remaining"]
            ),
            (
                &serde_json::json!(
                    "Rate limit exceeded: this workspace's limit of agent runs a minute (10) is reached. Try again in 42 seconds."
                ),
                &serde_json::json!("agent_execution"),
                &serde_json::json!("per_minute"),
                &serde_json::json!(42),
                &serde_json::json!(10),
                &serde_json::json!(0)
            ),
            "{body}"
        );
        // AEGIS ADR-072 §9 names the body's fields; the page that shows the
        // refusal reads them (zaru ITEM-2023).
        assert_eq!(body["resource_type"], "agent_execution", "{body}");
        assert_eq!(body["bucket"], "per_minute", "{body}");
        assert_eq!(body["holder"], "workspace", "{body}");
        assert_eq!(body["team"], false, "{body}");
        assert!(body["resets_at"].is_string(), "{body}");
        assert!(body.get("next_plan").is_some(), "{body}");
        assert!(!body.to_string().contains("zaru-consumer"), "{body}");
    }

    /// An execution that a stopping node refuses answers 503 and when to try
    /// again, so the caller reaches another node (aegis-architecture
    /// ITEM-501).
    #[test]
    fn an_execute_that_a_stopping_node_refuses_answers_503_to_try_again() {
        use aegis_orchestrator_core::application::execution::NodeDraining;
        let (status, headers, body) = execute_start_failure(&anyhow::anyhow!(NodeDraining));
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_eq!(headers["retry-after"], "1");
        assert_eq!(
            body,
            serde_json::json!({ "error": NodeDraining.to_string() })
        );
    }

    /// zaru ITEM-2023: a run past the plan's runs at once, and an agent past
    /// the plan's agents, are refused 422 with the cap, never a 500.
    #[test]
    fn a_plans_cap_is_refused_422_with_its_number() {
        use aegis_orchestrator_core::domain::tenancy::{PlanQuotaReached, TenantQuotaKind};
        let reached = |kind| -> anyhow::Error {
            PlanQuotaReached {
                kind,
                current: 2,
                limit: 2,
                team: false,
            }
            .into()
        };
        let runs = reached(TenantQuotaKind::ConcurrentExecutions);
        let (status, _, body) = execute_start_failure(&runs);
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["code"], "quota_exceeded", "{body}");
        assert_eq!(body["limit"], 2, "{body}");
        assert_eq!(body["error"], runs.to_string(), "{body}");
        assert_eq!(
            agent_write_refusal_status(&reached(TenantQuotaKind::TotalAgents)),
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }

    /// What the caller can change is told; a fault's own words are not.
    #[tokio::test]
    async fn a_failure_is_marked_when_its_sentence_is_for_people() {
        use crate::daemon::fault_answer::is_for_people;
        use aegis_orchestrator_core::application::lifecycle::StandardAgentLifecycleService;
        use aegis_orchestrator_core::application::tenant_quota::QuotaError;
        let marked = |e: &anyhow::Error| {
            is_for_people(&failure_answer(e, StatusCode::INTERNAL_SERVER_ERROR))
        };
        assert!(!marked(&anyhow::anyhow!("pool-7f timed out")));
        let unread = QuotaError::Repository("pool-7f".to_string());
        assert!(!marked(&anyhow::Error::new(unread)));
        let unread = QuotaError::Repository("pool-7f".to_string()).into_refusal();
        assert!(!unread.to_string().contains("pool-7f"), "{unread}");
        assert!(marked(&unread), "{unread}");

        let svc = StandardAgentLifecycleService::new(
            Arc::new(
                aegis_orchestrator_core::infrastructure::repositories::InMemoryAgentRepository::new(),
            ),
            Arc::new(aegis_orchestrator_core::infrastructure::event_bus::EventBus::new(64)),
            Arc::new(
                aegis_orchestrator_core::infrastructure::security_context::InMemorySecurityContextRepository::new(),
            ),
        );
        let tenant = TenantId::consumer();
        let deploy = || {
            svc.deploy_agent_for_tenant(
                &tenant,
                pinned_manifest("twice", "1.0.0"),
                false,
                AgentScope::Tenant,
                None,
            )
        };
        deploy().await.expect("the first is deployed");
        let refused = deploy().await.expect_err("the same version twice");
        let sentence = refused.to_string();
        assert!(sentence.contains("is already deployed"), "{sentence}");
        assert!(marked(&refused), "{refused}");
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
        let (status, _, body) = execute_start_failure(&refused);
        assert_eq!(
            (status, body),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                serde_json::json!({ "error": format!("Execution refused: {sentence}") })
            )
        );
    }

    /// AEGIS ADR-092 D7: an input the agent's `input_schema` refuses answers
    /// 422 with the validation's sentence; a fault of the platform stays a
    /// 500.
    #[test]
    fn execute_with_an_input_the_schema_refuses_answers_422() {
        use aegis_orchestrator_core::domain::execution::ExecutionError;
        let unmet = "Input validation failed: \"goal\" is a required property";
        let unfit: anyhow::Error = ExecutionError::InvalidExecutionInput(unmet.into()).into();
        let (status, _, body) = execute_start_failure(&unfit);
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|told| told.contains(unmet)),
            "{body}"
        );
        let (status, _, body) = execute_start_failure(&anyhow::anyhow!("the store is down"));
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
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
}

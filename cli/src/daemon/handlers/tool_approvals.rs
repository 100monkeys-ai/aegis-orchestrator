// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Tool approval routes (AEGIS ADR-126 D4)
//!
//! How a user answers a gated tool call, and manages their standing
//! choices ("always allow" and "always deny"):
//!
//! | Route | Caller | Scope |
//! |-------|--------|-------|
//! | `GET /v1/tool-approvals?status=&only=` | the user (own requests); an operator (every request) | `tool_approval:read` |
//! | `GET /v1/tool-approvals/{id}` | the request's own user | `tool_approval:read` |
//! | `POST /v1/tool-approvals/{id}/decision` | the request's own user | `tool_approval:decide` |
//! | `GET /v1/tool-approval-policies` | the user (own policies) | `tool_approval:read` |
//! | `DELETE /v1/tool-approval-policies/{id}` | the policy's own user | `tool_approval:decide` |
//! | `GET /v1/provider-read-confirmations` | the user (own) | `tool_approval:read` |
//! | `DELETE /v1/provider-read-confirmations/{id}` | the user (own) | `tool_approval:decide` |
//!
//! A user is a consumer or tenant user, matched by tenant and `sub`; another
//! user's request or policy is answered 404, exactly as one that does not
//! exist (as `/v1/credentials/{id}` answers another user's binding). An
//! operator reads the requests and never answers for a user (403). A
//! service account is refused (403). A second decision answers 409, as does
//! a decision on an expired request.
//!
//! On "once" and "always" the orchestrator runs the stored call through
//! the tool invocation service (the dispatch stages after the gate, as the
//! request's user) and the response carries its result. "always" writes an
//! allow policy and "always_deny" a deny policy for the request's tool and
//! binding, replacing any standing choice on that key; "deny" and
//! "always_deny" run nothing.

use std::sync::Arc;

use aegis_orchestrator_core::application::provider_state_service::{
    ProviderStateError, ProviderStateService,
};
use aegis_orchestrator_core::application::tool_approval_service::{
    ApprovedCallRunner, ToolApprovalError, ToolApprovalService,
};
use aegis_orchestrator_core::domain::iam::{IdentityKind, UserIdentity};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::tool_approval::{
    RequestCursor, RequestPage, ToolApprovalDecision, ToolApprovalId, ToolApprovalPolicy,
    ToolApprovalPolicyId, ToolApprovalRequest, ToolApprovalStatus,
};
use aegis_orchestrator_core::presentation::keycloak_auth::{ScopeGuard, TokenClaims};
use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use tracing::Instrument;

use crate::daemon::handlers::tenant_id_from_identity;

type Refusal = (StatusCode, Json<Value>);

/// State of the tool approval sub-router.
#[derive(Clone)]
pub(crate) struct ToolApprovalsState {
    /// `None` when the gate is not configured: every route answers 503.
    pub(crate) service: Option<Arc<ToolApprovalService>>,
    /// Runs an approved call: the tool invocation service.
    pub(crate) runner: Arc<dyn ApprovedCallRunner>,
    /// The approved calls that run now, which a stop waits for.
    pub(crate) running: RunningCalls,
    /// Keeps the provider reads each person confirmed; `None` on a node
    /// without provider states, whose routes then answer 503.
    pub(crate) provider_states: Option<Arc<ProviderStateService>>,
    /// `spec.zaru.web_client_id`: the client of a session on Zaru Web.
    pub(crate) web_client_id: String,
}

/// The approved calls that run on this node, counted so that a stopping
/// daemon gives them its stop time (ADR-152 D5.9). Each runs in a task of
/// its own, which no open request holds once its caller has gone.
#[derive(Clone)]
pub(crate) struct RunningCalls {
    count: Arc<tokio::sync::watch::Sender<usize>>,
}

impl Default for RunningCalls {
    fn default() -> Self {
        Self {
            count: Arc::new(tokio::sync::watch::channel(0).0),
        }
    }
}

impl RunningCalls {
    /// The count the daemon's router and its stop share.
    pub(crate) fn of_this_process() -> Self {
        static RUNNING: std::sync::OnceLock<RunningCalls> = std::sync::OnceLock::new();
        RUNNING.get_or_init(Self::default).clone()
    }

    /// Count one call until what this returns is dropped.
    fn begin(&self) -> RunningCall {
        self.count.send_modify(|running| *running += 1);
        RunningCall(self.clone())
    }

    /// Wait until no approved call runs.
    pub(crate) async fn ended(&self) {
        let mut running = self.count.subscribe();
        let _ = running.wait_for(|running| *running == 0).await;
    }
}

/// One counted call. Dropping it, at the call's end or with its task, takes
/// it out of the count.
struct RunningCall(RunningCalls);

impl Drop for RunningCall {
    fn drop(&mut self) {
        self.0.count.send_modify(|running| *running -= 1);
    }
}

/// The `/v1/tool-approvals*` and `/v1/tool-approval-policies*` routes,
/// merged into the daemon router by `router::create_router` beneath the
/// same authentication layers as every other route.
pub(crate) fn tool_approvals_router(state: ToolApprovalsState) -> Router {
    Router::new()
        .route("/v1/tool-approvals", get(list_tool_approvals_handler))
        .route("/v1/tool-approvals/{id}", get(read_tool_approval_handler))
        .route(
            "/v1/tool-approvals/{id}/decision",
            post(decide_tool_approval_handler),
        )
        .route(
            "/v1/tool-approval-policies",
            get(list_tool_approval_policies_handler),
        )
        .route(
            "/v1/tool-approval-policies/{id}",
            delete(revoke_tool_approval_policy_handler),
        )
        .route(
            "/v1/provider-read-confirmations",
            get(list_read_confirmations_handler),
        )
        .route(
            "/v1/provider-read-confirmations/{id}",
            delete(withdraw_read_confirmation_handler),
        )
        .with_state(state)
}

/// Who is asking.
enum Caller {
    User { tenant_id: TenantId, sub: String },
    Operator,
}

fn refusal(status: StatusCode, error: &str) -> Refusal {
    (status, Json(json!({ "error": error })))
}

fn caller(identity: Option<&UserIdentity>, tenant: Option<&TenantId>) -> Result<Caller, Refusal> {
    let identity =
        identity.ok_or_else(|| refusal(StatusCode::UNAUTHORIZED, "Authentication required"))?;
    match &identity.identity_kind {
        IdentityKind::ConsumerUser { .. } | IdentityKind::TenantUser { .. } => Ok(Caller::User {
            tenant_id: tenant
                .cloned()
                .unwrap_or_else(|| tenant_id_from_identity(Some(identity))),
            sub: identity.sub.clone(),
        }),
        IdentityKind::Operator { .. } => Ok(Caller::Operator),
        IdentityKind::ServiceAccount { .. } | IdentityKind::Workload { .. } => Err(refusal(
            StatusCode::FORBIDDEN,
            "Consumer or tenant user identity required",
        )),
    }
}

/// The caller as a user; an operator is refused, since only the user
/// answers for themself.
fn user(caller: Caller) -> Result<(TenantId, String), Refusal> {
    match caller {
        Caller::User { tenant_id, sub } => Ok((tenant_id, sub)),
        Caller::Operator => Err(refusal(
            StatusCode::FORBIDDEN,
            "Only the request's own user may answer or manage tool approvals",
        )),
    }
}

fn service(state: &ToolApprovalsState) -> Result<&Arc<ToolApprovalService>, Refusal> {
    state.service.as_ref().ok_or_else(|| {
        refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "Tool approvals are not configured on this node",
        )
    })
}

fn from_service_error(e: ToolApprovalError) -> Refusal {
    match e {
        ToolApprovalError::NotFound => refusal(StatusCode::NOT_FOUND, "Not found"),
        ToolApprovalError::AlreadyDecided(status) => (
            StatusCode::CONFLICT,
            Json(json!({ "error": "already_decided", "status": status.as_str() })),
        ),
        ToolApprovalError::Expired => (
            StatusCode::CONFLICT,
            Json(json!({ "error": "expired", "status": ToolApprovalStatus::Expired.as_str() })),
        ),
        ToolApprovalError::StandingAllowWarning(_) => (
            StatusCode::CONFLICT,
            Json(json!({ "error": "standing_allow_warning", "message": e.to_string() })),
        ),
        // A registration's consent card, and a workload's call, are answered
        // each time (AEGIS ADR-164, Update of 2026-12-16, items 3 and 4).
        ToolApprovalError::EachCall(_) | ToolApprovalError::WorkloadStandingChoice => (
            StatusCode::CONFLICT,
            Json(json!({ "error": "each_call", "message": e.to_string() })),
        ),
        // Carbon Forge ADR-0217 D3.9: an environment's reviewers alone let a
        // run in.
        ToolApprovalError::NotReviewer(_) => (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "not_reviewer", "message": e.to_string() })),
        ),
        ToolApprovalError::WebOnly(_) => (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "web_only", "message": e.to_string() })),
        ),
        ToolApprovalError::RequiresUser(_) | ToolApprovalError::Repository(_) => {
            tracing::error!(error = %e, "Tool approval store failed");
            refusal(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Tool approval store failed",
            )
        }
    }
}

fn request_view(request: &ToolApprovalRequest) -> Value {
    json!({
        "id": request.id.to_string(),
        "tenant_id": request.tenant_id.as_str(),
        "user_sub": request.user_sub,
        "execution_id": request.execution_id.to_string(),
        "agent_id": request.agent_id.to_string(),
        "tool_name": request.tool_name,
        "arguments": request.arguments,
        "summary": request.summary,
        "binding_id": request.binding_id,
        "conversation_id": request.conversation_id,
        "schedule_id": request.schedule_id.map(|id| id.to_string()),
        "schedule_name": request.schedule_name,
        "profile_id": request.profile_id.map(|id| id.to_string()),
        "status": request.status.as_str(),
        "created_at": request.created_at,
        "decided_at": request.decided_at,
        "decided_by": request.decided_by,
        "result": request.result,
        "error": request.error,
        // The workflow version whose manifest declared the call unattended
        // (AEGIS ADR-164, Update of 2026-12-16, item 3).
        "admitted_by": request.admitted_by,
        // AEGIS ADR-151 P2: the version the held call acts on,
        // {argument, value}; null for a call tied to no version.
        "precondition": request.precondition,
        // AEGIS ADR-164 P4: a workload's call shows its binding, its commit
        // and its run's URL; null for a person's call.
        "workload": request.workload_initiator.as_ref().map(|w| w.card()),
        // Whether the workspace's approvers answer it, whoever asked: a
        // surface lists such a request to them (zaru ITEM-2579).
        "answered_by_approvers": request.is_answered_by_approvers(),
        "standing_allow_warning": request.standing_allow_warning(),
    })
}

/// A request's view for its own person: while it waits, with the
/// `connections` its run may act through, by id, for its card to name; empty
/// where its choice names none, and null for a tool of no remote server or a
/// choice that cannot be read.
async fn person_view(state: &ToolApprovalsState, request: &ToolApprovalRequest) -> Value {
    let mut view = request_view(request);
    if request.status == ToolApprovalStatus::Pending {
        let connections = state.runner.connections_of(request).await.map(|ids| {
            ids.iter()
                .map(|id| id.0.to_string())
                .collect::<Vec<String>>()
        });
        view["connections"] = json!(connections);
    }
    view
}

/// A request as the list shows it (AEGIS ADR-126, Status tracking of
/// 2026-12-13): a settled request's `arguments` and `result` are left out,
/// and its card reads them by the request's id when opened.
fn listed_view(request: &ToolApprovalRequest) -> Value {
    as_listed(request_view(request))
}

/// A request's whole view as the list shows it: a settled request (any
/// `status` but `pending`) loses `arguments` and `result`. The CLI's tests
/// serve their lists through this, so they answer as this route does.
pub(crate) fn as_listed(mut view: Value) -> Value {
    let settled =
        view.get("status").and_then(Value::as_str) != Some(ToolApprovalStatus::Pending.as_str());
    if settled {
        if let Some(fields) = view.as_object_mut() {
            fields.remove("arguments");
            fields.remove("result");
        }
    }
    view
}

fn policy_view(policy: &ToolApprovalPolicy) -> Value {
    json!({
        "id": policy.id.to_string(),
        "tool_name": policy.tool_name,
        "binding_id": policy.binding_id,
        "profile_id": policy.profile_id.map(|id| id.to_string()),
        "effect": policy.effect.as_str(),
        "created_at": policy.created_at,
        "created_by": policy.created_by,
    })
}

#[derive(Debug, Deserialize, Default)]
pub(crate) struct ListQuery {
    status: Option<String>,
    limit: Option<String>,
    before: Option<String>,
    only: Option<String>,
}

/// The most requests one page of `GET /v1/tool-approvals` carries.
pub(crate) const MAX_PAGE: usize = 200;

/// `GET /v1/tool-approvals?status=pending`: the caller's requests, newest
/// first (ties by id); an operator's read lists every user's.
///
/// Without `limit` the whole list comes back. With `limit` (1 to 200) at
/// most that many do, and `next` carries the cursor to pass as `before` for
/// the page after, absent on the last page: only that page is read and
/// opened, so a long history costs what one page does.
///
/// `only=state_applies` lists the applies of host states and provider states
/// alone, whose whole reports `GET /v1/tool-approvals/{id}` answers.
pub(crate) async fn list_tool_approvals_handler(
    State(state): State<ToolApprovalsState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    tenant: Option<Extension<TenantId>>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, Refusal> {
    let began = std::time::Instant::now();
    scope_guard.require("tool_approval:read")?;
    let caller = caller(identity.as_deref(), tenant.as_deref())?;
    let service = service(&state)?;
    let status = match query.status.as_deref() {
        None | Some("") => None,
        Some(text) => Some(ToolApprovalStatus::parse(text).ok_or_else(|| {
            refusal(StatusCode::BAD_REQUEST, &format!("Unknown status '{text}'"))
        })?),
    };
    let limit = match query.limit.as_deref() {
        None | Some("") => None,
        Some(text) => match text.parse::<usize>() {
            Ok(n) if (1..=MAX_PAGE).contains(&n) => Some(n),
            _ => {
                return Err(refusal(
                    StatusCode::BAD_REQUEST,
                    &format!("limit must be a whole number from 1 to {MAX_PAGE}"),
                ))
            }
        },
    };
    let before = match query.before.as_deref() {
        None | Some("") => None,
        Some(text) => Some(RequestCursor::parse(text).ok_or_else(|| {
            refusal(
                StatusCode::BAD_REQUEST,
                "before must be a cursor from a page's next",
            )
        })?),
    };
    let state_applies = match query.only.as_deref() {
        None | Some("") => false,
        Some("state_applies") => true,
        Some(_) => return Err(refusal(StatusCode::BAD_REQUEST, "only takes state_applies")),
    };
    // One more than the page, to know whether another follows it.
    let page = RequestPage {
        limit: limit.map(|n| n + 1),
        before,
        state_applies,
    };
    let own = matches!(caller, Caller::User { .. });
    let mut requests = match caller {
        Caller::User { tenant_id, sub } => {
            service
                .listing_for_user(&tenant_id, &sub, status, page)
                .await
        }
        Caller::Operator => service.list_all(status, page).await,
    }
    .map_err(from_service_error)?;
    let next = match limit {
        Some(n) if requests.len() > n => {
            requests.truncate(n);
            requests.last().map(|r| RequestCursor::after(r).to_string())
        }
        _ => None,
    };
    let listed: Vec<Value> = if own {
        futures::future::join_all(requests.iter().map(|r| person_view(&state, r)))
            .await
            .into_iter()
            .map(as_listed)
            .collect()
    } else {
        requests.iter().map(listed_view).collect()
    };
    let mut body = json!({
        "count": requests.len(),
        "requests": listed,
    });
    if let Some(next) = next {
        body["next"] = Value::String(next);
    }
    aegis_orchestrator_core::infrastructure::server_timing::close_handler(began);
    Ok(Json(body))
}

/// `GET /v1/tool-approvals/{id}`: the request, whole, to its own user in
/// its own tenant, by the predicate the list selects by; anyone else is
/// answered 404, as for a request that does not exist, and nothing is
/// opened for them (AEGIS ADR-126, Status tracking of 2026-12-13).
pub(crate) async fn read_tool_approval_handler(
    State(state): State<ToolApprovalsState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    tenant: Option<Extension<TenantId>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, Refusal> {
    scope_guard.require("tool_approval:read")?;
    let (tenant_id, sub) = user(caller(identity.as_deref(), tenant.as_deref())?)?;
    let service = service(&state)?;
    let id = ToolApprovalId::from_string(&id)
        .map_err(|_| refusal(StatusCode::NOT_FOUND, "Not found"))?;
    let request = service
        .get_for_user(id, &tenant_id, &sub)
        .await
        .map_err(from_service_error)?;
    Ok(Json(
        json!({ "request": person_view(&state, &request).await }),
    ))
}

#[derive(Debug, Deserialize)]
pub(crate) struct DecisionBody {
    decision: ToolApprovalDecision,
    /// The person was shown the warning of a standing allow for the
    /// request's tool (the request's `standing_allow_warning`); "always" on
    /// such a tool is refused without it.
    #[serde(default)]
    acknowledged_warning: bool,
}

/// `POST /v1/tool-approvals/{id}/decision` with `{"decision": "once" |
/// "always" | "deny" | "always_deny"}`: the request's own user answers.
pub(crate) async fn decide_tool_approval_handler(
    State(state): State<ToolApprovalsState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    tenant: Option<Extension<TenantId>>,
    claims: Option<Extension<TokenClaims>>,
    Path(id): Path<String>,
    Json(body): Json<DecisionBody>,
) -> Result<Json<Value>, Refusal> {
    scope_guard.require("tool_approval:decide")?;
    let (tenant_id, sub) = user(caller(identity.as_deref(), tenant.as_deref())?)?;
    let service = service(&state)?.clone();
    let id = ToolApprovalId::from_string(&id)
        .map_err(|_| refusal(StatusCode::NOT_FOUND, "Not found"))?;
    let on_the_web =
        claims.as_deref().and_then(|c| c.str_claim("azp")) == Some(state.web_client_id.as_str());
    // In a task of its own: a caller that goes away (a closed page, a proxy's
    // time limit) drops this handler, and with it a call that runs in it.
    let runner = state.runner.clone();
    let running = state.running.begin();
    let deciding = async move {
        // Counted until the call has ended and its result is written.
        let _running = running;
        service
            .decide_signed_in(
                id,
                &tenant_id,
                &sub,
                body.decision,
                body.acknowledged_warning,
                on_the_web,
                runner.as_ref(),
            )
            .await
    };
    let decided = tokio::spawn(deciding.in_current_span())
        .await
        .map_err(|e| {
            tracing::error!(approval_id = %id, error = %e, "An answered approval ended without an outcome");
            refusal(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The approved call stopped before it answered",
            )
        })?
        .map_err(from_service_error)?;
    Ok(Json(json!({ "request": request_view(&decided) })))
}

/// `GET /v1/tool-approval-policies`: the caller's standing choices, each
/// with its `effect` (`allow` or `deny`).
pub(crate) async fn list_tool_approval_policies_handler(
    State(state): State<ToolApprovalsState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    tenant: Option<Extension<TenantId>>,
) -> Result<Json<Value>, Refusal> {
    scope_guard.require("tool_approval:read")?;
    let (tenant_id, sub) = user(caller(identity.as_deref(), tenant.as_deref())?)?;
    let policies = service(&state)?
        .list_policies(&tenant_id, &sub)
        .await
        .map_err(from_service_error)?;
    Ok(Json(json!({
        "count": policies.len(),
        "policies": policies.iter().map(policy_view).collect::<Vec<_>>(),
    })))
}

/// `DELETE /v1/tool-approval-policies/{id}`: revoke a standing choice,
/// allow or deny; the next matching call waits for its user again.
pub(crate) async fn revoke_tool_approval_policy_handler(
    State(state): State<ToolApprovalsState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    tenant: Option<Extension<TenantId>>,
    Path(id): Path<String>,
) -> Result<StatusCode, Refusal> {
    scope_guard.require("tool_approval:decide")?;
    let (tenant_id, sub) = user(caller(identity.as_deref(), tenant.as_deref())?)?;
    let service = service(&state)?;
    let id = ToolApprovalPolicyId::from_string(&id)
        .map_err(|_| refusal(StatusCode::NOT_FOUND, "Not found"))?;
    service
        .revoke_policy(id, &tenant_id, &sub)
        .await
        .map_err(from_service_error)?;
    Ok(StatusCode::NO_CONTENT)
}

fn provider_states(state: &ToolApprovalsState) -> Result<&Arc<ProviderStateService>, Refusal> {
    state.provider_states.as_ref().ok_or_else(|| {
        refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "Provider states are not configured on this node",
        )
    })
}

fn from_provider_error(e: ProviderStateError) -> Refusal {
    if matches!(e, ProviderStateError::NotFound(_)) {
        return refusal(StatusCode::NOT_FOUND, "Not found");
    }
    tracing::error!(error = %e, "Provider read confirmation store failed");
    refusal(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Provider read confirmation store failed",
    )
}

/// `GET /v1/provider-read-confirmations`: the provider registrations whose
/// read tools the caller lets their plans call.
pub(crate) async fn list_read_confirmations_handler(
    State(state): State<ToolApprovalsState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    tenant: Option<Extension<TenantId>>,
) -> Result<Json<Value>, Refusal> {
    scope_guard.require("tool_approval:read")?;
    let (tenant_id, sub) = user(caller(identity.as_deref(), tenant.as_deref())?)?;
    let confirmations = provider_states(&state)?
        .list_read_confirmations(&tenant_id, &sub)
        .await
        .map_err(from_provider_error)?;
    Ok(Json(json!({
        "count": confirmations.len(),
        "confirmations": confirmations,
    })))
}

/// `DELETE /v1/provider-read-confirmations/{id}`: the caller takes their yes
/// back; their next plan through it calls nothing.
pub(crate) async fn withdraw_read_confirmation_handler(
    State(state): State<ToolApprovalsState>,
    scope_guard: ScopeGuard,
    identity: Option<Extension<UserIdentity>>,
    tenant: Option<Extension<TenantId>>,
    Path(id): Path<String>,
) -> Result<StatusCode, Refusal> {
    scope_guard.require("tool_approval:decide")?;
    let (tenant_id, sub) = user(caller(identity.as_deref(), tenant.as_deref())?)?;
    let id = uuid::Uuid::parse_str(&id).map_err(|_| refusal(StatusCode::NOT_FOUND, "Not found"))?;
    provider_states(&state)?
        .withdraw_reads(&tenant_id, &sub, id)
        .await
        .map_err(from_provider_error)?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    //! Driven through the daemon's real authentication stack against the
    //! real service over the in-memory store, with a runner that records the
    //! calls it is asked to run.

    use super::{tool_approvals_router, RunningCalls, ToolApprovalsState};
    use crate::daemon::handlers::test_support::{
        consumer, identity_provider, operator, send, send_with_headers, serve, service_account,
        tenant_user,
    };
    use aegis_orchestrator_core::application::tool_approval_service::{
        ApprovedCallRunner, GateOutcome, GatedCall, ToolApprovalService,
    };
    use aegis_orchestrator_core::domain::agent::AgentId;
    use aegis_orchestrator_core::domain::credential::CredentialBindingId;
    use aegis_orchestrator_core::domain::execution::ExecutionId;
    use aegis_orchestrator_core::domain::iam::{AegisRole, UserIdentity};
    use aegis_orchestrator_core::domain::shared_kernel::TenantId;
    use aegis_orchestrator_core::domain::tool_approval::{
        ApprovalContract, ToolApprovalId, ToolApprovalRequest,
    };
    use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
    use aegis_orchestrator_core::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository;
    use reqwest::Method;
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};

    const SCOPES: &str = "tool_approval:read tool_approval:decide";

    #[derive(Default)]
    struct RecordingRunner {
        ran: Mutex<Vec<(String, Value)>>,
    }

    #[async_trait::async_trait]
    impl ApprovedCallRunner for RecordingRunner {
        async fn run_approved_call(&self, request: &ToolApprovalRequest) -> Result<Value, String> {
            self.ran
                .lock()
                .unwrap()
                .push((request.user_sub.clone(), request.arguments.clone()));
            Ok(json!({"sent": true}))
        }

        async fn connections_of(
            &self,
            request: &ToolApprovalRequest,
        ) -> Option<Vec<CredentialBindingId>> {
            (request.tool_name == "github.push_files")
                .then(|| vec![CredentialBindingId(uuid::Uuid::from_u128(7))])
        }
    }

    /// A call that ends only when it is let go.
    struct SlowRunner {
        started: tokio::sync::Notify,
        go: tokio::sync::Notify,
    }

    #[async_trait::async_trait]
    impl ApprovedCallRunner for SlowRunner {
        async fn run_approved_call(&self, _: &ToolApprovalRequest) -> Result<Value, String> {
            self.started.notify_one();
            self.go.notified().await;
            Ok(json!({"sent": true}))
        }
    }

    /// The person closes the page, or the proxy in front gives up, while the
    /// call they approved runs: it runs to its end and its result is written,
    /// and a stopping daemon waits until then.
    #[tokio::test]
    async fn an_approved_call_runs_to_its_end_after_its_caller_has_gone() {
        let service = Arc::new(ToolApprovalService::new(
            Arc::new(InMemoryToolApprovalRepository::new()),
            Arc::new(EventBus::new(64)),
        ));
        let slow = Arc::new(SlowRunner {
            started: tokio::sync::Notify::new(),
            go: tokio::sync::Notify::new(),
        });
        let running = RunningCalls::default();
        let state = ToolApprovalsState {
            service: Some(service.clone()),
            runner: slow.clone(),
            running: running.clone(),
            provider_states: None,
            web_client_id: "web".into(),
        };
        let known = identity_provider(&[("owner", owner(), SCOPES)]);
        let base = serve(tool_approvals_router(state), Some(known), None).await;
        let id = pending(&service, json!({"mailbox": "b-1"})).await;
        let caller = tokio::spawn(
            reqwest::Client::new()
                .post(format!("{base}/v1/tool-approvals/{id}/decision"))
                .bearer_auth("owner")
                .json(&json!({"decision": "once"}))
                .send(),
        );
        slow.started.notified().await;
        caller.abort();
        let _ = caller.await;
        // Long enough for the server to see the connection close.
        let moment = std::time::Duration::from_millis(300);
        let waited = tokio::time::timeout(moment, running.ended()).await;
        assert!(waited.is_err(), "a stop would not wait for the call");

        slow.go.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(5), running.ended())
            .await
            .expect("the call has ended, and a stop still waits for it");
        let tenant = TenantId::for_consumer_user("owner-sub").unwrap();
        let request = service
            .get_for_user(id, &tenant, "owner-sub")
            .await
            .unwrap();
        assert_eq!(request.result, Some(json!({"sent": true})));
    }

    struct Fixture {
        service: Arc<ToolApprovalService>,
        runner: Arc<RecordingRunner>,
        base: String,
        repo: Arc<InMemoryToolApprovalRepository>,
    }

    async fn fixture(callers: &[(&str, UserIdentity, &str)]) -> Fixture {
        let repo = Arc::new(InMemoryToolApprovalRepository::new());
        let service = Arc::new(ToolApprovalService::new(
            repo.clone(),
            Arc::new(EventBus::new(64)),
        ));
        let runner = Arc::new(RecordingRunner::default());
        let base = serve(
            tool_approvals_router(ToolApprovalsState {
                service: Some(service.clone()),
                runner: runner.clone(),
                running: RunningCalls::default(),
                provider_states: None,
                web_client_id: aegis_orchestrator_core::domain::node_config::DEFAULT_WEB_CLIENT_ID
                    .to_string(),
            }),
            Some(identity_provider(callers)),
            None,
        )
        .await;
        Fixture {
            service,
            runner,
            base,
            repo,
        }
    }

    fn owner() -> UserIdentity {
        consumer("owner-sub")
    }

    async fn pending(service: &ToolApprovalService, args: Value) -> ToolApprovalId {
        pending_in(service, args, None).await
    }

    /// A pending request of the owner's, made in `conversation` when given.
    async fn pending_in(
        service: &ToolApprovalService,
        args: Value,
        conversation: Option<&str>,
    ) -> ToolApprovalId {
        pending_of(service, args, conversation, ExecutionId::new()).await
    }

    /// A pending request of the owner's, made by the run `execution_id`.
    async fn pending_of(
        service: &ToolApprovalService,
        args: Value,
        conversation: Option<&str>,
        execution_id: ExecutionId,
    ) -> ToolApprovalId {
        let tenant = TenantId::for_consumer_user("owner-sub").unwrap();
        let outcome = service
            .gate(GatedCall {
                key_scopes: None,
                workload: None,
                tenant_id: &tenant,
                user_sub: Some("owner-sub"),
                execution_id,
                agent_id: AgentId::new(),
                tool_name: "mail.send",
                arguments: &args,
                security_context_name: "zaru-pro",
                conversation_id: conversation,
                profile_id: None,
                contexts: None,
                contract: ApprovalContract {
                    binding_argument: Some("mailbox".into()),
                    version_argument: None,
                    approval_summary: Some(vec![
                        "mailbox".into(),
                        "to".into(),
                        "subject".into(),
                        "body".into(),
                    ]),
                },
                profile_bounds: &[],
                run_approval: None,
            })
            .await
            .expect("gate");
        match outcome {
            GateOutcome::Pending { result } => {
                ToolApprovalId::from_string(result["approval_id"].as_str().unwrap()).unwrap()
            }
            other => panic!("expected pending, got {other:?}"),
        }
    }

    /// A pending request of the owner's for `tool`, which binds on no
    /// argument.
    async fn pending_tool(service: &ToolApprovalService, tool: &str) -> ToolApprovalId {
        let tenant = TenantId::for_consumer_user("owner-sub").unwrap();
        let outcome = service
            .gate(GatedCall {
                key_scopes: None,
                tenant_id: &tenant,
                user_sub: Some("owner-sub"),
                execution_id: ExecutionId::new(),
                agent_id: AgentId::new(),
                tool_name: tool,
                arguments: &json!({"name": "web"}),
                security_context_name: "zaru-pro",
                conversation_id: None,
                profile_id: None,
                contexts: None,
                contract: ApprovalContract {
                    binding_argument: None,
                    version_argument: None,
                    approval_summary: Some(vec!["name".into()]),
                },
                profile_bounds: &[],
                run_approval: None,
                workload: None,
            })
            .await
            .expect("gate");
        match outcome {
            GateOutcome::Pending { result } => {
                ToolApprovalId::from_string(result["approval_id"].as_str().unwrap()).unwrap()
            }
            other => panic!("expected pending, got {other:?}"),
        }
    }

    /// The tools whose standing allow lets infrastructure change unasked.
    const WARNED: [&str; 3] = [
        "aegis.host_state.apply",
        "aegis.provider_state.apply",
        "aegis.edge.fleet.invoke",
    ];

    /// The tools whose standing allow lets secrets change unasked.
    const WARNED_SECRETS: [&str; 2] = ["aegis.secret.write", "aegis.secret.delete"];

    async fn read(f: &Fixture, id: ToolApprovalId) -> Value {
        let (status, body) = send(
            &f.base,
            &Method::GET,
            &format!("/v1/tool-approvals/{id}"),
            &None,
            Some("owner"),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        body["request"].clone()
    }

    /// A request says whether the workspace's approvers answer it
    /// (`ToolApprovalRequest::is_answered_by_approvers`), read by its id and
    /// in the list: Zaru Web shows such a request to them, whoever asked
    /// (zaru ITEM-2579).
    #[tokio::test]
    async fn a_request_says_whether_the_workspaces_approvers_answer_it() {
        let f = fixture(&[("owner", owner(), SCOPES)]).await;
        let says = |view: Value| view["answered_by_approvers"].clone();
        let own = pending_tool(&f.service, "github.push_files").await;
        assert_eq!(says(read(&f, own).await), json!(false));
        // A change to a secret of a person's own workspace is theirs alone.
        let secret = pending_tool(&f.service, "aegis.secret.write").await;
        assert_eq!(says(read(&f, secret).await), json!(false));
        let review = pending_tool(&f.service, "aegis.environment.enter").await;
        assert_eq!(says(read(&f, review).await), json!(true));

        let (status, body) = send(
            &f.base,
            &Method::GET,
            "/v1/tool-approvals",
            &None,
            Some("owner"),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let requests = body["requests"].as_array().expect("a list");
        let said = |id: ToolApprovalId| {
            requests
                .iter()
                .find(|r| r["id"] == json!(id.to_string()))
                .map(|r| r["answered_by_approvers"].clone())
        };
        assert_eq!(said(review), Some(json!(true)), "{body}");
        assert_eq!(said(own), Some(json!(false)), "{body}");
    }

    /// A request carries the warning every surface shows before granting a
    /// standing allow for its tool: for a tool that changes infrastructure,
    /// and for one that writes or deletes secrets; none for any other.
    #[tokio::test]
    async fn a_request_carries_the_warning_shown_before_a_standing_allow_for_its_tool() {
        let f = fixture(&[("owner", owner(), SCOPES)]).await;
        for tool in WARNED {
            let view = read(&f, pending_tool(&f.service, tool).await).await;
            let warning = view["standing_allow_warning"]
                .as_str()
                .unwrap_or_else(|| panic!("{tool} carries no warning: {view}"));
            for words in [
                &format!("every future {tool} call"),
                "without asking you",
                "Workflow runs follow their manifest, not this choice.",
                "It changes real infrastructure.",
                "We strongly advise approving each call.",
            ] {
                assert!(warning.contains(words), "{tool}: {warning}");
            }
        }
        for (tool, verb) in WARNED_SECRETS.into_iter().zip(["write", "delete"]) {
            let view = read(&f, pending_tool(&f.service, tool).await).await;
            let warning = view["standing_allow_warning"]
                .as_str()
                .unwrap_or_else(|| panic!("{tool} carries no warning: {view}"));
            for words in [
                &format!("every future {tool} call"),
                &format!("{verb} secrets without asking you"),
                "from any conversation or connected client of yours",
                "We strongly advise approving each call.",
            ] {
                assert!(warning.contains(words), "{tool}: {warning}");
            }
        }
        let plain = read(&f, pending(&f.service, json!({"mailbox": "b-1"})).await).await;
        assert_eq!(plain["standing_allow_warning"], Value::Null, "{plain}");
        assert!(
            plain
                .as_object()
                .unwrap()
                .contains_key("standing_allow_warning"),
            "{plain}"
        );
    }

    /// A call that waits names the connections its run may act through, read
    /// by its id and in its person's list; null for a tool that has none, and
    /// nothing once it is answered.
    #[tokio::test]
    async fn a_waiting_call_names_its_connections() {
        let f = fixture(&[("owner", owner(), SCOPES)]).await;
        let named = json!([uuid::Uuid::from_u128(7).to_string()]);
        let id = pending_tool(&f.service, "github.push_files").await;
        assert_eq!(read(&f, id).await["connections"], named);
        let (status, body) = send(
            &f.base,
            &Method::GET,
            "/v1/tool-approvals?status=pending",
            &None,
            Some("owner"),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["requests"][0]["connections"], named, "{body}");

        let other = read(&f, pending_tool(&f.service, "aegis.secret.write").await).await;
        assert_eq!(other.get("connections"), Some(&Value::Null), "{other}");

        let (status, body) = decide(&f, "owner", id, "deny").await;
        assert_eq!(status, 200, "{body}");
        let answered = read(&f, id).await;
        assert_eq!(answered.get("connections"), None, "{answered}");
    }

    /// A secret's write or delete takes a standing allow once its warning was
    /// acknowledged, and the allow lets the next call through unasked: it is
    /// the person's choice to make.
    #[tokio::test]
    async fn a_secret_write_takes_an_acknowledged_standing_allow_that_lets_the_next_call_through() {
        let f = fixture(&[("owner", owner(), SCOPES)]).await;
        let id = pending_tool(&f.service, "aegis.secret.write").await;
        let (status, body) = decide(&f, "owner", id, "always").await;
        assert_eq!(status, 409, "{body}");
        assert_eq!(body["error"], json!("standing_allow_warning"), "{body}");
        let (status, body) = send(
            &f.base,
            &Method::POST,
            &format!("/v1/tool-approvals/{id}/decision"),
            &Some(json!({ "decision": "always", "acknowledged_warning": true })),
            Some("owner"),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(
            body["request"]["status"],
            json!("approved_always"),
            "{body}"
        );

        let tenant = TenantId::for_consumer_user("owner-sub").unwrap();
        let outcome = f
            .service
            .gate(GatedCall {
                key_scopes: None,
                tenant_id: &tenant,
                user_sub: Some("owner-sub"),
                execution_id: ExecutionId::new(),
                agent_id: AgentId::new(),
                tool_name: "aegis.secret.write",
                arguments: &json!({"name": "web"}),
                security_context_name: "zaru-pro",
                conversation_id: None,
                profile_id: None,
                contexts: None,
                contract: ApprovalContract {
                    binding_argument: None,
                    version_argument: None,
                    approval_summary: Some(vec!["name".into()]),
                },
                profile_bounds: &[],
                run_approval: None,
                workload: None,
            })
            .await
            .expect("gate");
        assert!(
            matches!(outcome, GateOutcome::Proceed { .. }),
            "the standing allow did not let the next write through: {outcome:?}"
        );
    }

    /// "always" on a warned tool is granted only once the warning was shown:
    /// without `acknowledged_warning` it is refused with the warning, and the
    /// request still waits, nothing run and no allow written.
    #[tokio::test]
    async fn always_on_an_infrastructure_tool_without_the_acknowledgement_is_refused_and_waits() {
        let f = fixture(&[("owner", owner(), SCOPES)]).await;
        let id = pending_tool(&f.service, "aegis.host_state.apply").await;
        let (status, body) = decide(&f, "owner", id, "always").await;
        assert_eq!(status, 409, "{body}");
        assert_eq!(body["error"], json!("standing_allow_warning"), "{body}");
        let warning = read(&f, id).await["standing_allow_warning"].clone();
        assert_eq!(
            body["message"], warning,
            "the refusal shows the warning: {body}"
        );
        assert_eq!(read(&f, id).await["status"], json!("pending"));
        assert!(f.runner.ran.lock().unwrap().is_empty(), "the call ran");
        let (_, policies) = send(
            &f.base,
            &Method::GET,
            "/v1/tool-approval-policies",
            &None,
            Some("owner"),
        )
        .await;
        assert_eq!(
            policies["policies"],
            json!([]),
            "an allow was written: {policies}"
        );
    }

    #[tokio::test]
    async fn always_on_an_infrastructure_tool_with_the_acknowledgement_writes_the_allow() {
        let f = fixture(&[("owner", owner(), SCOPES)]).await;
        let id = pending_tool(&f.service, "aegis.edge.fleet.invoke").await;
        let (status, body) = send(
            &f.base,
            &Method::POST,
            &format!("/v1/tool-approvals/{id}/decision"),
            &Some(json!({ "decision": "always", "acknowledged_warning": true })),
            Some("owner"),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(
            body["request"]["status"],
            json!("approved_always"),
            "{body}"
        );
        let (_, policies) = send(
            &f.base,
            &Method::GET,
            "/v1/tool-approval-policies",
            &None,
            Some("owner"),
        )
        .await;
        assert_eq!(
            policies["policies"][0]["tool_name"],
            json!("aegis.edge.fleet.invoke"),
            "{policies}"
        );
    }

    /// Only a standing allow is warned: "once" and "deny" answer at once, as
    /// does "always" on a tool that changes no infrastructure.
    #[tokio::test]
    async fn once_deny_and_an_unwarned_always_need_no_acknowledgement() {
        let f = fixture(&[("owner", owner(), SCOPES)]).await;
        for decision in ["once", "deny"] {
            let id = pending_tool(&f.service, "aegis.provider_state.apply").await;
            let (status, body) = decide(&f, "owner", id, decision).await;
            assert_eq!(status, 200, "{decision}: {body}");
        }
        let id = pending(&f.service, json!({"mailbox": "b-1"})).await;
        let (status, body) = decide(&f, "owner", id, "always").await;
        assert_eq!(status, 200, "{body}");
    }

    async fn decide(f: &Fixture, token: &str, id: ToolApprovalId, decision: &str) -> (u16, Value) {
        send(
            &f.base,
            &Method::POST,
            &format!("/v1/tool-approvals/{id}/decision"),
            &Some(json!({ "decision": decision })),
            Some(token),
        )
        .await
    }

    /// The list answers an authenticated caller a `Server-Timing` of the
    /// fixed stage labels and their durations, and nothing else: no header
    /// for a caller with no bearer, and none on a route that did not ask.
    #[tokio::test]
    async fn the_list_answers_its_stages_in_server_timing_to_an_authenticated_caller() {
        let f = fixture(&[("owner", owner(), SCOPES)]).await;
        pending(&f.service, json!({"mailbox": "b-1"})).await;

        let (status, headers, body) = send_with_headers(
            &f.base,
            &Method::GET,
            "/v1/tool-approvals?limit=50",
            &None,
            Some("owner"),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let timing = headers
            .get("server-timing")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let labels: Vec<&str> = timing
            .split(", ")
            .map(|entry| {
                let (label, dur) = entry.split_once(";dur=").unwrap_or((entry, ""));
                assert!(
                    dur.parse::<f64>().is_ok(),
                    "{entry} carries no duration: {timing}"
                );
                label
            })
            .collect();
        for stage in ["auth", "tier", "tenant", "query", "total"] {
            assert!(labels.contains(&stage), "no {stage} in {timing:?}");
        }
        assert!(
            labels
                .iter()
                .all(|l| ["auth", "tier", "tenant", "query", "decrypt", "total"].contains(l)),
            "a label outside the stage set: {timing:?}"
        );

        let (status, headers, _) =
            send_with_headers(&f.base, &Method::GET, "/v1/tool-approvals", &None, None).await;
        assert_eq!(status, 401);
        assert!(
            headers.get("server-timing").is_none(),
            "an unauthenticated caller got timings"
        );

        let (status, headers, body) = send_with_headers(
            &f.base,
            &Method::GET,
            "/v1/tool-approval-policies",
            &None,
            Some("owner"),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert!(
            headers.get("server-timing").is_none(),
            "a route that did not ask got timings"
        );
    }

    /// `limit` pages the list newest first, ties by id: following `next` as
    /// `before` answers every request once, in the whole list's order, with
    /// no `next` on the last page; no `limit` answers the whole list.
    #[tokio::test]
    async fn limit_and_before_page_the_list_and_next_ends_on_the_last_page() {
        use aegis_orchestrator_core::domain::tool_approval::ToolApprovalRepository;
        let f = fixture(&[("owner", owner(), SCOPES)]).await;
        let first = pending(&f.service, json!({"mailbox": "b-1"})).await;
        let template = f.repo.find_request(first).await.unwrap().unwrap();
        let base = template.created_at;
        // Seven more, three of them in one microsecond.
        for ago in [1, 2, 2, 2, 4, 5, 6] {
            let mut request = template.clone();
            request.id = ToolApprovalId::new();
            request.created_at = base - chrono::Duration::microseconds(ago);
            f.repo.insert_request(&request).await.unwrap();
        }
        let get = |query: String| {
            let base = f.base.clone();
            async move {
                send(
                    &base,
                    &Method::GET,
                    &format!("/v1/tool-approvals?{query}"),
                    &None,
                    Some("owner"),
                )
                .await
            }
        };
        let ids = |body: &Value| -> Vec<String> {
            body["requests"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["id"].as_str().unwrap().to_string())
                .collect()
        };

        let (status, whole) = get(String::new()).await;
        assert_eq!(status, 200, "{whole}");
        assert_eq!(whole["count"], 8, "{whole}");
        assert!(
            whole.get("next").is_none(),
            "the whole list answered a next: {whole}"
        );

        let mut paged = Vec::new();
        let mut query = "limit=3".to_string();
        let mut pages = 0;
        loop {
            let (status, body) = get(query.clone()).await;
            assert_eq!(status, 200, "{query}: {body}");
            pages += 1;
            paged.extend(ids(&body));
            match body.get("next").and_then(Value::as_str) {
                Some(next) => query = format!("limit=3&before={next}"),
                None => break,
            }
            assert!(pages < 5, "next never ended");
        }
        assert_eq!(pages, 3, "8 requests at 3 a page took {pages} pages");
        assert_eq!(
            paged,
            ids(&whole),
            "paging skipped, repeated or reordered a request"
        );

        for bad in [
            "limit=0",
            "limit=201",
            "limit=ten",
            "before=yesterday",
            "before=12,not-an-id",
        ] {
            let (status, body) = get(bad.to_string()).await;
            assert_eq!(status, 400, "{bad}: {body}");
        }
    }

    /// zaru ITEM-2060: `only=state_applies` answers the applies of host
    /// states and provider states alone, and a page of them is as long as
    /// `limit` says, however many other calls lie between them.
    #[tokio::test]
    async fn only_state_applies_lists_the_applies_of_states_alone_and_pages_them() {
        use aegis_orchestrator_core::domain::tool_approval::ToolApprovalRepository;
        let f = fixture(&[("owner", owner(), SCOPES)]).await;
        let first = pending(&f.service, json!({"mailbox": "b-1"})).await;
        let template = f.repo.find_request(first).await.unwrap().unwrap();
        let mut applies = Vec::new();
        for (ago, tool) in [
            (1, "aegis.host_state.apply"),
            (2, "mail.send"),
            (3, "aegis.host_state.plan"),
            (4, "aegis.provider_state.apply"),
            (5, "aegis.host_state.apply"),
        ] {
            let mut request = template.clone();
            request.id = ToolApprovalId::new();
            request.tool_name = tool.to_string();
            request.created_at = template.created_at - chrono::Duration::microseconds(ago);
            f.repo.insert_request(&request).await.unwrap();
            if tool.ends_with("_state.apply") {
                applies.push(request.id.to_string());
            }
        }
        let get = |query: String| {
            let base = f.base.clone();
            async move {
                send(
                    &base,
                    &Method::GET,
                    &format!("/v1/tool-approvals?{query}"),
                    &None,
                    Some("owner"),
                )
                .await
            }
        };

        let mut listed = Vec::new();
        let mut query = "only=state_applies&limit=2".to_string();
        let mut lengths = Vec::new();
        loop {
            let (status, body) = get(query).await;
            assert_eq!(status, 200, "{body}");
            let page = body["requests"].as_array().unwrap();
            lengths.push(page.len());
            listed.extend(page.iter().map(|r| r["id"].as_str().unwrap().to_string()));
            match body.get("next").and_then(Value::as_str) {
                Some(next) => query = format!("only=state_applies&limit=2&before={next}"),
                None => break,
            }
            assert!(lengths.len() < 5, "next never ended");
        }
        assert_eq!(listed, applies);
        assert_eq!(lengths, [2, 1]);

        let (status, body) = get("only=mail".to_string()).await;
        assert_eq!(status, 400, "{body}");
    }

    /// ADR-126, Update of 2026-10-07 (2), clause 1: the list answers each
    /// request's conversation, a string, or `null` for a request no
    /// conversation started.
    #[tokio::test]
    async fn the_list_answers_each_requests_conversation_id_or_null() {
        const CONVERSATION: &str = "6c1f0b52-8a3e-4d7b-9f21-0e5d4c3b2a19";
        let f = fixture(&[("owner", owner(), SCOPES)]).await;
        let in_conversation =
            pending_in(&f.service, json!({"mailbox": "b-1"}), Some(CONVERSATION)).await;
        let in_none = pending_in(&f.service, json!({"mailbox": "b-2"}), None).await;

        let (status, body) = send(
            &f.base,
            &Method::GET,
            "/v1/tool-approvals?status=pending",
            &None,
            Some("owner"),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let answered = |id: ToolApprovalId| {
            body["requests"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["id"] == id.to_string())
                .and_then(|r| r.get("conversation_id").cloned())
        };
        assert_eq!(
            (answered(in_conversation), answered(in_none)),
            (Some(json!(CONVERSATION)), Some(Value::Null)),
            "GET /v1/tool-approvals did not answer each request's conversation_id: {body}"
        );
    }

    /// AEGIS ADR-139 N9: the list answers the schedule whose run asked,
    /// by its id and its name, and `null` for both on a request no schedule
    /// started.
    #[tokio::test]
    async fn the_list_answers_each_requests_schedule_and_its_name_or_null() {
        let f = fixture(&[("owner", owner(), SCOPES)]).await;
        let run = ExecutionId::new();
        let schedule = uuid::Uuid::new_v4();
        f.repo
            .bind_run_to_schedule(run, schedule, "Morning digest")
            .await;
        let scheduled = pending_of(&f.service, json!({"mailbox": "b-1"}), None, run).await;
        let unscheduled = pending_in(&f.service, json!({"mailbox": "b-2"}), None).await;

        let (status, body) = send(
            &f.base,
            &Method::GET,
            "/v1/tool-approvals?status=pending",
            &None,
            Some("owner"),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let answered = |id: ToolApprovalId| {
            body["requests"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["id"] == id.to_string())
                .map(|r| (r["schedule_id"].clone(), r["schedule_name"].clone()))
        };
        assert_eq!(
            (answered(scheduled), answered(unscheduled)),
            (
                Some((json!(schedule.to_string()), json!("Morning digest"))),
                Some((Value::Null, Value::Null))
            ),
            "GET /v1/tool-approvals did not answer each request's schedule and its name: {body}"
        );
    }

    struct NoTeams;

    #[async_trait::async_trait]
    impl aegis_orchestrator_core::application::workload_identity_service::TeamManagers for NoTeams {
        async fn manages(&self, _: &TenantId, _: &str) -> anyhow::Result<bool> {
            Ok(false)
        }
    }

    /// AEGIS ADR-164, Update of 2026-12-16, items 3 and 4: a workload's held
    /// call is listed to the workspace's person with its card (the binding,
    /// the commit, the run's URL), takes no "always" answer (409 `each_call`,
    /// with its sentence), is not found by anyone else, and is answered once.
    #[tokio::test]
    async fn a_workloads_call_shows_its_card_and_takes_no_always() {
        use aegis_orchestrator_core::domain::workload_identity_exchange::{
            MachineTokenBinding, WorkloadInitiator,
        };
        let repo = Arc::new(InMemoryToolApprovalRepository::new());
        let service = Arc::new(
            ToolApprovalService::new(repo.clone(), Arc::new(EventBus::new(64)))
                .with_workload_approvers(Arc::new(
                    aegis_orchestrator_core::application::workload_identity_service::RegistryApprovers {
                        managers: Arc::new(NoTeams),
                    },
                )),
        );
        let runner = Arc::new(RecordingRunner::default());
        let base = serve(
            tool_approvals_router(ToolApprovalsState {
                service: Some(service.clone()),
                runner: runner.clone(),
                running: RunningCalls::default(),
                provider_states: None,
                web_client_id: aegis_orchestrator_core::domain::node_config::DEFAULT_WEB_CLIENT_ID
                    .to_string(),
            }),
            Some(identity_provider(&[
                ("owner", owner(), SCOPES),
                ("stranger", consumer("stranger-sub"), SCOPES),
            ])),
            None,
        )
        .await;
        let tenant = TenantId::for_consumer_user("owner-sub").unwrap();
        let workload = WorkloadInitiator {
            binding: MachineTokenBinding {
                id: uuid::Uuid::new_v4(),
                revision: 2,
            },
            issuer: uuid::Uuid::new_v4(),
            src: json!({ "repository": "acme/app", "ref": "refs/heads/main",
                         "sha": "0123abcd", "run_url": "https://github.com/acme/app/actions/runs/42" }),
        };
        let sub = workload.subject(&tenant);
        let args = json!({"mailbox": "b-1"});
        let outcome = service
            .gate(GatedCall {
                key_scopes: None,
                workload: Some(&workload),
                tenant_id: &tenant,
                user_sub: Some(&sub),
                execution_id: ExecutionId::new(),
                agent_id: AgentId::new(),
                tool_name: "mail.send",
                arguments: &args,
                security_context_name: "zaru-pro",
                conversation_id: None,
                profile_id: None,
                contexts: None,
                contract: ApprovalContract {
                    binding_argument: Some("mailbox".into()),
                    version_argument: None,
                    approval_summary: None,
                },
                profile_bounds: &[],
                run_approval: None,
            })
            .await
            .expect("gate");
        let GateOutcome::Pending { result } = outcome else {
            panic!("expected pending, got {outcome:?}");
        };
        let id = result["approval_id"].as_str().unwrap().to_string();

        let (status, body) = send(
            &base,
            &Method::GET,
            "/v1/tool-approvals",
            &None,
            Some("owner"),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["requests"][0]["id"], id, "{body}");
        let card = &body["requests"][0]["workload"];
        assert_eq!(card["binding"]["id"], json!(workload.binding.id), "{body}");
        assert_eq!(card["binding"]["revision"], 2, "{body}");
        assert_eq!(card["sha"], "0123abcd", "{body}");
        assert_eq!(
            card["run_url"], "https://github.com/acme/app/actions/runs/42",
            "{body}"
        );

        let decision = |who: &'static str, decision: &'static str| {
            let base = base.clone();
            let id = id.clone();
            async move {
                send(
                    &base,
                    &Method::POST,
                    &format!("/v1/tool-approvals/{id}/decision"),
                    &Some(json!({ "decision": decision })),
                    Some(who),
                )
                .await
            }
        };
        for always in ["always", "always_deny"] {
            let (status, body) = decision("owner", always).await;
            assert_eq!(status, 409, "{always}: {body}");
            assert_eq!(body["error"], "each_call", "{body}");
            assert_eq!(
                body["message"],
                aegis_orchestrator_core::application::tool_approval_service::WORKLOAD_ANSWERS,
                "{body}"
            );
        }
        let (status, body) = decision("stranger", "once").await;
        assert_eq!(status, 404, "{body}");
        assert!(runner.ran.lock().unwrap().is_empty());
        let (status, body) = decision("owner", "once").await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(runner.ran.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn the_user_lists_and_answers_once_and_a_second_decision_is_409() {
        let f = fixture(&[("owner", owner(), SCOPES)]).await;
        let args =
            json!({"mailbox": "b-1", "to": "x@example.com", "subject": "Hi", "body": "Hello"});
        let id = pending(&f.service, args.clone()).await;

        let (status, body) = send(
            &f.base,
            &Method::GET,
            "/v1/tool-approvals?status=pending",
            &None,
            Some("owner"),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["count"], 1, "{body}");
        assert_eq!(body["requests"][0]["id"], id.to_string());
        assert!(body["requests"][0]["summary"]
            .as_str()
            .unwrap()
            .contains("subject: Hi"));

        let (status, body) = decide(&f, "owner", id, "once").await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["request"]["status"], "approved_once", "{body}");
        assert_eq!(body["request"]["result"], json!({"sent": true}), "{body}");
        assert_eq!(
            *f.runner.ran.lock().unwrap(),
            vec![("owner-sub".to_string(), args)],
            "the stored call ran once, with the stored arguments, as its user"
        );

        let (status, body) = decide(&f, "owner", id, "deny").await;
        assert_eq!(status, 409, "{body}");
        assert_eq!(f.runner.ran.lock().unwrap().len(), 1, "nothing ran again");
    }

    #[tokio::test]
    async fn another_user_gets_404_an_operator_reads_and_cannot_decide() {
        let f = fixture(&[
            ("owner", owner(), SCOPES),
            ("other", consumer("other-sub"), SCOPES),
            ("op", operator(AegisRole::Admin), SCOPES),
            ("svc", service_account(), SCOPES),
        ])
        .await;
        let id = pending(&f.service, json!({"mailbox": "b-1"})).await;

        let (status, body) = decide(&f, "other", id, "once").await;
        assert_eq!(status, 404, "another user's request: {body}");
        let (_, body) = send(
            &f.base,
            &Method::GET,
            "/v1/tool-approvals",
            &None,
            Some("other"),
        )
        .await;
        assert_eq!(body["count"], 0, "another user lists none: {body}");

        let (status, body) = send(
            &f.base,
            &Method::GET,
            "/v1/tool-approvals",
            &None,
            Some("op"),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["count"], 1, "an operator reads every request: {body}");
        let (status, body) = decide(&f, "op", id, "once").await;
        assert_eq!(status, 403, "an operator never answers for a user: {body}");

        let (status, _) = decide(&f, "svc", id, "once").await;
        assert_eq!(status, 403);

        assert!(f.runner.ran.lock().unwrap().is_empty(), "nothing ran");
        let (status, body) = decide(&f, "owner", id, "deny").await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["request"]["status"], "denied");
        assert!(f.runner.ran.lock().unwrap().is_empty(), "deny runs nothing");
    }

    /// AEGIS DEC-73 c14 (CLAUSE-1075; aegis-architecture ITEM-260): an
    /// `aegis:readonly` operator's own session holding
    /// `tool_approval:decide` neither approves nor rejects a tool approval
    /// (403), and nothing runs; the request's own user still answers.
    #[tokio::test]
    async fn an_aegis_readonly_operator_decides_no_tool_approval() {
        let f = fixture(&[
            ("owner", owner(), SCOPES),
            ("ro", operator(AegisRole::Readonly), SCOPES),
        ])
        .await;
        let id = pending(&f.service, json!({"mailbox": "b-1"})).await;
        for decision in ["once", "always", "deny", "always_deny"] {
            let (status, body) = decide(&f, "ro", id, decision).await;
            assert_eq!(status, 403, "readonly {decision}: {body}");
        }
        assert!(f.runner.ran.lock().unwrap().is_empty(), "nothing ran");
        let (status, body) = decide(&f, "owner", id, "once").await;
        assert_eq!(status, 200, "{body}");
    }

    #[tokio::test]
    async fn the_scopes_are_required() {
        let f = fixture(&[
            ("reader", owner(), "tool_approval:read"),
            ("none", owner(), "execution:read"),
        ])
        .await;
        let id = pending(&f.service, json!({})).await;
        let (status, _) = send(
            &f.base,
            &Method::GET,
            "/v1/tool-approvals",
            &None,
            Some("none"),
        )
        .await;
        assert_eq!(status, 403);
        let (status, _) = decide(&f, "reader", id, "once").await;
        assert_eq!(status, 403);
        assert!(f.runner.ran.lock().unwrap().is_empty());
    }

    /// "always_deny" through the route (ADR-126, Update of 2026-10-08 (2),
    /// clauses 2 and 5): the request reads `denied` and nothing runs; the
    /// list answers the policy with `effect: "deny"`; a revoke removes it and
    /// the next call waits for its user again.
    #[tokio::test]
    async fn always_deny_writes_a_deny_policy_the_user_lists_with_its_effect_and_revokes() {
        let f = fixture(&[("owner", owner(), SCOPES)]).await;
        let id = pending(&f.service, json!({"mailbox": "b-1"})).await;
        let mut wrong = Vec::new();

        let (status, body) = decide(&f, "owner", id, "always_deny").await;
        if status != 200 || body["request"]["status"] != "denied" {
            wrong.push(format!("always_deny answered {status} {body}"));
        }
        if !f.runner.ran.lock().unwrap().is_empty() {
            wrong.push("always_deny ran the call".to_string());
        }

        let (_, body) = send(
            &f.base,
            &Method::GET,
            "/v1/tool-approval-policies",
            &None,
            Some("owner"),
        )
        .await;
        if body["count"] != 1 || body["policies"][0]["effect"] != "deny" {
            wrong.push(format!("the list does not answer one deny policy: {body}"));
        }
        if let Some(policy_id) = body["policies"][0]["id"].as_str() {
            let (status, _) = send(
                &f.base,
                &Method::DELETE,
                &format!("/v1/tool-approval-policies/{policy_id}"),
                &None,
                Some("owner"),
            )
            .await;
            if status != 204 {
                wrong.push(format!("the revoke of the deny policy answered {status}"));
            }
        }
        let (_, body) = send(
            &f.base,
            &Method::GET,
            "/v1/tool-approval-policies",
            &None,
            Some("owner"),
        )
        .await;
        if body["count"] != 0 {
            wrong.push(format!(
                "the deny policy is still listed after its revoke: {body}"
            ));
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
        // The next call waits for its user again (`pending` panics otherwise).
        pending(&f.service, json!({"mailbox": "b-1"})).await;
    }

    #[tokio::test]
    async fn always_writes_a_policy_the_user_lists_and_revokes() {
        let f = fixture(&[
            ("owner", owner(), SCOPES),
            ("other", consumer("other-sub"), SCOPES),
        ])
        .await;
        let id = pending(&f.service, json!({"mailbox": "b-1"})).await;
        let (status, body) = decide(&f, "owner", id, "always").await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["request"]["status"], "approved_always");

        let (status, body) = send(
            &f.base,
            &Method::GET,
            "/v1/tool-approval-policies",
            &None,
            Some("owner"),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["count"], 1, "{body}");
        assert_eq!(body["policies"][0]["tool_name"], "mail.send");
        assert_eq!(body["policies"][0]["binding_id"], "b-1");
        assert_eq!(body["policies"][0]["effect"], "allow", "{body}");
        let policy_id = body["policies"][0]["id"].as_str().unwrap().to_string();

        let (status, _) = send(
            &f.base,
            &Method::DELETE,
            &format!("/v1/tool-approval-policies/{policy_id}"),
            &None,
            Some("other"),
        )
        .await;
        assert_eq!(status, 404, "another user cannot revoke it");
        let (status, _) = send(
            &f.base,
            &Method::DELETE,
            &format!("/v1/tool-approval-policies/{policy_id}"),
            &None,
            Some("owner"),
        )
        .await;
        assert_eq!(status, 204);
        let (_, body) = send(
            &f.base,
            &Method::GET,
            "/v1/tool-approval-policies",
            &None,
            Some("owner"),
        )
        .await;
        assert_eq!(body["count"], 0, "{body}");
    }

    /// A request read by its id: `GET /v1/tool-approvals/{id}`.
    async fn read_one(f: &Fixture, token: &str, id: ToolApprovalId) -> (u16, Value) {
        send(
            &f.base,
            &Method::GET,
            &format!("/v1/tool-approvals/{id}"),
            &None,
            Some(token),
        )
        .await
    }

    /// A pending request of `sub`'s in `tenant`.
    async fn pending_for(
        service: &ToolApprovalService,
        tenant: &TenantId,
        sub: &str,
        args: Value,
    ) -> ToolApprovalId {
        let outcome = service
            .gate(GatedCall {
                key_scopes: None,
                workload: None,
                tenant_id: tenant,
                user_sub: Some(sub),
                execution_id: ExecutionId::new(),
                agent_id: AgentId::new(),
                tool_name: "mail.send",
                arguments: &args,
                security_context_name: "zaru-pro",
                conversation_id: None,
                profile_id: None,
                contexts: None,
                contract: ApprovalContract {
                    binding_argument: Some("mailbox".into()),
                    version_argument: None,
                    approval_summary: Some(vec!["mailbox".into(), "subject".into()]),
                },
                profile_bounds: &[],
                run_approval: None,
            })
            .await
            .expect("gate");
        match outcome {
            GateOutcome::Pending { result } => {
                ToolApprovalId::from_string(result["approval_id"].as_str().unwrap()).unwrap()
            }
            other => panic!("expected pending, got {other:?}"),
        }
    }

    /// AEGIS ADR-126, Status tracking of 2026-12-13: the request's own user
    /// reads it whole by its id, arguments and outcome included, settled or
    /// not.
    #[tokio::test]
    async fn the_user_reads_their_request_whole_by_its_id() {
        let f = fixture(&[("owner", owner(), SCOPES)]).await;
        let args =
            json!({"mailbox": "b-1", "to": "x@example.com", "subject": "Hi", "body": "Hello"});
        let id = pending(&f.service, args.clone()).await;

        let (status, body) = read_one(&f, "owner", id).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["request"]["id"], id.to_string(), "{body}");
        assert_eq!(body["request"]["status"], "pending", "{body}");
        assert_eq!(body["request"]["arguments"], args, "{body}");

        let (status, _) = decide(&f, "owner", id, "once").await;
        assert_eq!(status, 200);
        let (status, body) = read_one(&f, "owner", id).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["request"]["status"], "approved_once", "{body}");
        assert_eq!(body["request"]["arguments"], args, "{body}");
        assert_eq!(body["request"]["result"], json!({"sent": true}), "{body}");

        let (status, body) = read_one(&f, "owner", ToolApprovalId::new()).await;
        assert_eq!(status, 404, "a request that does not exist: {body}");
        let (status, body) = send(
            &f.base,
            &Method::GET,
            "/v1/tool-approvals/not-an-id",
            &None,
            Some("owner"),
        )
        .await;
        assert_eq!(status, 404, "an id that is not one: {body}");
    }

    /// Anyone but the request's own user in its own tenant is answered 404,
    /// exactly as for a request that does not exist, so a request's
    /// existence does not leak: another person in the same team tenant,
    /// another tenant's person, and the request's own person while active in
    /// another tenant. The read needs `tool_approval:read`; an operator, who
    /// never answers for a user, and a service account are refused.
    #[tokio::test]
    async fn only_the_requests_own_user_in_its_tenant_reads_it_by_its_id() {
        let f = fixture(&[
            ("owner", owner(), SCOPES),
            ("owner-in-acme", tenant_user("owner-sub", "acme"), SCOPES),
            ("other", consumer("other-sub"), SCOPES),
            ("member-a", tenant_user("member-a", "acme"), SCOPES),
            ("member-b", tenant_user("member-b", "acme"), SCOPES),
            ("no-read", owner(), "tool_approval:decide"),
            ("op", operator(AegisRole::Admin), SCOPES),
            ("svc", service_account(), SCOPES),
        ])
        .await;
        let owners = pending(&f.service, json!({"mailbox": "b-1"})).await;
        let acme = TenantId::from_realm_slug("acme").unwrap();
        let member_bs = pending_for(&f.service, &acme, "member-b", json!({"mailbox": "b-2"})).await;

        let mut answered = Vec::new();
        for (token, id) in [
            ("owner", owners),
            ("member-b", member_bs),
            ("member-a", member_bs),
            ("other", owners),
            ("owner-in-acme", owners),
            ("owner", member_bs),
            ("no-read", owners),
            ("op", owners),
            ("svc", owners),
        ] {
            let (status, body) = read_one(&f, token, id).await;
            if status == 200 {
                assert_eq!(body["request"]["id"], id.to_string(), "{token}: {body}");
            }
            answered.push((token, status));
        }
        assert_eq!(
            answered,
            vec![
                ("owner", 200),
                ("member-b", 200),
                ("member-a", 404),
                ("other", 404),
                ("owner-in-acme", 404),
                ("owner", 404),
                ("no-read", 403),
                ("op", 403),
                ("svc", 403),
            ]
        );
    }

    /// AEGIS ADR-126, Status tracking of 2026-12-13: the list answers a
    /// pending request's arguments, which its open card shows, and leaves
    /// out a settled request's arguments and outcome, which its card reads
    /// by the request's id when opened; the list opens nothing it does not
    /// show.
    #[tokio::test]
    async fn the_list_leaves_out_a_settled_requests_arguments_and_result() {
        let f = fixture(&[("owner", owner(), SCOPES)]).await;
        let waiting_args = json!({"mailbox": "b-1", "subject": "Waiting"});
        let waiting = pending(&f.service, waiting_args.clone()).await;
        let settled = pending(&f.service, json!({"mailbox": "b-1", "subject": "Sent"})).await;
        let (status, _) = decide(&f, "owner", settled, "once").await;
        assert_eq!(status, 200);

        let (status, body) = send(
            &f.base,
            &Method::GET,
            "/v1/tool-approvals",
            &None,
            Some("owner"),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let listed = |id: ToolApprovalId| {
            body["requests"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["id"] == id.to_string())
                .cloned()
                .unwrap_or_else(|| panic!("{id} is not listed: {body}"))
        };
        let waiting_row = listed(waiting);
        assert_eq!(waiting_row["arguments"], waiting_args, "{waiting_row}");
        let settled_row = listed(settled);
        assert_eq!(settled_row["status"], "approved_once", "{settled_row}");
        assert!(
            settled_row["summary"].as_str().unwrap().contains("Sent"),
            "{settled_row}"
        );
        for left_out in ["arguments", "result"] {
            assert!(
                settled_row.get(left_out).is_none(),
                "the list answers a settled request's {left_out}: {settled_row}"
            );
        }
    }

    /// A yes to the tools a provider's plans call is the person's own, given
    /// signed in on the web: a key or a client's token never gives it, and no
    /// standing choice answers it (aegis-architecture ITEM-522).
    #[tokio::test]
    async fn a_yes_to_a_providers_reads_is_given_on_the_web_alone() {
        use crate::daemon::handlers::test_support::identity_provider_with_claims;
        use aegis_orchestrator_core::domain::tool_approval::PROVIDER_READS_TOOL;

        let service = Arc::new(ToolApprovalService::new(
            Arc::new(InMemoryToolApprovalRepository::new()),
            Arc::new(EventBus::new(64)),
        ));
        let runner = Arc::new(RecordingRunner::default());
        let base = serve(
            tool_approvals_router(ToolApprovalsState {
                service: Some(service.clone()),
                runner: runner.clone(),
                running: RunningCalls::default(),
                provider_states: None,
                web_client_id: "web-two".into(),
            }),
            Some(identity_provider_with_claims(&[
                ("web", owner(), SCOPES, json!({ "azp": "web-two" })),
                // The default's name is no web session where another is set.
                (
                    "default",
                    owner(),
                    SCOPES,
                    json!({ "azp": aegis_orchestrator_core::domain::node_config::DEFAULT_WEB_CLIENT_ID }),
                ),
                ("cli", owner(), SCOPES, json!({ "azp": "aegis-cli" })),
                ("unnamed", owner(), SCOPES, json!({})),
                (
                    "other",
                    consumer("other-sub"),
                    SCOPES,
                    json!({ "azp": "web-two" }),
                ),
            ])),
            None,
        )
        .await;
        let id = pending_tool(&service, PROVIDER_READS_TOOL).await;
        let path = format!("/v1/tool-approvals/{id}/decision");
        let decide = |token: &'static str, decision: &'static str| {
            let (base, path) = (base.clone(), path.clone());
            async move {
                send(
                    &base,
                    &Method::POST,
                    &path,
                    &Some(json!({ "decision": decision, "acknowledged_warning": true })),
                    Some(token),
                )
                .await
            }
        };
        for token in ["cli", "default", "unnamed"] {
            let (status, body) = decide(token, "once").await;
            assert_eq!(status, 403, "{token}: {body}");
            assert_eq!(body["error"], "web_only", "{token}: {body}");
        }
        assert_eq!(decide("other", "once").await.0, 404);
        for always in ["always", "always_deny"] {
            let (status, body) = decide("web", always).await;
            assert_eq!(status, 409, "{always}: {body}");
            assert_eq!(body["error"], "each_call", "{always}: {body}");
        }
        assert!(runner.ran.lock().unwrap().is_empty(), "nothing ran yet");

        let (status, body) = decide("web", "once").await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(runner.ran.lock().unwrap().len(), 1);

        // Declining gives nothing away, so any of the person's clients may.
        let declined = pending_tool(&service, PROVIDER_READS_TOOL).await;
        let (status, body) = send(
            &base,
            &Method::POST,
            &format!("/v1/tool-approvals/{declined}/decision"),
            &Some(json!({ "decision": "deny" })),
            Some("cli"),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(runner.ran.lock().unwrap().len(), 1);
    }

    /// A person lists the provider reads they confirmed and takes one back;
    /// another person's is not found.
    #[tokio::test]
    async fn a_person_takes_their_yes_to_a_providers_reads_back() {
        use aegis_orchestrator_core::application::provider_state_service::ProviderStateService;
        use aegis_orchestrator_core::domain::provider_read_confirmation::{
            InMemoryReadConfirmationRepository, OwnServer, ReadGrant,
        };
        use aegis_orchestrator_core::domain::provider_registration::InMemoryProviderRegistrationRepository;
        use aegis_orchestrator_core::domain::provider_state::InMemoryProviderStateRepository;
        use uuid::Uuid;

        let states = Arc::new(
            ProviderStateService::new(
                Arc::new(InMemoryProviderStateRepository::default()),
                Arc::new(InMemoryProviderRegistrationRepository::default()),
            )
            .with_read_confirmations(Arc::new(InMemoryReadConfirmationRepository::default())),
        );
        let tenant = TenantId::for_consumer_user("owner-sub").unwrap();
        let spec = serde_json::from_value(json!({
            "name": "labels", "server": "gh-ab12cd34",
            "kinds": [{ "kind": "label", "mode": "tools", "identity": ["name"],
                        "read": "get_label", "create": "create_label" }],
        }))
        .unwrap();
        let registration = states
            .save_provider(&tenant, spec, "owner-sub")
            .await
            .unwrap();
        let grant = ReadGrant::of(
            &registration,
            OwnServer {
                binding_id: Uuid::from_u128(2),
                label: "Work".into(),
                address: "https://mcp.example.com/".into(),
                template: None,
                secret_replaced_at: None,
            },
        )
        .unwrap();
        states
            .confirm_reads(&tenant, "owner-sub", &grant, Uuid::from_u128(7))
            .await
            .unwrap();
        let base = serve(
            tool_approvals_router(ToolApprovalsState {
                service: None,
                runner: Arc::new(RecordingRunner::default()),
                running: RunningCalls::default(),
                provider_states: Some(states.clone()),
                web_client_id: aegis_orchestrator_core::domain::node_config::DEFAULT_WEB_CLIENT_ID
                    .to_string(),
            }),
            Some(identity_provider(&[
                ("owner", owner(), SCOPES),
                ("other", consumer("other-sub"), SCOPES),
                ("reader", owner(), "tool_approval:read"),
            ])),
            None,
        )
        .await;
        const LIST: &str = "/v1/provider-read-confirmations";
        let (status, body) = send(&base, &Method::GET, LIST, &None, Some("owner")).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["confirmations"][0]["registration"], "labels", "{body}");
        let one = format!(
            "{LIST}/{}",
            body["confirmations"][0]["id"].as_str().unwrap()
        );
        let (_, theirs) = send(&base, &Method::GET, LIST, &None, Some("other")).await;
        assert_eq!(theirs["confirmations"], json!([]));

        for (token, answer) in [
            ("other", 404),
            ("reader", 403),
            ("owner", 204),
            ("owner", 404),
        ] {
            let (status, body) = send(&base, &Method::DELETE, &one, &None, Some(token)).await;
            assert_eq!(status, answer, "{token}: {body}");
        }
        let (_, body) = send(&base, &Method::GET, LIST, &None, Some("owner")).await;
        assert_eq!(body["confirmations"], json!([]));
    }
}

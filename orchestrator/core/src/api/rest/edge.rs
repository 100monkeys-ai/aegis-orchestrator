// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! ADR-117 §F — `/v1/edge/*` REST surface.
//!
//! Endpoints:
//!
//! | Method | Path | Purpose |
//! | --- | --- | --- |
//! | POST   | /v1/edge/enrollment-tokens | Mint an enrollment JWT. |
//! | GET    | /v1/edge/hosts             | List enrolled edges. |
//! | GET    | /v1/edge/hosts/{id}         | Detail. |
//! | PATCH  | /v1/edge/hosts/{id}         | Rename / tag mutation. |
//! | DELETE | /v1/edge/hosts/{id}         | Revoke. |
//! | GET    | /v1/edge/groups            | List groups. |
//! | POST   | /v1/edge/groups            | Create group. |
//! | GET    | /v1/edge/groups/{id}        | Group detail. |
//! | PATCH  | /v1/edge/groups/{id}        | Update selector / pinned. |
//! | DELETE | /v1/edge/groups/{id}        | Delete. |
//! | POST   | /v1/edge/fleet/preview     | Resolve EdgeTarget without dispatch. |
//! | POST   | /v1/edge/fleet/invoke      | Server-streamed per-node dispatch (SSE). |
//! | POST   | /v1/edge/fleet/{id}/cancel  | Cancel a running fleet operation. |
//! | GET    | /v1/edge/fleet/runs        | History (in-memory). |
//! | GET    | /v1/edge/fleet/runs/{id}    | Single run detail. |
//!
//! Effective tenant is resolved per ADR-100 / ADR-111 by
//! `tenant_context_middleware`, which inserts a [`TenantId`] into the request
//! extensions. Handlers obtain it via axum's [`Extension`] extractor — they do
//! NOT read any tenant header directly.

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Extension, Json, Router};

use crate::api::rest::sealed::{route_action, RouteGroup, Routed, SealedToolPipeline};
use crate::domain::iam::{IdentityKind, UserIdentity};

/// Local mirror of the daemon-layer `is_operator` helper. Edge handlers live
/// in `orchestrator-core` rather than `cli`, so they cannot reference the
/// daemon-layer copy. Kept in sync with that helper — both must agree on the
/// definition of "operator" or operator-only branches diverge.
fn is_operator(identity: Option<&UserIdentity>) -> bool {
    matches!(
        identity.map(|i| &i.identity_kind),
        Some(IdentityKind::Operator { .. })
    )
}
use prost_types::Struct;
use serde::{Deserialize, Serialize};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::StreamExt;

use crate::application::edge::dispatch_to_edge::DispatchToEdgeService;
use crate::application::edge::fleet::dispatcher::{FleetDispatcher, FleetInvocation};
use crate::application::edge::fleet::{
    CancelFleetService, EdgeFleetResolver, FleetCancelAuthority,
};
use crate::application::edge::issue_enrollment_token::{EnrollmentCaller, EnrollmentTokenIssuer};
use crate::application::edge::manage_groups::ManageGroupsService;
use crate::application::edge::manage_tags::ManageTagsService;
use crate::application::edge::revoke_edge::RevokeEdgeService;
use crate::domain::cluster::{FailurePolicy, FleetCommandId, FleetDispatchPolicy, FleetMode};
use crate::domain::edge::{EdgeGroupId, EdgeSelector, EdgeTarget};
use crate::domain::shared_kernel::{NodeId, TenantId};
use crate::infrastructure::edge::EdgeConnectionRegistry;

/// Bundle of edge services consumed by the router.
#[derive(Clone)]
pub struct EdgeApiState {
    pub issue_token: Arc<dyn EnrollmentTokenIssuer>,
    pub edge_repo: Arc<dyn crate::domain::edge::EdgeDaemonRepository>,
    pub group_service: Arc<ManageGroupsService>,
    pub tag_service: Arc<ManageTagsService>,
    pub revoke_service: Arc<RevokeEdgeService>,
    pub resolver: Arc<EdgeFleetResolver>,
    pub fleet_dispatcher: Arc<FleetDispatcher>,
    pub fleet_cancel: Arc<CancelFleetService>,
    pub dispatch_service: Arc<DispatchToEdgeService>,
    /// In-memory registry of currently-connected `ConnectEdge` streams.
    /// Used by the host projection to surface a live `connected` flag in
    /// `EdgeHostView` — instant and drift-free, independent of the
    /// `last_heartbeat_at` staleness window.
    pub connection_registry: EdgeConnectionRegistry,
    /// Host state (ADR-157 D2); `None` without a database.
    pub host_states: Option<Arc<crate::application::host_state_service::HostStateService>>,
    /// ADR-157 D11: provider states; None without the database.
    pub provider_states:
        Option<Arc<crate::application::provider_state_service::ProviderStateService>>,
    /// The SEAL pipeline a sealed action request runs (seal-on-rest);
    /// `None` where no tool invocation service runs.
    pub sealed: Option<Arc<dyn SealedToolPipeline>>,
}

/// Mount the `/v1/edge` router.
pub fn router(state: EdgeApiState) -> Router {
    Router::new()
        .route("/v1/edge/enrollment-tokens", post(post_enrollment_token))
        .route("/v1/edge/hosts", get(list_hosts))
        .route(
            "/v1/edge/hosts/{id}",
            get(get_host).patch(patch_host).delete(delete_host),
        )
        .route("/v1/edge/groups", get(list_groups).post(create_group))
        .route(
            "/v1/edge/groups/{id}",
            get(get_group).patch(patch_group).delete(delete_group),
        )
        .route("/v1/edge/spokes", get(list_spokes).post(create_spoke))
        .route("/v1/edge/spokes/{id}", get(get_spoke).delete(delete_spoke))
        .route("/v1/edge/spokes/{id}/bootstrap", post(bootstrap_spoke))
        .route("/v1/edge/daemon-releases", post(release_daemons))
        .route("/v1/edge/rings", get(list_rings).post(declare_ring))
        .route("/v1/edge/rings/{id}", get(get_ring).delete(delete_ring))
        .route("/v1/edge/rings/{id}/moves", get(ring_moves))
        .route("/v1/edge/fleet/preview", post(fleet_preview))
        .route("/v1/edge/fleet/invoke", post(fleet_invoke))
        .route("/v1/edge/fleet/{id}/cancel", post(fleet_cancel))
        .route("/v1/edge/fleet/runs", get(list_runs))
        .route("/v1/edge/fleet/runs/{id}", get(get_run))
        .route(
            "/v1/host-states",
            get(list_host_states).post(create_host_state),
        )
        .route("/v1/host-states/validate", post(validate_host_state))
        .route(
            "/v1/host-states/{name}",
            get(get_host_state)
                .put(update_host_state)
                .delete(archive_host_state),
        )
        .route("/v1/host-states/{name}/plan", post(plan_host_state))
        .route("/v1/host-states/{name}/apply", post(apply_host_state))
        .route(
            "/v1/provider-states",
            get(list_provider_states).post(create_provider_state),
        )
        .route(
            "/v1/provider-states/validate",
            post(validate_provider_state),
        )
        .route(
            "/v1/provider-states/{name}",
            get(get_provider_state)
                .put(update_provider_state)
                .delete(archive_provider_state),
        )
        .route(
            "/v1/provider-registrations",
            get(list_provider_registrations).post(create_provider_registration),
        )
        .route(
            "/v1/provider-registrations/{name}",
            get(get_provider_registration)
                .put(update_provider_registration)
                .delete(remove_provider_registration),
        )
        .route(
            "/v1/host-state-secrets/{*path}",
            get(get_host_state_secret).put(put_host_state_secret),
        )
        .with_state(state)
}

// ── Error envelope ─────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct ApiError {
    status: u16,
    code: String,
    message: String,
}

impl ApiError {
    fn new(status: StatusCode, code: &str, msg: impl Into<String>) -> Self {
        Self {
            status: status.as_u16(),
            code: code.into(),
            message: msg.into(),
        }
    }
    fn unauthorized(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", msg)
    }
    fn forbidden(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, "forbidden", msg)
    }
    fn bad_request(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "bad_request", msg)
    }
    fn internal(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", msg)
    }
    fn not_found(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", msg)
    }
    fn conflict(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, "conflict", msg)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> axum::response::Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (status, Json(self)).into_response()
    }
}

// ── Enrollment tokens ──────────────────────────────────────────────────

#[derive(Deserialize)]
struct IssueTokenRequest {
    issued_to: String,
}

#[derive(Serialize)]
struct IssueTokenResponse {
    // The token and the two strings that carry it. Serialised as the bare
    // strings: this body is how the operator receives the token.
    token: crate::domain::secrets::SensitiveString,
    expires_at: String,
    controller_endpoint: String,
    qr_payload: crate::domain::secrets::SensitiveString,
    command_hint: crate::domain::secrets::SensitiveString,
}

/// `aegis.edge.enrollment.issue` over REST: a SEAL envelope runs the tool's pipeline; a plain
/// body takes the bearer path while the route's group is not enforced.
async fn post_enrollment_token(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> axum::response::Response {
    match route_action(
        s.sealed.as_deref(),
        RouteGroup::Edge,
        "aegis.edge.enrollment.issue",
        &[],
        &body,
    )
    .await
    {
        Routed::Answered(answer) => answer,
        Routed::Plain(body) => match serde_json::from_value::<IssueTokenRequest>(body) {
            Ok(body) => {
                post_enrollment_token_plain(State(s), Extension(tenant), headers, Json(body))
                    .await
                    .into_response()
            }
            Err(e) => {
                ApiError::bad_request(format!("the body could not be read: {e}")).into_response()
            }
        },
    }
}

async fn post_enrollment_token_plain(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    headers: HeaderMap,
    Json(req): Json<IssueTokenRequest>,
) -> Result<Json<IssueTokenResponse>, ApiError> {
    // ADR-117: when this process is a Controller without local signing
    // capability, `issue_token` is a `RelayGrpcEnrollmentTokenIssuer` that
    // calls `NodeClusterService.IssueEnrollmentToken` on the Relay
    // Coordinator. The user's Bearer token is forwarded as gRPC metadata
    // so the Relay's per-handler `validate_grpc_request` authenticates the
    // same `UserIdentity` / `effective_tenant`.
    let bearer = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|s| s.to_string());
    let issued = s
        .issue_token
        .issue(
            &tenant,
            &req.issued_to,
            bearer
                .as_deref()
                .map_or(EnrollmentCaller::Unauthenticated, EnrollmentCaller::Bearer),
        )
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(IssueTokenResponse {
        token: issued.token,
        expires_at: issued.expires_at.to_rfc3339(),
        controller_endpoint: issued.controller_endpoint,
        qr_payload: issued.qr_payload,
        command_hint: issued.command_hint,
    }))
}

// ── Hosts ──────────────────────────────────────────────────────────────

/// Wire-format projection of [`crate::domain::edge::EdgeDaemon`] for the `/v1/edge/hosts` REST
/// surface. Field names mirror Zaru's `EdgeHost` interface in
/// `zaru-client/lib/api/edge.ts` so the proxy is a passthrough — the
/// orchestrator owns the canonical shape.
#[derive(Serialize)]
struct EdgeHostView {
    id: String,
    name: String,
    tenant_id: String,
    status: String,
    /// True iff a `ConnectEdge` bidi stream is currently registered for this
    /// node in `EdgeConnectionRegistry`. Drives the wifi-cross icon in Zaru
    /// directly — instant and drift-free, independent of `last_seen_at`
    /// staleness derivation.
    connected: bool,
    tags: Vec<String>,
    os: String,
    arch: String,
    enrolled_at: String,
    last_seen_at: Option<String>,
}

fn host_view(
    edge: &crate::domain::edge::EdgeDaemon,
    registry: &EdgeConnectionRegistry,
) -> EdgeHostView {
    let display = if edge.display_name.is_empty() {
        // Fallback for rows from before display_name was persisted: short
        // node-id slug so the UI has something stable to render.
        format!("edge-{}", &edge.node_id.to_string()[..8])
    } else {
        edge.display_name.clone()
    };
    EdgeHostView {
        id: edge.node_id.to_string(),
        name: display,
        tenant_id: edge.tenant_id.as_str().to_string(),
        status: format!("{:?}", edge.status).to_lowercase(),
        connected: registry.is_connected(&edge.node_id),
        tags: edge.capabilities.tags.clone(),
        os: edge.capabilities.os.clone(),
        arch: edge.capabilities.arch.clone(),
        enrolled_at: edge.enrolled_at.to_rfc3339(),
        last_seen_at: edge.last_heartbeat_at.map(|t| t.to_rfc3339()),
    }
}

async fn list_hosts(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    identity: Option<Extension<UserIdentity>>,
) -> Result<Json<Vec<EdgeHostView>>, ApiError> {
    // Operator cross-tenant aggregation (ADR-097): each host already
    // carries its `tenant_id` in [`EdgeHostView`].
    let edges = if is_operator(identity.as_ref().map(|e| &e.0)) {
        s.edge_repo
            .list_all()
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?
    } else {
        s.edge_repo
            .list_by_tenant(&tenant)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?
    };
    Ok(Json(
        edges
            .iter()
            .map(|e| host_view(e, &s.connection_registry))
            .collect(),
    ))
}

async fn get_host(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    identity: Option<Extension<UserIdentity>>,
    Path(id): Path<String>,
) -> Result<Json<EdgeHostView>, ApiError> {
    let nid = parse_node_id(&id)?;
    let edge = s
        .edge_repo
        .get(&nid)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .ok_or_else(|| ApiError::not_found("edge"))?;
    // Operator cross-tenant detail fetch (ADR-097): operators bypass the
    // tenant gate; the projection includes the host's own `tenant_id`.
    if !is_operator(identity.as_ref().map(|e| &e.0)) && edge.tenant_id != tenant {
        return Err(ApiError::not_found("edge"));
    }
    Ok(Json(host_view(&edge, &s.connection_registry)))
}

#[derive(Deserialize)]
struct PatchHost {
    /// Operator-mutable display label. Zaru's hosts list and detail page
    /// surface this as the host's name; falls back to `edge-<short>` when
    /// blank.
    name: Option<String>,
    /// Replace-semantics tag update — the supplied array becomes the row's
    /// new tag set. Used by Zaru's `TagEditor`, which sends the final
    /// computed array after each user edit. Mutually exclusive with
    /// `add_tags` / `remove_tags`.
    tags: Option<Vec<String>>,
    add_tags: Option<Vec<String>>,
    remove_tags: Option<Vec<String>>,
}

/// `aegis.edge.host.update` over REST: a SEAL envelope runs the tool's pipeline; a plain
/// body takes the bearer path while the route's group is not enforced.
async fn patch_host(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    match route_action(
        s.sealed.as_deref(),
        RouteGroup::Edge,
        "aegis.edge.host.update",
        &[("node_id", id.as_str())],
        &body,
    )
    .await
    {
        Routed::Answered(answer) => answer,
        Routed::Plain(body) => match serde_json::from_value::<PatchHost>(body) {
            Ok(body) => patch_host_plain(State(s), Extension(tenant), Path(id), Json(body))
                .await
                .into_response(),
            Err(e) => {
                ApiError::bad_request(format!("the body could not be read: {e}")).into_response()
            }
        },
    }
}

async fn patch_host_plain(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Path(id): Path<String>,
    Json(body): Json<PatchHost>,
) -> Result<Json<EdgeHostView>, ApiError> {
    let nid = parse_node_id(&id)?;
    // Replace-semantics `tags` is Zaru's TagEditor's: the client has
    // already computed the final array.
    let edge = s
        .tag_service
        .amend_host(
            &tenant,
            nid,
            crate::application::edge::manage_tags::HostAmendment {
                name: body.name,
                tags: body.tags,
                add_tags: body.add_tags,
                remove_tags: body.remove_tags,
            },
        )
        .await
        .map_err(map_tags_err)?;
    Ok(Json(host_view(&edge, &s.connection_registry)))
}

fn map_tags_err(e: crate::application::edge::manage_tags::ManageTagsError) -> ApiError {
    use crate::application::edge::manage_tags::ManageTagsError;
    match e {
        ManageTagsError::NotFound => ApiError::not_found("edge"),
        ManageTagsError::Repo(msg) => ApiError::internal(msg),
        ManageTagsError::EmptyName => ApiError::bad_request("name must not be empty"),
    }
}

fn map_revoke_err(e: crate::application::edge::revoke_edge::RevokeEdgeError) -> ApiError {
    use crate::application::edge::revoke_edge::RevokeEdgeError;
    match e {
        RevokeEdgeError::NotFound => ApiError::not_found("edge"),
        RevokeEdgeError::Repo(msg) => ApiError::internal(msg),
    }
}

/// `aegis.edge.host.revoke` over REST: a SEAL envelope runs the tool's pipeline; a plain
/// body takes the bearer path while the route's group is not enforced.
async fn delete_host(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    match route_action(
        s.sealed.as_deref(),
        RouteGroup::Edge,
        "aegis.edge.host.revoke",
        &[("node_id", id.as_str())],
        &body,
    )
    .await
    {
        Routed::Answered(answer) => answer,
        Routed::Plain(_) => delete_host_plain(State(s), Extension(tenant), Path(id))
            .await
            .into_response(),
    }
}

async fn delete_host_plain(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let nid = parse_node_id(&id)?;
    s.revoke_service
        .revoke(&tenant, nid)
        .await
        .map_err(map_revoke_err)?;
    Ok(StatusCode::NO_CONTENT)
}

// ── Groups ─────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct CreateGroup {
    name: String,
    selector: EdgeSelector,
    #[serde(default)]
    pinned_members: Vec<String>,
    created_by: String,
}

#[derive(Serialize)]
struct GroupView {
    id: String,
    name: String,
    tenant_id: String,
    selector: EdgeSelector,
    pinned_members: Vec<String>,
    created_by: String,
    created_at: String,
}

fn group_view(g: &crate::domain::edge::EdgeGroup) -> GroupView {
    GroupView {
        id: g.id.to_string(),
        name: g.name.clone(),
        tenant_id: g.tenant_id.as_str().to_string(),
        selector: g.selector.clone(),
        pinned_members: g.pinned_members.iter().map(|n| n.to_string()).collect(),
        created_by: g.created_by.clone(),
        created_at: g.created_at.to_rfc3339(),
    }
}

/// `aegis.edge.group.create` over REST: a SEAL envelope runs the tool's pipeline; a plain
/// body takes the bearer path while the route's group is not enforced.
async fn create_group(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    match route_action(
        s.sealed.as_deref(),
        RouteGroup::Edge,
        "aegis.edge.group.create",
        &[],
        &body,
    )
    .await
    {
        Routed::Answered(answer) => answer,
        Routed::Plain(body) => match serde_json::from_value::<CreateGroup>(body) {
            Ok(body) => create_group_plain(State(s), Extension(tenant), Json(body))
                .await
                .into_response(),
            Err(e) => {
                ApiError::bad_request(format!("the body could not be read: {e}")).into_response()
            }
        },
    }
}

async fn create_group_plain(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Json(req): Json<CreateGroup>,
) -> Result<Json<GroupView>, ApiError> {
    let pinned: Vec<NodeId> = req
        .pinned_members
        .iter()
        .filter_map(|s| NodeId::from_string(s).ok())
        .collect();
    let group = s
        .group_service
        .create(tenant, req.name, req.selector, pinned, req.created_by)
        .await
        .map_err(map_group_err)?;
    Ok(Json(group_view(&group)))
}

async fn list_groups(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    identity: Option<Extension<UserIdentity>>,
) -> Result<Json<Vec<GroupView>>, ApiError> {
    // Operator cross-tenant aggregation (ADR-097): bypass `group_service.list`
    // (tenant-scoped) and use `list_all_unscoped`. Each group carries its
    // own `tenant_id` in the projection.
    let gs = if is_operator(identity.as_ref().map(|e| &e.0)) {
        s.group_service
            .list_all_unscoped()
            .await
            .map_err(map_group_err)?
    } else {
        s.group_service.list(&tenant).await.map_err(map_group_err)?
    };
    Ok(Json(gs.iter().map(group_view).collect()))
}

async fn get_group(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    identity: Option<Extension<UserIdentity>>,
    Path(id): Path<String>,
) -> Result<Json<GroupView>, ApiError> {
    let gid =
        EdgeGroupId(uuid::Uuid::parse_str(&id).map_err(|e| ApiError::bad_request(e.to_string()))?);
    if is_operator(identity.as_ref().map(|e| &e.0)) {
        // Operator cross-tenant detail fetch (ADR-097): bypass the
        // service-layer tenant gate.
        let g = s
            .group_service
            .get_unscoped(gid)
            .await
            .map_err(map_group_err)?;
        return Ok(Json(group_view(&g)));
    }
    let g = s
        .group_service
        .get(&tenant, gid)
        .await
        .map_err(map_group_err)?;
    Ok(Json(group_view(&g)))
}

#[derive(Deserialize)]
struct PatchGroup {
    name: Option<String>,
    selector: Option<EdgeSelector>,
    pinned_members: Option<Vec<String>>,
}

/// `aegis.edge.group.update` over REST: a SEAL envelope runs the tool's pipeline; a plain
/// body takes the bearer path while the route's group is not enforced.
async fn patch_group(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    match route_action(
        s.sealed.as_deref(),
        RouteGroup::Edge,
        "aegis.edge.group.update",
        &[("group_id", id.as_str())],
        &body,
    )
    .await
    {
        Routed::Answered(answer) => answer,
        Routed::Plain(body) => match serde_json::from_value::<PatchGroup>(body) {
            Ok(body) => patch_group_plain(State(s), Extension(tenant), Path(id), Json(body))
                .await
                .into_response(),
            Err(e) => {
                ApiError::bad_request(format!("the body could not be read: {e}")).into_response()
            }
        },
    }
}

async fn patch_group_plain(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Path(id): Path<String>,
    Json(body): Json<PatchGroup>,
) -> Result<Json<GroupView>, ApiError> {
    let gid =
        EdgeGroupId(uuid::Uuid::parse_str(&id).map_err(|e| ApiError::bad_request(e.to_string()))?);
    let pinned = body.pinned_members.map(|p| {
        p.iter()
            .filter_map(|s| NodeId::from_string(s).ok())
            .collect()
    });
    let updated = s
        .group_service
        .amend(&tenant, gid, body.name, body.selector, pinned)
        .await
        .map_err(map_group_err)?;
    Ok(Json(group_view(&updated)))
}

/// `aegis.edge.group.delete` over REST: a SEAL envelope runs the tool's pipeline; a plain
/// body takes the bearer path while the route's group is not enforced.
async fn delete_group(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    match route_action(
        s.sealed.as_deref(),
        RouteGroup::Edge,
        "aegis.edge.group.delete",
        &[("group_id", id.as_str())],
        &body,
    )
    .await
    {
        Routed::Answered(answer) => answer,
        Routed::Plain(_) => delete_group_plain(State(s), Extension(tenant), Path(id))
            .await
            .into_response(),
    }
}

async fn delete_group_plain(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let gid =
        EdgeGroupId(uuid::Uuid::parse_str(&id).map_err(|e| ApiError::bad_request(e.to_string()))?);
    s.group_service
        .delete(&tenant, gid)
        .await
        .map_err(map_group_err)?;
    Ok(StatusCode::NO_CONTENT)
}

fn map_group_err(e: crate::application::edge::manage_groups::ManageGroupError) -> ApiError {
    use crate::application::edge::manage_groups::ManageGroupError;
    match e {
        ManageGroupError::Exists => ApiError::conflict("group exists"),
        ManageGroupError::NotFound => ApiError::not_found("group"),
        ManageGroupError::CrossTenant => ApiError::not_found("group"),
        ManageGroupError::Other(e) => ApiError::internal(e.to_string()),
    }
}

// ── Fleet ──────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct FleetTargetSpec {
    target: EdgeTarget,
}

#[derive(Serialize)]
struct FleetPreview {
    resolved: Vec<String>,
}

async fn fleet_preview(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Json(req): Json<FleetTargetSpec>,
) -> Result<Json<FleetPreview>, ApiError> {
    let resolved = s
        .resolver
        .resolve(&tenant, &req.target)
        .await
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    Ok(Json(FleetPreview {
        resolved: resolved.into_iter().map(|n| n.to_string()).collect(),
    }))
}

#[derive(Deserialize)]
struct FleetInvokeRequest {
    target: EdgeTarget,
    tool_name: String,
    args: serde_json::Value,
    security_context_name: String,
    #[serde(default)]
    user_security_token: String,
    mode: Option<String>,
    batch: Option<usize>,
    max_concurrency: Option<usize>,
    failure_policy: Option<String>,
    stop_after: Option<usize>,
    require_min_targets: Option<usize>,
    deadline_secs: Option<u64>,
}

/// `aegis.edge.fleet.invoke` over REST: a SEAL envelope runs the tool's pipeline; a plain
/// body takes the bearer path while the route's group is not enforced.
async fn fleet_invoke(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> axum::response::Response {
    match route_action(
        s.sealed.as_deref(),
        RouteGroup::Edge,
        "aegis.edge.fleet.invoke",
        &[],
        &body,
    )
    .await
    {
        Routed::Answered(answer) => answer,
        Routed::Plain(body) => match serde_json::from_value::<FleetInvokeRequest>(body) {
            Ok(body) => fleet_invoke_plain(State(s), Extension(tenant), headers, Json(body))
                .await
                .into_response(),
            Err(e) => {
                ApiError::bad_request(format!("the body could not be read: {e}")).into_response()
            }
        },
    }
}

async fn fleet_invoke_plain(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    headers: HeaderMap,
    Json(req): Json<FleetInvokeRequest>,
) -> Result<Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>>, ApiError> {
    let resolved = s
        .resolver
        .resolve(&tenant, &req.target)
        .await
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let policy = build_policy(&req)?;
    let args_struct: Struct = crate::application::edge::json_value_to_prost_struct(req.args)
        .map_err(|e| ApiError::bad_request(format!("args must be JSON object: {e}")))?;
    let inv = FleetInvocation {
        fleet_command_id: FleetCommandId::new(),
        tenant_id: tenant.clone(),
        tool_name: req.tool_name,
        args: args_struct,
        security_context_name: req.security_context_name.clone(),
        // The edge checks that the inner envelope names the same context
        // as the command and carries the caller's token: the caller's own
        // bearer unless the request names one.
        user_seal_envelope: crate::infrastructure::aegis_cluster_proto::SealEnvelope {
            user_security_token: if req.user_security_token.is_empty() {
                bearer(&headers).unwrap_or_default()
            } else {
                req.user_security_token
            },
            tenant_id: tenant.as_str().to_string(),
            security_context_name: req.security_context_name,
            payload: None,
            signature: vec![],
        },
        resolved,
        policy,
    };
    let rx = s.fleet_dispatcher.clone().spawn(inv);
    let stream = ReceiverStream::new(rx).map(|ev| {
        Ok::<_, Infallible>(
            Event::default()
                .json_data(&ev)
                .unwrap_or_else(|_| Event::default().data("{}")),
        )
    });
    Ok(Sse::new(stream).keep_alive(KeepAlive::default().interval(Duration::from_secs(15))))
}

fn build_policy(req: &FleetInvokeRequest) -> Result<FleetDispatchPolicy, ApiError> {
    let mode = match req.mode.as_deref() {
        Some("parallel") => FleetMode::Parallel,
        Some("rolling") => FleetMode::Rolling {
            batch: req.batch.unwrap_or(1).max(1),
        },
        _ => FleetMode::Sequential,
    };
    let failure_policy = match req.failure_policy.as_deref() {
        Some("continue") => FailurePolicy::ContinueOnError,
        Some("stop-after") => FailurePolicy::StopAfter(req.stop_after.unwrap_or(1)),
        _ => FailurePolicy::FailFast,
    };
    Ok(FleetDispatchPolicy {
        mode,
        max_concurrency: req.max_concurrency,
        failure_policy,
        require_min_targets: req.require_min_targets,
        per_target_deadline: Duration::from_secs(req.deadline_secs.unwrap_or(60)),
    })
}

/// Cancel a fleet command. Only the tenant that invoked it, or an
/// operator whose role may write, may cancel it (ADR-117 §F; ADR-073 §3e,
/// §12); anyone else is answered as for a command that does not exist.
/// `aegis.edge.fleet.cancel` over REST: a SEAL envelope runs the tool's pipeline; a plain
/// body takes the bearer path while the route's group is not enforced.
async fn fleet_cancel(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    identity: Option<Extension<UserIdentity>>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    match route_action(
        s.sealed.as_deref(),
        RouteGroup::Edge,
        "aegis.edge.fleet.cancel",
        &[("fleet_command_id", id.as_str())],
        &body,
    )
    .await
    {
        Routed::Answered(answer) => answer,
        Routed::Plain(_) => fleet_cancel_plain(State(s), Extension(tenant), identity, Path(id))
            .await
            .into_response(),
    }
}

async fn fleet_cancel_plain(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    identity: Option<Extension<UserIdentity>>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let Some(Extension(identity)) = identity.as_ref() else {
        return Err(ApiError::unauthorized("Authentication required"));
    };
    let Some(authority) = FleetCancelAuthority::for_identity(&identity.identity_kind, &tenant)
    else {
        return Err(ApiError::forbidden("Operator or Admin role required"));
    };
    let fleet_id = FleetCommandId(
        uuid::Uuid::parse_str(&id).map_err(|e| ApiError::bad_request(e.to_string()))?,
    );
    let cancelled = s.fleet_cancel.cancel(fleet_id, authority).await;
    if cancelled {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::not_found("fleet command"))
    }
}

#[derive(Serialize, Default)]
struct EmptyList {
    runs: Vec<()>,
}

async fn list_runs(
    State(_s): State<EdgeApiState>,
    Extension(_tenant): Extension<TenantId>,
    _q: Query<std::collections::HashMap<String, String>>,
) -> Json<EmptyList> {
    // ADR-117 v1: fleet runs are transient (in-memory). History persistence
    // is out of scope for the orchestrator core; observability tooling
    // reconstructs runs from EdgeCommandDispatched / FleetCommand* events.
    Json(EmptyList::default())
}

async fn get_run(
    State(_s): State<EdgeApiState>,
    Extension(_tenant): Extension<TenantId>,
    Path(_id): Path<String>,
) -> Result<Json<EmptyList>, ApiError> {
    Err(ApiError::not_found(
        "fleet run history not retained server-side",
    ))
}

// ── Helpers ────────────────────────────────────────────────────────────

fn parse_node_id(s: &str) -> Result<NodeId, ApiError> {
    NodeId::from_string(s).map_err(|e| ApiError::bad_request(e.to_string()))
}

// ── Tests ──────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    //! Regression tests for the tenant-extraction contract.
    //!
    //! Bug: the edge handlers used to read a `X-Effective-Tenant` header
    //! invented locally in `edge.rs`. The rest of the orchestrator (per
    //! ADR-100 / ADR-111) injects a `TenantId` into request extensions via
    //! `tenant_context_middleware`, and clients send `X-Tenant-Id`. The
    //! divergence caused real browser requests to fail with
    //! `400 missing X-Effective-Tenant`. These tests assert the new
    //! contract: handlers consume the resolved tenant via
    //! `Extension<TenantId>` and never look at headers themselves.
    use super::*;
    use crate::application::edge::dispatch_to_edge::DispatchToEdgeService;
    use crate::application::edge::fleet::dispatcher::FleetDispatcher;
    use crate::application::edge::fleet::registry::FleetRegistry;
    use crate::application::edge::fleet::{CancelFleetService, EdgeFleetResolver};
    use crate::application::edge::issue_enrollment_token::{
        EnrollmentTokenIssuer, IssueEnrollmentToken, IssuedEnrollmentToken,
    };
    use crate::application::edge::manage_groups::ManageGroupsService;
    use crate::application::edge::manage_tags::ManageTagsService;
    use crate::application::edge::revoke_edge::RevokeEdgeService;
    use crate::domain::cluster::NodePeerStatus;
    use crate::domain::edge::{
        EdgeDaemon, EdgeDaemonRepository, EdgeGroup, EdgeGroupId, EdgeGroupRepoError,
        EdgeGroupRepository,
    };
    use crate::domain::shared_kernel::TenantId;
    use crate::infrastructure::edge::EdgeConnectionRegistry;
    use crate::infrastructure::secrets_manager::TestSecretStore;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use axum::middleware::{from_fn, Next};
    use tower::ServiceExt;

    // Stub edge repository — list_by_tenant returns empty so list_hosts succeeds.
    struct StubEdgeRepo;
    #[async_trait::async_trait]
    impl EdgeDaemonRepository for StubEdgeRepo {
        async fn update_public_key(
            &self,
            _: &crate::domain::shared_kernel::NodeId,
            _: &[u8],
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn upsert(&self, _edge: &EdgeDaemon) -> anyhow::Result<()> {
            Ok(())
        }
        async fn get(&self, _node_id: &NodeId) -> anyhow::Result<Option<EdgeDaemon>> {
            Ok(None)
        }
        async fn list_by_tenant(&self, _tenant_id: &TenantId) -> anyhow::Result<Vec<EdgeDaemon>> {
            Ok(vec![])
        }
        async fn list_all(&self) -> anyhow::Result<Vec<EdgeDaemon>> {
            Ok(vec![])
        }
        async fn update_status(
            &self,
            _node_id: &NodeId,
            _status: NodePeerStatus,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn record_heartbeat(&self, _node_id: &NodeId) -> anyhow::Result<()> {
            Ok(())
        }
        async fn update_tags(&self, _node_id: &NodeId, _tags: &[String]) -> anyhow::Result<()> {
            Ok(())
        }
        async fn update_display_name(
            &self,
            _node_id: &NodeId,
            _display_name: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn update_capabilities(
            &self,
            _node_id: &NodeId,
            _capabilities: &crate::domain::edge::EdgeCapabilities,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn delete(&self, _node_id: &NodeId) -> anyhow::Result<()> {
            Ok(())
        }
    }

    struct StubGroupRepo;
    #[async_trait::async_trait]
    impl EdgeGroupRepository for StubGroupRepo {
        async fn create(&self, _group: &EdgeGroup) -> Result<(), EdgeGroupRepoError> {
            Ok(())
        }
        async fn get(&self, _id: &EdgeGroupId) -> Result<Option<EdgeGroup>, EdgeGroupRepoError> {
            Ok(None)
        }
        async fn list_by_tenant(
            &self,
            _tenant_id: &TenantId,
        ) -> Result<Vec<EdgeGroup>, EdgeGroupRepoError> {
            Ok(vec![])
        }
        async fn list_all(&self) -> Result<Vec<EdgeGroup>, EdgeGroupRepoError> {
            Ok(vec![])
        }
        async fn update(&self, _group: &EdgeGroup) -> Result<(), EdgeGroupRepoError> {
            Ok(())
        }
        async fn delete(&self, _id: &EdgeGroupId) -> Result<(), EdgeGroupRepoError> {
            Ok(())
        }
    }

    fn build_state() -> EdgeApiState {
        let edge_repo: Arc<dyn EdgeDaemonRepository> = Arc::new(StubEdgeRepo);
        let group_repo: Arc<dyn EdgeGroupRepository> = Arc::new(StubGroupRepo);
        let conn_registry = EdgeConnectionRegistry::new();
        let fleet_registry = FleetRegistry::new();
        let secret_store = Arc::new(TestSecretStore::new());

        let issue_token: Arc<dyn EnrollmentTokenIssuer> = Arc::new(IssueEnrollmentToken::new(
            secret_store,
            "test-issuer".into(),
            "test-controller:443".into(),
            "test-key".into(),
        ));
        let group_service = Arc::new(ManageGroupsService::new(group_repo.clone()));
        let tag_service = Arc::new(ManageTagsService::new(edge_repo.clone()));
        let revoke_service = Arc::new(RevokeEdgeService::new(
            edge_repo.clone(),
            conn_registry.clone(),
        ));
        let resolver = Arc::new(EdgeFleetResolver::new(
            edge_repo.clone(),
            group_repo.clone(),
            conn_registry.clone(),
            Arc::new(crate::domain::edge_spoke::InMemorySpokeRepository::default()),
        ));
        let dispatch_service = Arc::new(DispatchToEdgeService::new(
            edge_repo.clone(),
            conn_registry.clone(),
        ));
        let fleet_dispatcher = Arc::new(FleetDispatcher::new(
            dispatch_service.clone(),
            fleet_registry.clone(),
        ));
        let fleet_cancel = Arc::new(CancelFleetService::new(
            fleet_registry,
            conn_registry.clone(),
        ));

        EdgeApiState {
            issue_token,
            edge_repo,
            group_service,
            tag_service,
            revoke_service,
            resolver,
            fleet_dispatcher,
            fleet_cancel,
            dispatch_service,
            connection_registry: conn_registry,
            host_states: None,
            provider_states: None,
            sealed: None,
        }
    }

    /// Wrap the edge router with a synthetic middleware that mirrors
    /// `tenant_context_middleware`'s observable contract: when (and only when)
    /// a request arrives carrying `X-Tenant-Id`, insert a `TenantId` into
    /// request extensions. This isolates the test from the full IAM stack
    /// while still exercising the *integration* point that previously broke.
    fn router_under_tenant_extension_layer() -> Router {
        let state = build_state();
        router(state).layer(from_fn(
            |req: axum::extract::Request, next: Next| async move {
                let tenant = req
                    .headers()
                    .get("X-Tenant-Id")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| TenantId::new(s).ok());
                let mut req = req;
                if let Some(t) = tenant {
                    req.extensions_mut().insert(t);
                }
                next.run(req).await
            },
        ))
    }

    #[tokio::test]
    async fn list_hosts_succeeds_with_x_tenant_id_header() {
        // GIVEN the edge router behind a tenant-injection middleware that
        // mirrors tenant_context_middleware's contract,
        // WHEN a request arrives with `X-Tenant-Id` (the canonical header
        // from zaru-client and ADR-100 service-account delegation),
        // THEN the handler must succeed — proving it consumes the resolved
        // tenant from request extensions, NOT a hand-rolled
        // `X-Effective-Tenant` header.
        let app = router_under_tenant_extension_layer();
        let req = HttpRequest::builder()
            .method("GET")
            .uri("/v1/edge/hosts")
            .header("X-Tenant-Id", "t-consumer")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "list_hosts must succeed when TenantId is supplied via Extension; \
             a 400 here means edge.rs has regressed to reading X-Effective-Tenant"
        );
    }

    #[tokio::test]
    async fn list_runs_succeeds_with_x_tenant_id_header() {
        let app = router_under_tenant_extension_layer();
        let req = HttpRequest::builder()
            .method("GET")
            .uri("/v1/edge/fleet/runs")
            .header("X-Tenant-Id", "t-consumer")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn missing_tenant_extension_does_not_emit_legacy_400() {
        // The middleware contract is: if no tenant is resolvable, the
        // *middleware* short-circuits the request — handlers never observe
        // missing-tenant. With the synthetic middleware in this test, no
        // injection happens when X-Tenant-Id is absent, and the handler's
        // `Extension<TenantId>` extractor must fail with axum's standard
        // 500 — NOT the legacy hand-rolled 400 / "missing X-Effective-Tenant"
        // body that the bug emitted.
        let app = router_under_tenant_extension_layer();
        let req = HttpRequest::builder()
            .method("GET")
            .uri("/v1/edge/hosts")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let body_str = String::from_utf8_lossy(&body);
        assert!(
            !body_str.contains("X-Effective-Tenant"),
            "response must not reference the obsolete X-Effective-Tenant \
             header (got status={status}, body={body_str})"
        );
        assert_ne!(
            status,
            StatusCode::BAD_REQUEST,
            "handler must not emit a hand-rolled 400 for missing tenant — \
             the middleware owns that failure mode"
        );
    }

    /// Regression: ADR-117 path rename. The legacy `/api/edge/*` namespace
    /// was renamed to `/v1/edge/*` to align with the rest of the
    /// orchestrator REST surface. A request to the old path MUST 404.
    #[tokio::test]
    async fn legacy_api_edge_path_returns_404() {
        let app = router_under_tenant_extension_layer();
        let req = HttpRequest::builder()
            .method("GET")
            .uri("/api/edge/hosts")
            .header("X-Tenant-Id", "t-consumer")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "legacy /api/edge/* must not be mounted; only /v1/edge/* is canonical"
        );
    }

    /// Regression: ADR-117 SaaS topology. When the core orchestrator runs
    /// alongside a Relay Coordinator (which holds the OpenBao signing
    /// capability), the enrollment-token endpoint MUST proxy to the Relay
    /// rather than attempt to sign locally. This test wires a stub proxy
    /// issuer into `EdgeApiState` and asserts the handler dispatches to it
    /// (forwarding the Bearer token + tenant for IAM continuity on the
    /// Relay side).
    #[tokio::test]
    async fn enrollment_token_handler_dispatches_to_configured_issuer() {
        use std::sync::Mutex;

        struct CapturingIssuer {
            captured: Mutex<Option<(String, String, Option<String>)>>,
        }
        #[async_trait::async_trait]
        impl EnrollmentTokenIssuer for CapturingIssuer {
            async fn issue(
                &self,
                tenant: &TenantId,
                issued_to_sub: &str,
                caller: EnrollmentCaller<'_>,
            ) -> anyhow::Result<IssuedEnrollmentToken> {
                let bearer = match caller {
                    EnrollmentCaller::Bearer(token) => Some(token.to_string()),
                    _ => None,
                };
                *self.captured.lock().unwrap() = Some((
                    tenant.as_str().to_string(),
                    issued_to_sub.to_string(),
                    bearer,
                ));
                Ok(IssuedEnrollmentToken {
                    token: "stub-token".into(),
                    expires_at: chrono::Utc::now(),
                    controller_endpoint: "relay.myzaru.com:443".into(),
                    qr_payload: "aegis edge enroll stub-token".into(),
                    command_hint: "aegis edge enroll stub-token".into(),
                })
            }
        }

        let issuer = Arc::new(CapturingIssuer {
            captured: Mutex::new(None),
        });
        let mut state = build_state();
        state.issue_token = issuer.clone();
        let app = router(state).layer(from_fn(
            |req: axum::extract::Request, next: Next| async move {
                let tenant = req
                    .headers()
                    .get("X-Tenant-Id")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| TenantId::new(s).ok());
                let mut req = req;
                if let Some(t) = tenant {
                    req.extensions_mut().insert(t);
                }
                next.run(req).await
            },
        ));

        let req = HttpRequest::builder()
            .method("POST")
            .uri("/v1/edge/enrollment-tokens")
            .header("X-Tenant-Id", "t-consumer")
            .header("Authorization", "Bearer caller-jwt")
            .header("Content-Type", "application/json")
            .body(Body::from(r#"{"issued_to":"alice"}"#))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // The operator receives the token in this body: its wire form is
        // pinned (expires_at is the clock, so it is checked for presence).
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let mut v: serde_json::Value = serde_json::from_slice(&body).expect("json body");
        assert!(v["expires_at"].is_string(), "expires_at missing: {v}");
        v.as_object_mut().unwrap().remove("expires_at");
        assert_eq!(
            v,
            serde_json::json!({
                "token": "stub-token",
                "controller_endpoint": "relay.myzaru.com:443",
                "qr_payload": "aegis edge enroll stub-token",
                "command_hint": "aegis edge enroll stub-token",
            })
        );

        let captured = issuer.captured.lock().unwrap().clone();
        let (tenant, sub, bearer) = captured.expect("issuer must have been invoked");
        assert_eq!(tenant, "t-consumer");
        assert_eq!(sub, "alice");
        assert_eq!(
            bearer.as_deref(),
            Some("caller-jwt"),
            "Bearer token must be forwarded to the issuer for IAM continuity \
             across the in-pod proxy hop (ADR-117)"
        );
    }

    // ── Display-name regression suite ──────────────────────────────────
    //
    // Bug: PATCH /v1/edge/hosts/:id ignored a `name` field. Zaru's hosts
    // list and detail page both surface the host display name, so the
    // rename UX silently no-op'd before this fix. These tests pin the new
    // contract: PATCH `{ "name": "new" }` updates the row, the next GET
    // reflects the change, and the response shape carries `name` (not the
    // legacy `node_id` / `tenant_id` only projection).

    /// In-memory EdgeDaemonRepository for round-trip + handler integration
    /// — separate from the trivial `StubEdgeRepo` above (which always
    /// returns empty / None) so existing tests that depend on the empty
    /// behavior keep working.
    struct InMemoryEdgeRepo {
        edges: tokio::sync::Mutex<std::collections::HashMap<NodeId, EdgeDaemon>>,
    }

    impl InMemoryEdgeRepo {
        fn new() -> Self {
            Self {
                edges: tokio::sync::Mutex::new(std::collections::HashMap::new()),
            }
        }
        async fn seed(&self, edge: EdgeDaemon) {
            self.edges.lock().await.insert(edge.node_id, edge);
        }
    }

    #[async_trait::async_trait]
    impl EdgeDaemonRepository for InMemoryEdgeRepo {
        async fn update_public_key(
            &self,
            _: &crate::domain::shared_kernel::NodeId,
            _: &[u8],
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn upsert(&self, edge: &EdgeDaemon) -> anyhow::Result<()> {
            self.edges.lock().await.insert(edge.node_id, edge.clone());
            Ok(())
        }
        async fn get(&self, node_id: &NodeId) -> anyhow::Result<Option<EdgeDaemon>> {
            Ok(self.edges.lock().await.get(node_id).cloned())
        }
        async fn list_by_tenant(&self, tenant: &TenantId) -> anyhow::Result<Vec<EdgeDaemon>> {
            Ok(self
                .edges
                .lock()
                .await
                .values()
                .filter(|e| &e.tenant_id == tenant)
                .cloned()
                .collect())
        }
        async fn list_all(&self) -> anyhow::Result<Vec<EdgeDaemon>> {
            Ok(self.edges.lock().await.values().cloned().collect())
        }
        async fn update_status(&self, id: &NodeId, status: NodePeerStatus) -> anyhow::Result<()> {
            if let Some(e) = self.edges.lock().await.get_mut(id) {
                e.status = status;
            }
            Ok(())
        }
        async fn record_heartbeat(&self, id: &NodeId) -> anyhow::Result<()> {
            if let Some(e) = self.edges.lock().await.get_mut(id) {
                e.last_heartbeat_at = Some(chrono::Utc::now());
                e.status = NodePeerStatus::Active;
            }
            Ok(())
        }
        async fn update_tags(&self, id: &NodeId, tags: &[String]) -> anyhow::Result<()> {
            if let Some(e) = self.edges.lock().await.get_mut(id) {
                e.capabilities.tags = tags.to_vec();
            }
            Ok(())
        }
        async fn update_display_name(&self, id: &NodeId, name: &str) -> anyhow::Result<()> {
            if let Some(e) = self.edges.lock().await.get_mut(id) {
                e.display_name = name.to_string();
            }
            Ok(())
        }
        async fn update_capabilities(
            &self,
            id: &NodeId,
            caps: &crate::domain::edge::EdgeCapabilities,
        ) -> anyhow::Result<()> {
            if let Some(e) = self.edges.lock().await.get_mut(id) {
                e.capabilities = caps.clone();
            }
            Ok(())
        }
        async fn delete(&self, id: &NodeId) -> anyhow::Result<()> {
            self.edges.lock().await.remove(id);
            Ok(())
        }
    }

    fn build_state_with_repo(edge_repo: Arc<dyn EdgeDaemonRepository>) -> EdgeApiState {
        build_state_with_repo_and_registry(edge_repo, EdgeConnectionRegistry::new())
    }

    fn build_state_with_repo_and_registry(
        edge_repo: Arc<dyn EdgeDaemonRepository>,
        conn_registry: EdgeConnectionRegistry,
    ) -> EdgeApiState {
        let group_repo: Arc<dyn EdgeGroupRepository> = Arc::new(StubGroupRepo);
        let fleet_registry = FleetRegistry::new();
        let secret_store = Arc::new(TestSecretStore::new());
        let issue_token: Arc<dyn EnrollmentTokenIssuer> = Arc::new(IssueEnrollmentToken::new(
            secret_store,
            "test-issuer".into(),
            "test-controller:443".into(),
            "test-key".into(),
        ));
        let group_service = Arc::new(ManageGroupsService::new(group_repo.clone()));
        let tag_service = Arc::new(ManageTagsService::new(edge_repo.clone()));
        let revoke_service = Arc::new(RevokeEdgeService::new(
            edge_repo.clone(),
            conn_registry.clone(),
        ));
        let resolver = Arc::new(EdgeFleetResolver::new(
            edge_repo.clone(),
            group_repo.clone(),
            conn_registry.clone(),
            Arc::new(crate::domain::edge_spoke::InMemorySpokeRepository::default()),
        ));
        let dispatch_service = Arc::new(DispatchToEdgeService::new(
            edge_repo.clone(),
            conn_registry.clone(),
        ));
        let fleet_dispatcher = Arc::new(FleetDispatcher::new(
            dispatch_service.clone(),
            fleet_registry.clone(),
        ));
        let fleet_cancel = Arc::new(CancelFleetService::new(
            fleet_registry,
            conn_registry.clone(),
        ));
        EdgeApiState {
            issue_token,
            edge_repo,
            group_service,
            tag_service,
            revoke_service,
            resolver,
            fleet_dispatcher,
            fleet_cancel,
            dispatch_service,
            connection_registry: conn_registry,
            host_states: None,
            provider_states: None,
            sealed: None,
        }
    }

    fn router_with_repo(repo: Arc<dyn EdgeDaemonRepository>) -> Router {
        let state = build_state_with_repo(repo);
        router(state).layer(from_fn(
            |req: axum::extract::Request, next: Next| async move {
                let tenant = req
                    .headers()
                    .get("X-Tenant-Id")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| TenantId::new(s).ok());
                let mut req = req;
                if let Some(t) = tenant {
                    req.extensions_mut().insert(t);
                }
                next.run(req).await
            },
        ))
    }

    fn seed_edge(node_id: NodeId, tenant: &TenantId, display_name: &str) -> EdgeDaemon {
        EdgeDaemon {
            node_id,
            tenant_id: tenant.clone(),
            public_key: vec![0; 32],
            capabilities: crate::domain::edge::EdgeCapabilities::default(),
            status: NodePeerStatus::Active,
            connection: crate::domain::edge::EdgeConnectionState::Disconnected {
                since: chrono::Utc::now(),
            },
            last_heartbeat_at: None,
            enrolled_at: chrono::Utc::now(),
            display_name: display_name.to_string(),
        }
    }

    /// Regression: ADR-117 friendly-name UX. PATCH `/v1/edge/hosts/:id`
    /// with `{"name":"new"}` MUST persist the new display name and
    /// reflect it in subsequent GETs / list responses. Before this fix
    /// the handler accepted only `add_tags` / `remove_tags` and silently
    /// ignored `name`.
    #[tokio::test]
    async fn patch_host_renames_via_name_field() {
        let tenant = TenantId::new("t-consumer").unwrap();
        let node_id = NodeId::new();
        let repo = Arc::new(InMemoryEdgeRepo::new());
        repo.seed(seed_edge(node_id, &tenant, "old-name")).await;
        let app = router_with_repo(repo.clone());

        let req = HttpRequest::builder()
            .method("PATCH")
            .uri(format!("/v1/edge/hosts/{}", node_id.0))
            .header("X-Tenant-Id", "t-consumer")
            .header("Content-Type", "application/json")
            .body(Body::from(r#"{"name":"renamed-laptop"}"#))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).expect("json body");
        assert_eq!(
            v.get("name").and_then(|x| x.as_str()),
            Some("renamed-laptop"),
            "PATCH response must echo the new display name"
        );

        let stored = repo.get(&node_id).await.unwrap().unwrap();
        assert_eq!(
            stored.display_name, "renamed-laptop",
            "PATCH must persist the new display name to the repo"
        );
    }

    /// Regression: hosts list MUST emit Zaru's canonical `id` + `name`
    /// fields. Before this fix the projection emitted `node_id` only and
    /// had no friendly-name field at all, so the UI rendered every host
    /// as undefined.
    #[tokio::test]
    async fn list_hosts_emits_id_and_name_fields() {
        let tenant = TenantId::new("t-consumer").unwrap();
        let repo = Arc::new(InMemoryEdgeRepo::new());
        let nid = NodeId::new();
        repo.seed(seed_edge(nid, &tenant, "home-laptop")).await;
        let app = router_with_repo(repo);

        let req = HttpRequest::builder()
            .method("GET")
            .uri("/v1/edge/hosts")
            .header("X-Tenant-Id", "t-consumer")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).expect("json body");
        let arr = v.as_array().expect("hosts list is an array");
        assert_eq!(arr.len(), 1);
        let h = &arr[0];
        assert_eq!(
            h.get("id").and_then(|x| x.as_str()),
            Some(nid.0.to_string().as_str()),
            "list_hosts must emit canonical `id` (Zaru EdgeHost.id contract)"
        );
        assert_eq!(
            h.get("name").and_then(|x| x.as_str()),
            Some("home-laptop"),
            "list_hosts must emit operator-supplied display name"
        );
    }

    /// Regression: blank `display_name` must surface a stable
    /// node-id-derived fallback so the UI never renders an empty label.
    #[tokio::test]
    async fn list_hosts_falls_back_to_short_node_id_when_name_blank() {
        let tenant = TenantId::new("t-consumer").unwrap();
        let repo = Arc::new(InMemoryEdgeRepo::new());
        let nid = NodeId::new();
        repo.seed(seed_edge(nid, &tenant, "")).await;
        let app = router_with_repo(repo);

        let req = HttpRequest::builder()
            .method("GET")
            .uri("/v1/edge/hosts")
            .header("X-Tenant-Id", "t-consumer")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let name = v[0].get("name").and_then(|x| x.as_str()).unwrap();
        assert!(
            name.starts_with("edge-"),
            "blank display_name must fall back to edge-<short> (got {name:?})"
        );
        assert_eq!(name.len(), "edge-".len() + 8);
    }

    /// Regression: cross-tenant rename must 404 (not silently rename
    /// another tenant's host).
    #[tokio::test]
    async fn patch_host_cross_tenant_returns_404() {
        let tenant_a = TenantId::new("t-a").unwrap();
        let _tenant_b = TenantId::new("t-b").unwrap();
        let node_id = NodeId::new();
        let repo = Arc::new(InMemoryEdgeRepo::new());
        repo.seed(seed_edge(node_id, &tenant_a, "a-laptop")).await;
        let app = router_with_repo(repo.clone());

        let req = HttpRequest::builder()
            .method("PATCH")
            .uri(format!("/v1/edge/hosts/{}", node_id.0))
            .header("X-Tenant-Id", "t-b")
            .header("Content-Type", "application/json")
            .body(Body::from(r#"{"name":"hostile-rename"}"#))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "tenant_b must not see — let alone rename — tenant_a's host"
        );
        let stored = repo.get(&node_id).await.unwrap().unwrap();
        assert_eq!(
            stored.display_name, "a-laptop",
            "cross-tenant PATCH must not mutate the row"
        );
    }

    // ── Connected-flag regression suite ────────────────────────────────
    //
    // Bug: Zaru's hosts list rendered every host with the wifi-cross icon
    // even while the daemon's bidi `ConnectEdge` stream was open. The
    // previous projection had no `connected` field at all and the UI
    // derived liveness from `status === "connected"` — but the orchestrator
    // emits `NodePeerStatus` ("active" / "draining" / "unhealthy"), never
    // the literal string `"connected"`. The fix surfaces the in-memory
    // `EdgeConnectionRegistry::is_connected` lookup directly in the wire
    // shape so the UI gets an instant, drift-free liveness signal.

    fn router_with_repo_and_registry(
        repo: Arc<dyn EdgeDaemonRepository>,
        registry: EdgeConnectionRegistry,
    ) -> Router {
        let state = build_state_with_repo_and_registry(repo, registry);
        router(state).layer(from_fn(
            |req: axum::extract::Request, next: Next| async move {
                let tenant = req
                    .headers()
                    .get("X-Tenant-Id")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| TenantId::new(s).ok());
                let mut req = req;
                if let Some(t) = tenant {
                    req.extensions_mut().insert(t);
                }
                next.run(req).await
            },
        ))
    }

    /// Regression: the host projection MUST emit `connected: true` when the
    /// node has an active `ConnectEdge` stream registered, and `false`
    /// otherwise. Previously the field did not exist at all, so the UI
    /// fell back to `status === "connected"` — a comparison that always
    /// failed because the orchestrator emits `active`/`draining`/`unhealthy`.
    #[tokio::test]
    async fn list_hosts_reports_connected_true_for_registered_node() {
        let tenant = TenantId::new("t-consumer").unwrap();
        let repo = Arc::new(InMemoryEdgeRepo::new());
        let nid = NodeId::new();
        repo.seed(seed_edge(nid, &tenant, "live-host")).await;

        let registry = EdgeConnectionRegistry::new();
        // Simulate a live ConnectEdge stream by registering a sender; the
        // returned guard is leaked for the duration of the test so the
        // entry stays in the registry while the request is served.
        let (tx, _rx) = tokio::sync::mpsc::channel::<
            crate::infrastructure::aegis_cluster_proto::EdgeCommand,
        >(4);
        let _guard = registry.register(nid, tx);

        let app = router_with_repo_and_registry(repo, registry);
        let req = HttpRequest::builder()
            .method("GET")
            .uri("/v1/edge/hosts")
            .header("X-Tenant-Id", "t-consumer")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            v[0].get("connected").and_then(|x| x.as_bool()),
            Some(true),
            "registered ConnectEdge stream MUST surface as connected:true"
        );
    }

    // ── Spokes (ADR-157 D10) ───────────────────────────────────────────

    async fn post_spoke(
        app: Router,
        tenant: &str,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let req = HttpRequest::builder()
            .method("POST")
            .uri("/v1/edge/spokes")
            .header("X-Tenant-Id", tenant)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    #[tokio::test]
    async fn a_spoke_is_registered_only_with_a_pinned_host_key_and_its_own_tenants_hub() {
        let tenant = TenantId::new("t-consumer").unwrap();
        let other = TenantId::new("t-other").unwrap();
        let repo = Arc::new(InMemoryEdgeRepo::new());
        let hub = NodeId::new();
        let mut hub_edge = seed_edge(hub, &tenant, "hub-1");
        hub_edge.capabilities.local_tools = vec!["ssh-hub".into()];
        repo.seed(hub_edge).await;
        let plain = NodeId::new();
        repo.seed(seed_edge(plain, &tenant, "plain")).await;
        let foreign = NodeId::new();
        let mut foreign_edge = seed_edge(foreign, &other, "foreign-hub");
        foreign_edge.capabilities.local_tools = vec!["ssh-hub".into()];
        repo.seed(foreign_edge).await;
        let app = router_with_repo(repo);
        let body = |hub: NodeId, host_key: &str| {
            serde_json::json!({
                "name": "appliance-1",
                "hub": hub.to_string(),
                "address": "10.121.0.9",
                "user": "aegis",
                "host_key": host_key,
                "ssh_key": "ssh/appliance-1#private_key",
                "tags": ["appliance"],
            })
        };
        const KEY: &str =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIazEu89wgQZ4bqs3d63QSMzYVa0MuJ2e2gKTKqu+UUO";

        let (status, v) = post_spoke(app.clone(), "t-consumer", body(hub, "")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "unpinned: {v}");
        assert!(v.to_string().contains("host_key is required"), "{v}");

        let (status, v) = post_spoke(app.clone(), "t-consumer", body(plain, KEY)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "not a hub: {v}");
        assert!(v.to_string().contains("ssh-hub"), "{v}");

        let (status, v) = post_spoke(app.clone(), "t-consumer", body(foreign, KEY)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "another tenant's hub: {v}");

        let (status, v) = post_spoke(app.clone(), "t-consumer", body(hub, KEY)).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["host_key"], KEY);
        assert_eq!(v["hub"], hub.to_string());
        assert_eq!(v["port"], 22);

        let req = HttpRequest::builder()
            .method("GET")
            .uri("/v1/edge/spokes")
            .header("X-Tenant-Id", "t-other")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let listed: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            listed,
            serde_json::json!([]),
            "another tenant sees no spoke"
        );
    }

    // ── Revoke regression suite ────────────────────────────────────────
    //
    // Bug: clicking "Revoke" in Zaru's `/vault/edge-hosts` page surfaced
    // a 204 from the orchestrator, but the host stayed in the list. The
    // root cause was in `RevokeEdgeService`: it set `status = Unhealthy`
    // instead of deleting the row, and `list_by_tenant` has no status
    // filter — so the revoked host kept appearing in the UI and the
    // operator perceived Revoke as a no-op. The fix hard-deletes the row
    // and evicts any live `ConnectEdge` stream sender from
    // `EdgeConnectionRegistry`; these tests pin the new contract end-to-
    // end through the REST handler.

    /// Regression: `DELETE /v1/edge/hosts/:id` MUST 204 and remove the
    /// host from the next `GET /v1/edge/hosts` projection.
    #[tokio::test]
    async fn delete_host_removes_row_from_subsequent_list_by_tenant() {
        let tenant = TenantId::new("t-consumer").unwrap();
        let repo = Arc::new(InMemoryEdgeRepo::new());
        let nid = NodeId::new();
        repo.seed(seed_edge(nid, &tenant, "to-be-revoked")).await;
        let app = router_with_repo(repo.clone());

        let req = HttpRequest::builder()
            .method("DELETE")
            .uri(format!("/v1/edge/hosts/{}", nid.0))
            .header("X-Tenant-Id", "t-consumer")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::NO_CONTENT,
            "DELETE /v1/edge/hosts/:id must 204 on success"
        );

        // Repo round-trip: the row must be gone — not merely flagged as
        // Unhealthy. A status flag would not help the UI because the
        // list projection has no status filter.
        assert!(
            repo.get(&nid).await.unwrap().is_none(),
            "DELETE must hard-delete the edge_daemons row"
        );

        // Wire-shape round-trip: the next GET /v1/edge/hosts must omit
        // the revoked host. This is what Zaru's React Query cache
        // refetches after the mutation invalidates `["edge","hosts"]`.
        let list_req = HttpRequest::builder()
            .method("GET")
            .uri("/v1/edge/hosts")
            .header("X-Tenant-Id", "t-consumer")
            .body(Body::empty())
            .unwrap();
        let list_resp = app.oneshot(list_req).await.unwrap();
        assert_eq!(list_resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(list_resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let arr = v.as_array().unwrap();
        assert!(
            arr.is_empty(),
            "revoked host MUST disappear from GET /v1/edge/hosts \
             (got {arr:?}) — Zaru's UI relies on the row being absent, \
             not on a status string"
        );
    }

    /// Regression: cross-tenant tag mutation via PATCH MUST 404 without
    /// mutating the foreign tenant's tags. Returning 403 leaks resource
    /// existence to the wrong tenant — see ADR-083 §4.5–§4.8 and
    /// security audit 002 findings 4.33 / 4.37.7. Sibling fence to the
    /// DELETE-cross-tenant regression below.
    #[tokio::test]
    async fn tags_cross_tenant_returns_404_and_keeps_state() {
        let tenant_a = TenantId::new("t-a").unwrap();
        let nid = NodeId::new();
        let repo = Arc::new(InMemoryEdgeRepo::new());
        let mut seeded = seed_edge(nid, &tenant_a, "a-laptop");
        seeded.capabilities.tags = vec!["prod".to_string()];
        repo.seed(seeded).await;
        let app = router_with_repo(repo.clone());

        // Cross-tenant `add_tags` via PATCH MUST 404.
        let req = HttpRequest::builder()
            .method("PATCH")
            .uri(format!("/v1/edge/hosts/{}", nid.0))
            .header("X-Tenant-Id", "t-b")
            .header("Content-Type", "application/json")
            .body(Body::from(r#"{"add_tags":["hostile"]}"#))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "cross-tenant add_tags must 404, not 403 — 403 leaks existence"
        );
        assert_eq!(
            repo.get(&nid).await.unwrap().unwrap().capabilities.tags,
            vec!["prod".to_string()],
            "cross-tenant add_tags MUST NOT mutate the foreign tenant's tags"
        );

        // Cross-tenant `remove_tags` via PATCH MUST 404 too.
        let app = router_with_repo(repo.clone());
        let req = HttpRequest::builder()
            .method("PATCH")
            .uri(format!("/v1/edge/hosts/{}", nid.0))
            .header("X-Tenant-Id", "t-b")
            .header("Content-Type", "application/json")
            .body(Body::from(r#"{"remove_tags":["prod"]}"#))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "cross-tenant remove_tags must 404, not 403"
        );
        assert_eq!(
            repo.get(&nid).await.unwrap().unwrap().capabilities.tags,
            vec!["prod".to_string()],
            "cross-tenant remove_tags MUST NOT mutate the foreign tenant's tags"
        );
    }

    /// Regression: cross-tenant DELETE MUST 404 without mutating the
    /// foreign tenant's row. Tenant isolation parity with PATCH.
    #[tokio::test]
    async fn delete_host_cross_tenant_returns_404_and_keeps_row() {
        let tenant_a = TenantId::new("t-a").unwrap();
        let nid = NodeId::new();
        let repo = Arc::new(InMemoryEdgeRepo::new());
        repo.seed(seed_edge(nid, &tenant_a, "a-laptop")).await;
        let app = router_with_repo(repo.clone());

        let req = HttpRequest::builder()
            .method("DELETE")
            .uri(format!("/v1/edge/hosts/{}", nid.0))
            .header("X-Tenant-Id", "t-b")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "tenant_b must not be able to revoke tenant_a's host"
        );
        assert!(
            repo.get(&nid).await.unwrap().is_some(),
            "cross-tenant DELETE MUST NOT remove the foreign tenant's row"
        );
    }

    /// Regression: hosts with no live ConnectEdge stream must report
    /// `connected: false` so the UI can render the wifi-cross icon.
    #[tokio::test]
    async fn list_hosts_reports_connected_false_for_unregistered_node() {
        let tenant = TenantId::new("t-consumer").unwrap();
        let repo = Arc::new(InMemoryEdgeRepo::new());
        let nid = NodeId::new();
        repo.seed(seed_edge(nid, &tenant, "offline-host")).await;

        // Empty registry — no daemon connected.
        let app = router_with_repo_and_registry(repo, EdgeConnectionRegistry::new());
        let req = HttpRequest::builder()
            .method("GET")
            .uri("/v1/edge/hosts")
            .header("X-Tenant-Id", "t-consumer")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            v[0].get("connected").and_then(|x| x.as_bool()),
            Some(false),
            "absent ConnectEdge stream MUST surface as connected:false"
        );
    }

    /// ADR-157 D11, the Update of 2026-12-07: provider registrations over
    /// REST. A workspace lists the platform's registrations with its own,
    /// registers one on its own server, and a state naming a provider it
    /// has not registered does not validate.
    #[tokio::test]
    async fn provider_registrations_are_listed_registered_and_resolved_per_workspace() {
        use crate::application::provider_state_service::ProviderStateService;
        use crate::domain::provider_registration::InMemoryProviderRegistrationRepository;
        use crate::domain::provider_state::InMemoryProviderStateRepository;
        let cloudflare = serde_json::from_value(serde_json::json!({
            "name": "cloudflare", "server": "cloudflare",
            "kinds": [{ "kind": "dns_record", "mode": "code", "tool": "execute", "generator": "cloudflare" }],
        }))
        .unwrap();
        let mut state = build_state();
        state.provider_states = Some(Arc::new(ProviderStateService::new(
            Arc::new(InMemoryProviderStateRepository::default()),
            Arc::new(InMemoryProviderRegistrationRepository::with_platform(vec![
                cloudflare,
            ])),
        )));
        let app = router(state).layer(from_fn(
            |req: axum::extract::Request, next: Next| async move {
                let tenant = req
                    .headers()
                    .get("X-Tenant-Id")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| TenantId::new(s).ok());
                let mut req = req;
                if let Some(t) = tenant {
                    req.extensions_mut().insert(t);
                }
                next.run(req).await
            },
        ));
        let call = |method: &str, uri: &str, tenant: &str, body: serde_json::Value| {
            HttpRequest::builder()
                .method(method)
                .uri(uri)
                .header("X-Tenant-Id", tenant)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap()
        };
        let json_of = |resp: axum::response::Response| async move {
            let status = resp.status();
            let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
                .await
                .unwrap();
            (
                status,
                serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            )
        };
        let labels = serde_json::json!({
            "name": "gh-labels", "server": "github-ab12cd34",
            "kinds": [{ "kind": "label", "mode": "tools", "identity": ["owner", "repo", "name"],
                        "read": "get_label", "create": "create_label" }],
        });
        let state_yaml = "apiVersion: 100monkeys.ai/v1\nkind: ProviderState\nmetadata: { name: l }\nspec:\n  provider: gh-labels\n  resources:\n    - { id: bug, kind: label, owner: acme, repo: web, name: bug }\n";

        let (status, v) = json_of(
            app.clone()
                .oneshot(call(
                    "POST",
                    "/v1/provider-registrations",
                    "t-a",
                    labels.clone(),
                ))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["scope"], "workspace");
        assert_eq!(v["server"], "github-ab12cd34");

        let (status, v) = json_of(
            app.clone()
                .oneshot(call(
                    "GET",
                    "/v1/provider-registrations",
                    "t-a",
                    serde_json::json!({}),
                ))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{v}");
        let listed: Vec<(String, String)> = v
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                (
                    r["name"].as_str().unwrap().into(),
                    r["scope"].as_str().unwrap().into(),
                )
            })
            .collect();
        assert_eq!(
            listed,
            [
                ("cloudflare".to_string(), "platform".to_string()),
                ("gh-labels".to_string(), "workspace".to_string())
            ]
        );

        for (tenant, valid) in [("t-a", true), ("t-b", false)] {
            let (status, v) = json_of(
                app.clone()
                    .oneshot(call(
                        "POST",
                        "/v1/provider-states/validate",
                        tenant,
                        serde_json::json!({ "manifest_yaml": state_yaml }),
                    ))
                    .await
                    .unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{v}");
            assert_eq!(v["valid"], valid, "{tenant}: {v}");
        }

        // A workspace takes no platform name and removes no platform row.
        let mut taken = labels.clone();
        taken["name"] = "cloudflare".into();
        let resp = app
            .clone()
            .oneshot(call("POST", "/v1/provider-registrations", "t-a", taken))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let resp = app
            .clone()
            .oneshot(call(
                "DELETE",
                "/v1/provider-registrations/cloudflare",
                "t-a",
                serde_json::json!({}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let mut bad = labels.clone();
        bad["kinds"] = serde_json::json!([]);
        let resp = app
            .clone()
            .oneshot(call(
                "PUT",
                "/v1/provider-registrations/gh-labels",
                "t-a",
                bad,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let resp = app
            .clone()
            .oneshot(call(
                "GET",
                "/v1/provider-registrations/gh-labels",
                "t-b",
                serde_json::json!({}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let resp = app
            .clone()
            .oneshot(call(
                "DELETE",
                "/v1/provider-registrations/gh-labels",
                "t-a",
                serde_json::json!({}),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    }

    // ── Seal-on-rest: the edge and state action routes ────────────────

    /// Records each sealed call it is given and answers `{"ok": true}`.
    #[derive(Default)]
    struct RecordingPipeline {
        calls: std::sync::Mutex<Vec<serde_json::Value>>,
    }

    #[async_trait::async_trait]
    impl SealedToolPipeline for RecordingPipeline {
        async fn invoke(
            &self,
            envelope: &crate::infrastructure::seal::envelope::SealEnvelope,
            _meta: Option<&serde_json::Value>,
        ) -> Result<serde_json::Value, crate::domain::seal_session::SealSessionError> {
            self.calls.lock().unwrap().push(envelope.payload.clone());
            Ok(serde_json::json!({ "ok": true }))
        }
    }

    fn sealed_router(pipeline: Arc<RecordingPipeline>) -> Router {
        let mut state = build_state();
        state.sealed = Some(pipeline);
        router(state).layer(from_fn(
            |mut req: axum::extract::Request, next: Next| async move {
                req.extensions_mut()
                    .insert(TenantId::new("t-sealed").unwrap());
                next.run(req).await
            },
        ))
    }

    fn envelope(tool: &str, arguments: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "protocol": "seal/v1",
            "security_token": "tok",
            "signature": "sig",
            "timestamp": "2026-12-12T00:00:00Z",
            "payload": {
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": tool, "arguments": arguments }
            }
        })
    }

    async fn send(app: Router, method: &str, uri: &str, body: serde_json::Value) -> StatusCode {
        let req = HttpRequest::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        app.oneshot(req).await.unwrap().status()
    }

    /// Each edge and state action route, sent a SEAL envelope calling its
    /// tool with its path's values, runs that call through the pipeline:
    /// attestation, the profile's policy and the card are the pipeline's, so
    /// the route runs no effect of its own.
    #[tokio::test]
    async fn every_edge_and_state_action_route_runs_an_envelope_through_seal() {
        use crate::api::rest::sealed::SEALED_ROUTES;
        const VALUE: &str = "11111111-2222-3333-4444-555555555555";
        assert_eq!(SEALED_ROUTES.len(), 27);
        for route in SEALED_ROUTES {
            let uri = route
                .path
                .split('/')
                .map(|segment| {
                    if segment.starts_with('{') {
                        VALUE
                    } else {
                        segment
                    }
                })
                .collect::<Vec<_>>()
                .join("/");
            let mut arguments = serde_json::json!({});
            if let Some(bound) = route.bound {
                let mut at = &mut arguments;
                let fields: Vec<&str> = bound.split('.').collect();
                for field in &fields[..fields.len() - 1] {
                    at = at
                        .as_object_mut()
                        .unwrap()
                        .entry(*field)
                        .or_insert_with(|| serde_json::json!({}));
                }
                at[fields[fields.len() - 1]] = serde_json::json!(VALUE);
            }
            let pipeline = Arc::new(RecordingPipeline::default());
            let status = send(
                sealed_router(pipeline.clone()),
                route.method,
                &uri,
                envelope(route.tool, arguments),
            )
            .await;
            let (method, tool) = (route.method, route.tool);
            assert_eq!(status, StatusCode::OK, "{method} {uri}");
            let calls = pipeline.calls.lock().unwrap();
            assert_eq!(
                calls.len(),
                1,
                "{method} {uri} ran {} sealed calls",
                calls.len()
            );
            assert_eq!(calls[0]["params"]["name"], tool, "{method} {uri}");
        }
    }

    /// An envelope signed for another resource, or calling another tool,
    /// is refused before the pipeline runs.
    #[tokio::test]
    async fn an_envelope_for_another_resource_or_tool_never_reaches_seal() {
        for (uri, tool, arguments) in [
            (
                "/v1/host-states/web/apply",
                "aegis.host_state.apply",
                serde_json::json!({ "name": "db" }),
            ),
            (
                "/v1/host-states/web/apply",
                "aegis.host_state.plan",
                serde_json::json!({ "name": "web" }),
            ),
        ] {
            let pipeline = Arc::new(RecordingPipeline::default());
            let status = send(
                sealed_router(pipeline.clone()),
                "POST",
                uri,
                envelope(tool, arguments),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{tool} at {uri}");
            assert!(pipeline.calls.lock().unwrap().is_empty());
        }
    }
}

// ── Host state (ADR-157 D2) ────────────────────────────────────────────

fn bearer(headers: &HeaderMap) -> Option<String> {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_string)
}

#[derive(Debug, Deserialize)]
struct HostStateBody {
    manifest_yaml: String,
}

#[derive(Debug, Serialize)]
struct HostStateView {
    name: String,
    version: i32,
    status: &'static str,
    description: Option<String>,
    target: EdgeTarget,
    resources: usize,
    manifest_yaml: String,
    created_by: String,
    created_at: String,
}

fn host_state_view(s: &crate::domain::host_state::HostState) -> HostStateView {
    HostStateView {
        name: s.name.clone(),
        version: s.version,
        status: s.status.as_str(),
        description: s.manifest.metadata.description.clone(),
        target: s.manifest.spec.target.clone(),
        resources: s.manifest.spec.resources.len(),
        manifest_yaml: s.manifest_yaml.clone(),
        created_by: s.created_by.clone(),
        created_at: s.created_at.to_rfc3339(),
    }
}

// ── Provider states (ADR-157 D11) ─────────────────────────────────────

#[derive(Debug, Serialize)]
struct ProviderStateView {
    name: String,
    version: i32,
    status: &'static str,
    description: Option<String>,
    provider: String,
    resources: usize,
    manifest_yaml: String,
    created_by: String,
    created_at: String,
}

fn provider_state_view(s: &crate::domain::provider_state::ProviderState) -> ProviderStateView {
    ProviderStateView {
        name: s.name.clone(),
        version: s.version,
        status: s.status.as_str(),
        description: s.manifest.metadata.description.clone(),
        provider: s.manifest.spec.provider.clone(),
        resources: s.manifest.spec.resources.len(),
        manifest_yaml: s.manifest_yaml.clone(),
        created_by: s.created_by.clone(),
        created_at: s.created_at.to_rfc3339(),
    }
}

fn provider_states(
    s: &EdgeApiState,
) -> Result<&crate::application::provider_state_service::ProviderStateService, ApiError> {
    s.provider_states
        .as_deref()
        .ok_or_else(|| ApiError::internal("provider state needs the orchestrator's database"))
}

fn provider_state_error(
    e: crate::application::provider_state_service::ProviderStateError,
) -> ApiError {
    use crate::application::provider_state_service::ProviderStateError as E;
    match e {
        E::Invalid(_) => ApiError::bad_request(e.to_string()),
        E::NotFound(_) => ApiError::not_found(e.to_string()),
        E::Conflict(_) => ApiError::conflict(e.to_string()),
        E::Forbidden(_) => ApiError::forbidden(e.to_string()),
        E::Repository(_) => ApiError::internal(e.to_string()),
    }
}

async fn list_provider_states(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
) -> Result<Json<Vec<ProviderStateView>>, ApiError> {
    let list = provider_states(&s)?
        .list(&tenant)
        .await
        .map_err(provider_state_error)?;
    Ok(Json(list.iter().map(provider_state_view).collect()))
}

/// `aegis.provider_state.create` over REST: a SEAL envelope runs the tool's pipeline; a plain
/// body takes the bearer path while the route's group is not enforced.
async fn create_provider_state(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    identity: Option<Extension<UserIdentity>>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    match route_action(
        s.sealed.as_deref(),
        RouteGroup::States,
        "aegis.provider_state.create",
        &[],
        &body,
    )
    .await
    {
        Routed::Answered(answer) => answer,
        Routed::Plain(body) => match serde_json::from_value::<HostStateBody>(body) {
            Ok(body) => {
                create_provider_state_plain(State(s), Extension(tenant), identity, Json(body))
                    .await
                    .into_response()
            }
            Err(e) => {
                ApiError::bad_request(format!("the body could not be read: {e}")).into_response()
            }
        },
    }
}

async fn create_provider_state_plain(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    identity: Option<Extension<UserIdentity>>,
    Json(body): Json<HostStateBody>,
) -> Result<Json<ProviderStateView>, ApiError> {
    let saved = provider_states(&s)?
        .register(&tenant, &body.manifest_yaml, &actor(&identity))
        .await
        .map_err(provider_state_error)?;
    Ok(Json(provider_state_view(&saved)))
}

/// `aegis.provider_state.update` over REST: a SEAL envelope runs the tool's pipeline; a plain
/// body takes the bearer path while the route's group is not enforced.
async fn update_provider_state(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    identity: Option<Extension<UserIdentity>>,
    Path(name): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    match route_action(
        s.sealed.as_deref(),
        RouteGroup::States,
        "aegis.provider_state.update",
        &[("name", name.as_str())],
        &body,
    )
    .await
    {
        Routed::Answered(answer) => answer,
        Routed::Plain(body) => match serde_json::from_value::<HostStateBody>(body) {
            Ok(body) => update_provider_state_plain(
                State(s),
                Extension(tenant),
                identity,
                Path(name),
                Json(body),
            )
            .await
            .into_response(),
            Err(e) => {
                ApiError::bad_request(format!("the body could not be read: {e}")).into_response()
            }
        },
    }
}

async fn update_provider_state_plain(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    identity: Option<Extension<UserIdentity>>,
    Path(name): Path<String>,
    Json(body): Json<HostStateBody>,
) -> Result<Json<ProviderStateView>, ApiError> {
    let manifest =
        crate::domain::provider_state::ProviderStateManifest::from_yaml(&body.manifest_yaml)
            .map_err(ApiError::bad_request)?;
    if manifest.metadata.name != name {
        return Err(ApiError::bad_request(format!(
            "the manifest names {:?}, not {name:?}",
            manifest.metadata.name
        )));
    }
    let svc = provider_states(&s)?;
    svc.get(&tenant, &name)
        .await
        .map_err(provider_state_error)?;
    let saved = svc
        .register(&tenant, &body.manifest_yaml, &actor(&identity))
        .await
        .map_err(provider_state_error)?;
    Ok(Json(provider_state_view(&saved)))
}

/// `aegis.provider_state.validate` over REST: a SEAL envelope runs the tool's pipeline; a plain
/// body takes the bearer path while the route's group is not enforced.
async fn validate_provider_state(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    match route_action(
        s.sealed.as_deref(),
        RouteGroup::States,
        "aegis.provider_state.validate",
        &[],
        &body,
    )
    .await
    {
        Routed::Answered(answer) => answer,
        Routed::Plain(body) => match serde_json::from_value::<HostStateBody>(body) {
            Ok(body) => validate_provider_state_plain(State(s), Extension(tenant), Json(body))
                .await
                .into_response(),
            Err(e) => {
                ApiError::bad_request(format!("the body could not be read: {e}")).into_response()
            }
        },
    }
}

async fn validate_provider_state_plain(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Json(body): Json<HostStateBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let problems = provider_states(&s)?
        .validate(&tenant, &body.manifest_yaml)
        .await;
    Ok(Json(
        serde_json::json!({ "valid": problems.is_empty(), "problems": problems }),
    ))
}

// ── Provider registrations (ADR-157 D11, the Update of 2026-12-07) ────

#[derive(Debug, Serialize)]
struct ProviderRegistrationView {
    #[serde(flatten)]
    spec: crate::domain::provider_registration::ProviderRegistrationSpec,
    /// `platform` or `workspace`.
    scope: &'static str,
    created_by: String,
    created_at: String,
    updated_at: String,
}

fn provider_registration_view(
    r: &crate::domain::provider_registration::ProviderRegistration,
) -> ProviderRegistrationView {
    ProviderRegistrationView {
        spec: r.spec.clone(),
        scope: r.scope(),
        created_by: r.created_by.clone(),
        created_at: r.created_at.to_rfc3339(),
        updated_at: r.updated_at.to_rfc3339(),
    }
}

async fn list_provider_registrations(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
) -> Result<Json<Vec<ProviderRegistrationView>>, ApiError> {
    let list = provider_states(&s)?
        .list_providers(&tenant)
        .await
        .map_err(provider_state_error)?;
    Ok(Json(list.iter().map(provider_registration_view).collect()))
}

/// `aegis.provider_state.provider.put` over REST: a SEAL envelope runs the tool's pipeline; a plain
/// body takes the bearer path while the route's group is not enforced.
async fn create_provider_registration(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    identity: Option<Extension<UserIdentity>>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    match route_action(
        s.sealed.as_deref(),
        RouteGroup::States,
        "aegis.provider_state.provider.put",
        &[],
        &body,
    )
    .await
    {
        Routed::Answered(answer) => answer,
        Routed::Plain(body) => match serde_json::from_value::<
            crate::domain::provider_registration::ProviderRegistrationSpec,
        >(body)
        {
            Ok(body) => create_provider_registration_plain(
                State(s),
                Extension(tenant),
                identity,
                Json(body),
            )
            .await
            .into_response(),
            Err(e) => {
                ApiError::bad_request(format!("the body could not be read: {e}")).into_response()
            }
        },
    }
}

async fn create_provider_registration_plain(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    identity: Option<Extension<UserIdentity>>,
    Json(spec): Json<crate::domain::provider_registration::ProviderRegistrationSpec>,
) -> Result<Json<ProviderRegistrationView>, ApiError> {
    let saved = provider_states(&s)?
        .save_provider(&tenant, spec, &actor(&identity))
        .await
        .map_err(provider_state_error)?;
    Ok(Json(provider_registration_view(&saved)))
}

/// `aegis.provider_state.provider.put` over REST: a SEAL envelope runs the tool's pipeline; a plain
/// body takes the bearer path while the route's group is not enforced.
async fn update_provider_registration(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    identity: Option<Extension<UserIdentity>>,
    Path(name): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    match route_action(
        s.sealed.as_deref(),
        RouteGroup::States,
        "aegis.provider_state.provider.put",
        &[("registration.name", name.as_str())],
        &body,
    )
    .await
    {
        Routed::Answered(answer) => answer,
        Routed::Plain(body) => match serde_json::from_value::<
            crate::domain::provider_registration::ProviderRegistrationSpec,
        >(body)
        {
            Ok(body) => update_provider_registration_plain(
                State(s),
                Extension(tenant),
                identity,
                Path(name),
                Json(body),
            )
            .await
            .into_response(),
            Err(e) => {
                ApiError::bad_request(format!("the body could not be read: {e}")).into_response()
            }
        },
    }
}

async fn update_provider_registration_plain(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    identity: Option<Extension<UserIdentity>>,
    Path(name): Path<String>,
    Json(spec): Json<crate::domain::provider_registration::ProviderRegistrationSpec>,
) -> Result<Json<ProviderRegistrationView>, ApiError> {
    if spec.name != name {
        return Err(ApiError::bad_request(format!(
            "the registration names {:?}, not {name:?}",
            spec.name
        )));
    }
    let saved = provider_states(&s)?
        .save_provider(&tenant, spec, &actor(&identity))
        .await
        .map_err(provider_state_error)?;
    Ok(Json(provider_registration_view(&saved)))
}

async fn get_provider_registration(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Path(name): Path<String>,
) -> Result<Json<ProviderRegistrationView>, ApiError> {
    let r = provider_states(&s)?
        .get_provider(&tenant, &name)
        .await
        .map_err(provider_state_error)?;
    Ok(Json(provider_registration_view(&r)))
}

/// `aegis.provider_state.provider.delete` over REST: a SEAL envelope runs the tool's pipeline; a plain
/// body takes the bearer path while the route's group is not enforced.
async fn remove_provider_registration(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Path(name): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    match route_action(
        s.sealed.as_deref(),
        RouteGroup::States,
        "aegis.provider_state.provider.delete",
        &[("name", name.as_str())],
        &body,
    )
    .await
    {
        Routed::Answered(answer) => answer,
        Routed::Plain(_) => {
            remove_provider_registration_plain(State(s), Extension(tenant), Path(name))
                .await
                .into_response()
        }
    }
}

async fn remove_provider_registration_plain(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Path(name): Path<String>,
) -> Result<StatusCode, ApiError> {
    provider_states(&s)?
        .remove_provider(&tenant, &name)
        .await
        .map_err(provider_state_error)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn get_provider_state(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Path(name): Path<String>,
) -> Result<Json<ProviderStateView>, ApiError> {
    let st = provider_states(&s)?
        .get(&tenant, &name)
        .await
        .map_err(provider_state_error)?;
    Ok(Json(provider_state_view(&st)))
}

/// `aegis.provider_state.archive` over REST: a SEAL envelope runs the tool's pipeline; a plain
/// body takes the bearer path while the route's group is not enforced.
async fn archive_provider_state(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Path(name): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    match route_action(
        s.sealed.as_deref(),
        RouteGroup::States,
        "aegis.provider_state.archive",
        &[("name", name.as_str())],
        &body,
    )
    .await
    {
        Routed::Answered(answer) => answer,
        Routed::Plain(_) => archive_provider_state_plain(State(s), Extension(tenant), Path(name))
            .await
            .into_response(),
    }
}

async fn archive_provider_state_plain(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Path(name): Path<String>,
) -> Result<StatusCode, ApiError> {
    provider_states(&s)?
        .archive(&tenant, &name)
        .await
        .map_err(provider_state_error)?;
    Ok(StatusCode::NO_CONTENT)
}

fn host_states(
    s: &EdgeApiState,
) -> Result<&crate::application::host_state_service::HostStateService, ApiError> {
    s.host_states
        .as_deref()
        .ok_or_else(|| ApiError::internal("host state needs the orchestrator's database"))
}

fn host_state_error(e: crate::application::host_state_service::HostStateError) -> ApiError {
    use crate::application::host_state_service::HostStateError as E;
    match e {
        E::Invalid(_) | E::NoTargets(_) | E::Unavailable(_) => ApiError::bad_request(e.to_string()),
        E::NotFound(_) => ApiError::not_found(e.to_string()),
        E::Repository(_) => ApiError::internal(e.to_string()),
        // ADR-157 D6: this node runs on a host the apply targets; another
        // member can run it.
        E::OwnHost(_) => ApiError::conflict(e.to_string()),
    }
}

fn actor(identity: &Option<Extension<UserIdentity>>) -> String {
    identity
        .as_ref()
        .map(|i| i.0.sub.clone())
        .unwrap_or_else(|| "unknown".into())
}

async fn list_host_states(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
) -> Result<Json<Vec<HostStateView>>, ApiError> {
    let list = host_states(&s)?
        .list(&tenant)
        .await
        .map_err(host_state_error)?;
    Ok(Json(list.iter().map(host_state_view).collect()))
}

// ── Spokes (ADR-157 D10) ───────────────────────────────────────────────

/// A spoke as the API shows it. Its SSH key is named by its store path; the
/// key itself is never read here.
#[derive(Debug, Serialize)]
struct SpokeView {
    id: String,
    name: String,
    hub: String,
    address: String,
    port: u16,
    user: String,
    host_key: String,
    ssh_key: String,
    tags: Vec<String>,
    labels: std::collections::HashMap<String, String>,
    daemon: Option<String>,
    created_by: String,
    created_at: chrono::DateTime<chrono::Utc>,
}

fn spoke_view(s: &crate::domain::edge_spoke::Spoke) -> SpokeView {
    SpokeView {
        id: s.id.to_string(),
        name: s.name.clone(),
        hub: s.hub.to_string(),
        address: s.address.clone(),
        port: s.port,
        user: s.user.clone(),
        host_key: s.host_key.to_line(),
        ssh_key: s.ssh_key.clone(),
        tags: s.tags.clone(),
        labels: s.labels.clone(),
        daemon: s.daemon.map(|d| d.to_string()),
        created_by: s.created_by.clone(),
        created_at: s.created_at,
    }
}

fn spokes(s: &EdgeApiState) -> crate::application::edge::manage_spokes::ManageSpokesService {
    crate::application::edge::manage_spokes::ManageSpokesService::new(
        s.edge_repo.clone(),
        s.resolver.spokes().clone(),
    )
}

fn spoke_error(e: crate::application::edge::manage_spokes::SpokeError) -> ApiError {
    use crate::application::edge::manage_spokes::SpokeError as E;
    match e {
        E::Invalid(_) => ApiError::bad_request(e.to_string()),
        E::NotFound(_) => ApiError::not_found(e.to_string()),
        E::Exists(_) => ApiError::conflict(e.to_string()),
        E::Repository(_) => ApiError::internal(e.to_string()),
    }
}

fn spoke_id(id: &str) -> Result<NodeId, ApiError> {
    NodeId::from_string(id).map_err(|_| ApiError::bad_request(format!("{id:?} is not a spoke id")))
}

/// `aegis.edge.spoke.register` over REST: a SEAL envelope runs the tool's pipeline; a plain
/// body takes the bearer path while the route's group is not enforced.
async fn create_spoke(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    identity: Option<Extension<UserIdentity>>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    match route_action(
        s.sealed.as_deref(),
        RouteGroup::Edge,
        "aegis.edge.spoke.register",
        &[],
        &body,
    )
    .await
    {
        Routed::Answered(answer) => answer,
        Routed::Plain(body) => {
            match serde_json::from_value::<crate::domain::edge_spoke::SpokeRegistration>(body) {
                Ok(body) => create_spoke_plain(State(s), Extension(tenant), identity, Json(body))
                    .await
                    .into_response(),
                Err(e) => ApiError::bad_request(format!("the body could not be read: {e}"))
                    .into_response(),
            }
        }
    }
}

async fn create_spoke_plain(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    identity: Option<Extension<UserIdentity>>,
    Json(body): Json<crate::domain::edge_spoke::SpokeRegistration>,
) -> Result<Json<SpokeView>, ApiError> {
    let spoke = spokes(&s)
        .register(&tenant, body, &actor(&identity))
        .await
        .map_err(spoke_error)?;
    Ok(Json(spoke_view(&spoke)))
}

async fn list_spokes(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
) -> Result<Json<Vec<SpokeView>>, ApiError> {
    let list = spokes(&s).list(&tenant).await.map_err(spoke_error)?;
    Ok(Json(list.iter().map(spoke_view).collect()))
}

async fn get_spoke(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Path(id): Path<String>,
) -> Result<Json<SpokeView>, ApiError> {
    let spoke = spokes(&s)
        .get(&tenant, &spoke_id(&id)?)
        .await
        .map_err(spoke_error)?;
    Ok(Json(spoke_view(&spoke)))
}

/// `aegis.edge.spoke.delete` over REST: a SEAL envelope runs the tool's pipeline; a plain
/// body takes the bearer path while the route's group is not enforced.
async fn delete_spoke(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    match route_action(
        s.sealed.as_deref(),
        RouteGroup::Edge,
        "aegis.edge.spoke.delete",
        &[("spoke_id", id.as_str())],
        &body,
    )
    .await
    {
        Routed::Answered(answer) => answer,
        Routed::Plain(_) => delete_spoke_plain(State(s), Extension(tenant), Path(id))
            .await
            .into_response(),
    }
}

async fn delete_spoke_plain(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    spokes(&s)
        .delete(&tenant, &spoke_id(&id)?)
        .await
        .map_err(spoke_error)?;
    Ok(StatusCode::NO_CONTENT)
}

// ── Hub rings (ADR-157 Update R1 to R6) ────────────────────────────────

fn rings(
    s: &EdgeApiState,
) -> Result<crate::application::edge::manage_rings::ManageRingsService, ApiError> {
    let repo = s
        .resolver
        .rings()
        .ok_or_else(|| ApiError::internal("hub rings need the orchestrator's database"))?;
    Ok(
        crate::application::edge::manage_rings::ManageRingsService::new(
            s.edge_repo.clone(),
            s.resolver.spokes().clone(),
            repo.clone(),
            s.connection_registry.clone(),
        ),
    )
}

fn ring_error(e: crate::application::edge::manage_rings::RingError) -> ApiError {
    use crate::application::edge::manage_rings::RingError as E;
    match e {
        E::Invalid(_) => ApiError::bad_request(e.to_string()),
        E::NotFound(_) => ApiError::not_found(e.to_string()),
        E::Exists(_) => ApiError::conflict(e.to_string()),
        E::Repository(_) => ApiError::internal(e.to_string()),
    }
}

fn ring_id(id: &str) -> Result<uuid::Uuid, ApiError> {
    uuid::Uuid::parse_str(id).map_err(|_| ApiError::bad_request(format!("{id:?} is not a ring id")))
}

/// `aegis.edge.ring.declare` over REST: a SEAL envelope runs the tool's pipeline; a plain
/// body takes the bearer path while the route's group is not enforced.
async fn declare_ring(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    identity: Option<Extension<UserIdentity>>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    match route_action(
        s.sealed.as_deref(),
        RouteGroup::Edge,
        "aegis.edge.ring.declare",
        &[],
        &body,
    )
    .await
    {
        Routed::Answered(answer) => answer,
        Routed::Plain(body) => {
            match serde_json::from_value::<crate::domain::edge_ring::HubRingDeclaration>(body) {
                Ok(body) => declare_ring_plain(State(s), Extension(tenant), identity, Json(body))
                    .await
                    .into_response(),
                Err(e) => ApiError::bad_request(format!("the body could not be read: {e}"))
                    .into_response(),
            }
        }
    }
}

async fn declare_ring_plain(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    identity: Option<Extension<UserIdentity>>,
    Json(body): Json<crate::domain::edge_ring::HubRingDeclaration>,
) -> Result<Json<crate::application::edge::manage_rings::RingView>, ApiError> {
    let state = rings(&s)?
        .declare(&tenant, body, &actor(&identity))
        .await
        .map_err(ring_error)?;
    Ok(Json(crate::application::edge::manage_rings::RingView::of(
        &state,
    )))
}

async fn list_rings(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
) -> Result<Json<Vec<crate::application::edge::manage_rings::RingView>>, ApiError> {
    let list = rings(&s)?.list(&tenant).await.map_err(ring_error)?;
    Ok(Json(
        list.iter()
            .map(crate::application::edge::manage_rings::RingView::of)
            .collect(),
    ))
}

async fn get_ring(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Path(id): Path<String>,
) -> Result<Json<crate::application::edge::manage_rings::RingView>, ApiError> {
    let state = rings(&s)?
        .get(&tenant, &ring_id(&id)?)
        .await
        .map_err(ring_error)?;
    Ok(Json(crate::application::edge::manage_rings::RingView::of(
        &state,
    )))
}

/// `aegis.edge.ring.delete` over REST: a SEAL envelope runs the tool's pipeline; a plain
/// body takes the bearer path while the route's group is not enforced.
async fn delete_ring(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    match route_action(
        s.sealed.as_deref(),
        RouteGroup::Edge,
        "aegis.edge.ring.delete",
        &[("ring_id", id.as_str())],
        &body,
    )
    .await
    {
        Routed::Answered(answer) => answer,
        Routed::Plain(_) => delete_ring_plain(State(s), Extension(tenant), Path(id))
            .await
            .into_response(),
    }
}

async fn delete_ring_plain(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    rings(&s)?
        .delete(&tenant, &ring_id(&id)?)
        .await
        .map_err(ring_error)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn ring_moves(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Path(id): Path<String>,
) -> Result<Json<Vec<crate::domain::edge_ring::RingMoveRecord>>, ApiError> {
    let moves = rings(&s)?
        .moves(&tenant, &ring_id(&id)?)
        .await
        .map_err(ring_error)?;
    Ok(Json(moves))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BootstrapBody {
    release: crate::domain::edge_spoke::DaemonRelease,
    /// Bootstrap the spoke as a hub: its configuration declares `ssh-hub`
    /// and its `host-admin` context allows `ssh.*`.
    #[serde(default)]
    ssh_hub: bool,
}

/// ADR-157 D10: the spoke's hub installs the release there and enrolls it
/// in this tenant, with a token issued for this request alone.
/// `aegis.edge.spoke.bootstrap` over REST: a SEAL envelope runs the tool's pipeline; a plain
/// body takes the bearer path while the route's group is not enforced.
async fn bootstrap_spoke(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    identity: Option<Extension<UserIdentity>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    match route_action(
        s.sealed.as_deref(),
        RouteGroup::Edge,
        "aegis.edge.spoke.bootstrap",
        &[("spoke_id", id.as_str())],
        &body,
    )
    .await
    {
        Routed::Answered(answer) => answer,
        Routed::Plain(body) => match serde_json::from_value::<BootstrapBody>(body) {
            Ok(body) => bootstrap_spoke_plain(
                State(s),
                Extension(tenant),
                identity,
                headers,
                Path(id),
                Json(body),
            )
            .await
            .into_response(),
            Err(e) => {
                ApiError::bad_request(format!("the body could not be read: {e}")).into_response()
            }
        },
    }
}

async fn bootstrap_spoke_plain(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    identity: Option<Extension<UserIdentity>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<BootstrapBody>,
) -> Result<Json<crate::application::host_state_service::HostRun>, ApiError> {
    let token =
        bearer(&headers).ok_or_else(|| ApiError::unauthorized("a bearer token is required"))?;
    let spoke = spoke_id(&id)?;
    let issued = s
        .issue_token
        .issue(&tenant, &actor(&identity), EnrollmentCaller::Bearer(&token))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let host = host_states(&s)?
        .bootstrap_spoke(
            &tenant,
            &spoke,
            &body.release,
            &issued.token,
            body.ssh_hub,
            &crate::application::host_state_service::HostStatePrincipal::Bearer(
                crate::domain::secrets::SensitiveString::new(token),
            ),
        )
        .await
        .map_err(host_state_error)?;
    Ok(Json(host))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReleaseBody {
    target: EdgeTarget,
    release: crate::domain::edge_spoke::DaemonRelease,
}

/// ADR-157 D10: replace the edge daemon of every host the target names, each
/// by a different edge over SSH.
/// `aegis.edge.daemon.release` over REST: a SEAL envelope runs the tool's pipeline; a plain
/// body takes the bearer path while the route's group is not enforced.
async fn release_daemons(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> axum::response::Response {
    match route_action(
        s.sealed.as_deref(),
        RouteGroup::Edge,
        "aegis.edge.daemon.release",
        &[],
        &body,
    )
    .await
    {
        Routed::Answered(answer) => answer,
        Routed::Plain(body) => match serde_json::from_value::<ReleaseBody>(body) {
            Ok(body) => release_daemons_plain(State(s), Extension(tenant), headers, Json(body))
                .await
                .into_response(),
            Err(e) => {
                ApiError::bad_request(format!("the body could not be read: {e}")).into_response()
            }
        },
    }
}

async fn release_daemons_plain(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    headers: HeaderMap,
    Json(body): Json<ReleaseBody>,
) -> Result<Json<crate::application::host_state_service::HubRun>, ApiError> {
    let token =
        bearer(&headers).ok_or_else(|| ApiError::unauthorized("a bearer token is required"))?;
    let run = host_states(&s)?
        .release_daemons(
            &tenant,
            &body.target,
            &body.release,
            &crate::application::host_state_service::HostStatePrincipal::Bearer(
                crate::domain::secrets::SensitiveString::new(token),
            ),
        )
        .await
        .map_err(host_state_error)?;
    Ok(Json(run))
}

/// `aegis.host_state.create` over REST: a SEAL envelope runs the tool's pipeline; a plain
/// body takes the bearer path while the route's group is not enforced.
async fn create_host_state(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    identity: Option<Extension<UserIdentity>>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    match route_action(
        s.sealed.as_deref(),
        RouteGroup::States,
        "aegis.host_state.create",
        &[],
        &body,
    )
    .await
    {
        Routed::Answered(answer) => answer,
        Routed::Plain(body) => match serde_json::from_value::<HostStateBody>(body) {
            Ok(body) => create_host_state_plain(State(s), Extension(tenant), identity, Json(body))
                .await
                .into_response(),
            Err(e) => {
                ApiError::bad_request(format!("the body could not be read: {e}")).into_response()
            }
        },
    }
}

async fn create_host_state_plain(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    identity: Option<Extension<UserIdentity>>,
    Json(body): Json<HostStateBody>,
) -> Result<Json<HostStateView>, ApiError> {
    let saved = host_states(&s)?
        .register(&tenant, &body.manifest_yaml, &actor(&identity))
        .await
        .map_err(host_state_error)?;
    Ok(Json(host_state_view(&saved)))
}

/// `aegis.host_state.update` over REST: a SEAL envelope runs the tool's pipeline; a plain
/// body takes the bearer path while the route's group is not enforced.
async fn update_host_state(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    identity: Option<Extension<UserIdentity>>,
    Path(name): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    match route_action(
        s.sealed.as_deref(),
        RouteGroup::States,
        "aegis.host_state.update",
        &[("name", name.as_str())],
        &body,
    )
    .await
    {
        Routed::Answered(answer) => answer,
        Routed::Plain(body) => match serde_json::from_value::<HostStateBody>(body) {
            Ok(body) => update_host_state_plain(
                State(s),
                Extension(tenant),
                identity,
                Path(name),
                Json(body),
            )
            .await
            .into_response(),
            Err(e) => {
                ApiError::bad_request(format!("the body could not be read: {e}")).into_response()
            }
        },
    }
}

async fn update_host_state_plain(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    identity: Option<Extension<UserIdentity>>,
    Path(name): Path<String>,
    Json(body): Json<HostStateBody>,
) -> Result<Json<HostStateView>, ApiError> {
    let manifest = crate::domain::host_state::HostStateManifest::parse(&body.manifest_yaml)
        .map_err(|p| ApiError::bad_request(p.join("; ")))?;
    if manifest.metadata.name != name {
        return Err(ApiError::bad_request(format!(
            "the manifest names {:?}, not {name:?}",
            manifest.metadata.name
        )));
    }
    let svc = host_states(&s)?;
    svc.get(&tenant, &name).await.map_err(host_state_error)?;
    let saved = svc
        .register(&tenant, &body.manifest_yaml, &actor(&identity))
        .await
        .map_err(host_state_error)?;
    Ok(Json(host_state_view(&saved)))
}

#[derive(Debug, Deserialize)]
struct HostStateSecretBody {
    fields: std::collections::BTreeMap<String, String>,
}

/// ADR-157 D2: store a secret a host state names as `path#field`. The
/// values are write-only.
async fn put_host_state_secret(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Path(path): Path<String>,
    Json(body): Json<HostStateSecretBody>,
) -> Result<StatusCode, ApiError> {
    host_states(&s)?
        .put_secret(&tenant, &path, body.fields)
        .await
        .map_err(host_state_error)?;
    Ok(StatusCode::NO_CONTENT)
}

/// The field names of a host state secret, never their values.
async fn get_host_state_secret(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Path(path): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let fields = host_states(&s)?
        .secret_fields(&tenant, &path)
        .await
        .map_err(host_state_error)?;
    Ok(Json(serde_json::json!({ "path": path, "fields": fields })))
}

/// `aegis.host_state.validate` over REST: a SEAL envelope runs the tool's pipeline; a plain
/// body takes the bearer path while the route's group is not enforced.
async fn validate_host_state(
    State(s): State<EdgeApiState>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    match route_action(
        s.sealed.as_deref(),
        RouteGroup::States,
        "aegis.host_state.validate",
        &[],
        &body,
    )
    .await
    {
        Routed::Answered(answer) => answer,
        Routed::Plain(body) => match serde_json::from_value::<HostStateBody>(body) {
            Ok(body) => validate_host_state_plain(Json(body)).await.into_response(),
            Err(e) => {
                ApiError::bad_request(format!("the body could not be read: {e}")).into_response()
            }
        },
    }
}

async fn validate_host_state_plain(Json(body): Json<HostStateBody>) -> Json<serde_json::Value> {
    let problems =
        crate::application::host_state_service::HostStateService::validate(&body.manifest_yaml);
    Json(serde_json::json!({ "valid": problems.is_empty(), "problems": problems }))
}

async fn get_host_state(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Path(name): Path<String>,
) -> Result<Json<HostStateView>, ApiError> {
    let st = host_states(&s)?
        .get(&tenant, &name)
        .await
        .map_err(host_state_error)?;
    Ok(Json(host_state_view(&st)))
}

/// `aegis.host_state.archive` over REST: a SEAL envelope runs the tool's pipeline; a plain
/// body takes the bearer path while the route's group is not enforced.
async fn archive_host_state(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Path(name): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    match route_action(
        s.sealed.as_deref(),
        RouteGroup::States,
        "aegis.host_state.archive",
        &[("name", name.as_str())],
        &body,
    )
    .await
    {
        Routed::Answered(answer) => answer,
        Routed::Plain(_) => archive_host_state_plain(State(s), Extension(tenant), Path(name))
            .await
            .into_response(),
    }
}

async fn archive_host_state_plain(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Path(name): Path<String>,
) -> Result<StatusCode, ApiError> {
    host_states(&s)?
        .archive(&tenant, &name)
        .await
        .map_err(host_state_error)?;
    Ok(StatusCode::NO_CONTENT)
}

/// `aegis.host_state.plan` over REST: a SEAL envelope runs the tool's pipeline; a plain
/// body takes the bearer path while the route's group is not enforced.
async fn plan_host_state(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    headers: HeaderMap,
    Path(name): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    match route_action(
        s.sealed.as_deref(),
        RouteGroup::States,
        "aegis.host_state.plan",
        &[("name", name.as_str())],
        &body,
    )
    .await
    {
        Routed::Answered(answer) => answer,
        Routed::Plain(_) => plan_host_state_plain(State(s), Extension(tenant), headers, Path(name))
            .await
            .into_response(),
    }
}

async fn plan_host_state_plain(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Result<Json<crate::application::host_state_service::HostStateRun>, ApiError> {
    run_host_state(&s, &tenant, &headers, &name, true).await
}

/// `aegis.host_state.apply` over REST: a SEAL envelope runs the tool's pipeline; a plain
/// body takes the bearer path while the route's group is not enforced.
async fn apply_host_state(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    headers: HeaderMap,
    Path(name): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    match route_action(
        s.sealed.as_deref(),
        RouteGroup::States,
        "aegis.host_state.apply",
        &[("name", name.as_str())],
        &body,
    )
    .await
    {
        Routed::Answered(answer) => answer,
        Routed::Plain(_) => {
            apply_host_state_plain(State(s), Extension(tenant), headers, Path(name))
                .await
                .into_response()
        }
    }
}

async fn apply_host_state_plain(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Result<Json<crate::application::host_state_service::HostStateRun>, ApiError> {
    // The caller's `Idempotency-Key` makes a retry the same apply: hosts
    // that applied are not run again (ADR-157 D6, Update of 2026-12-11).
    let token =
        bearer(&headers).ok_or_else(|| ApiError::unauthorized("a bearer token is required"))?;
    let key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|k| !k.is_empty() && k.len() <= 255);
    let run = host_states(&s)?
        .apply_split(
            &tenant,
            &name,
            &crate::application::host_state_service::HostStatePrincipal::Bearer(
                crate::domain::secrets::SensitiveString::new(token),
            ),
            key,
        )
        .await
        .map_err(host_state_error)?;
    Ok(Json(run))
}

async fn run_host_state(
    s: &EdgeApiState,
    tenant: &TenantId,
    headers: &HeaderMap,
    name: &str,
    check: bool,
) -> Result<Json<crate::application::host_state_service::HostStateRun>, ApiError> {
    let token =
        bearer(headers).ok_or_else(|| ApiError::unauthorized("a bearer token is required"))?;
    let run = host_states(s)?
        .run(
            tenant,
            name,
            check,
            &crate::application::host_state_service::HostStatePrincipal::Bearer(
                crate::domain::secrets::SensitiveString::new(token),
            ),
        )
        .await
        .map_err(host_state_error)?;
    Ok(Json(run))
}

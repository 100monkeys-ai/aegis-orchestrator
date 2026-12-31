// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! ADR-117 §F — `/v1/edge/*` REST surface.
//!
//! Endpoints:
//!
//! | Method | Path | Purpose |
//! | --- | --- | --- |
//! | POST   | /v1/edge/enrollment-tokens | Mint an enrollment JWT. |
//! | GET    | /v1/edge/enrollment-tokens | Who had each one issued; never a token. |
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
//! | POST   | /v1/edge/fleet/invoke      | Dispatch to the resolved fleet (sealed). |
//! | POST   | /v1/edge/fleet/{id}/cancel  | Cancel a running fleet operation. |
//! | GET    | /v1/edge/fleet/runs        | History (in-memory). |
//! | GET    | /v1/edge/fleet/runs/{id}    | Single run detail. |
//!
//! Every action route (each route in
//! [`SEALED_ROUTES`](crate::api::rest::sealed::SEALED_ROUTES)) takes only a
//! SEAL envelope calling its tool and runs it through the tool's pipeline; a
//! bearer without an envelope is refused `401 seal_envelope_required`. The
//! reads and the fleet preview take the bearer.
//!
//! Effective tenant is resolved per ADR-100 / ADR-111 by
//! `tenant_context_middleware`, which inserts a [`TenantId`] into the request
//! extensions. Handlers obtain it via axum's [`Extension`] extractor — they do
//! NOT read any tenant header directly.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Extension, Json, Router};

use crate::api::rest::sealed::{route_action, SealedToolPipeline};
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
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use crate::application::edge::fleet::EdgeFleetResolver;
use crate::application::edge::manage_groups::ManageGroupsService;
use crate::domain::edge::{EdgeGroupId, EdgeSelector, EdgeTarget};
use crate::domain::edge_enrollment::{EnrollmentIssue, EnrollmentIssueLog};
use crate::domain::shared_kernel::{NodeId, TenantId};
use crate::infrastructure::edge::EdgeConnectionRegistry;

/// Bundle of edge services consumed by the router.
#[derive(Clone)]
pub struct EdgeApiState {
    pub edge_repo: Arc<dyn crate::domain::edge::EdgeDaemonRepository>,
    pub group_service: Arc<ManageGroupsService>,
    pub resolver: Arc<EdgeFleetResolver>,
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
    /// Who had each enrollment token issued; `None` without a database.
    pub enrollment_issues: Option<Arc<dyn EnrollmentIssueLog>>,
    /// Where the vault's audit rows go (ADR-150 V7): every host state secret
    /// write, answered or refused, appends one (aegis-architecture ITEM-183).
    pub vault_audit: Arc<dyn crate::domain::vault_audit::VaultAuditSink>,
    /// The teams, to find the one a request acts in; `None` without a
    /// database, when a team's host state secret write fails closed.
    pub teams: Option<Arc<dyn crate::domain::team::TeamRepository>>,
    /// The memberships, for the caller's role in that team.
    pub memberships: Option<Arc<dyn crate::domain::team::MembershipRepository>>,
    /// The `aegis.secret.*` tools' store, for the key a browser encrypts a
    /// secret's new value to; `None` where no secret tool runs.
    pub secret_writes: Option<Arc<crate::application::secret_write_service::SecretWriteService>>,
}

/// Mount the `/v1/edge` router.
pub fn router(state: EdgeApiState) -> Router {
    Router::new()
        .route(
            "/v1/edge/enrollment-tokens",
            get(list_enrollment_issues).post(post_enrollment_token),
        )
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
        .route("/v1/host-states/{name}/versions", get(host_state_versions))
        .route(
            "/v1/host-states/{name}/versions/{version}",
            get(host_state_version),
        )
        .route(
            "/v1/host-states/{name}/versions/{version}/changes-from/{against}",
            get(host_state_version_changes),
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
            "/v1/provider-states/{name}/versions",
            get(provider_state_versions),
        )
        .route(
            "/v1/provider-states/{name}/versions/{version}",
            get(provider_state_version),
        )
        .route(
            "/v1/provider-states/{name}/versions/{version}/changes-from/{against}",
            get(provider_state_version_changes),
        )
        .route("/v1/provider-states/{name}/plan", post(plan_provider_state))
        .route(
            "/v1/provider-states/{name}/apply",
            post(apply_provider_state),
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
        .route("/v1/vault/secrets/list", post(list_vault_secrets))
        .route("/v1/vault/secrets", post(write_vault_secret))
        .route("/v1/vault/secrets/key", get(vault_secret_key))
        .route("/v1/vault/secrets/delete", post(delete_vault_secret))
        .with_state(state)
}

/// `aegis.secret.list` over REST: the workspace's vault, one level under a
/// path in the workspace or the host-state store, with the field names of
/// the secret at it. Names only. The route takes a SEAL envelope calling
/// the tool, and the tool's pipeline runs it.
async fn list_vault_secrets(
    State(s): State<EdgeApiState>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    route_action(s.sealed.as_deref(), "aegis.secret.list", &[], &body).await
}

/// The key of the request's workspace that a browser encrypts a secret's new
/// value to before it sends the write (AEGIS ADR-166, clause 17). A public
/// key: it opens nothing.
async fn vault_secret_key(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
) -> Result<Json<crate::application::secret_write_service::SubmissionKey>, ApiError> {
    let unavailable = |message: &str| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "vault_unavailable",
            message,
        )
    };
    let service = s
        .secret_writes
        .as_ref()
        .ok_or_else(|| unavailable("this node keeps no workspace secrets"))?;
    service
        .submission_key(&tenant)
        .await
        .map(Json)
        .map_err(|e| unavailable(&e))
}

/// `aegis.secret.write` over REST: the tool's pipeline holds its card,
/// which shows the value's length and the code of its encrypted form, never it,
/// so the route answers 202 until the person approves.
async fn write_vault_secret(
    State(s): State<EdgeApiState>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    route_action(s.sealed.as_deref(), "aegis.secret.write", &[], &body).await
}

/// `aegis.secret.delete` over REST: a field, or the whole secret, after
/// the tool's card.
async fn delete_vault_secret(
    State(s): State<EdgeApiState>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    route_action(s.sealed.as_deref(), "aegis.secret.delete", &[], &body).await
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

/// `aegis.edge.enrollment.issue` over REST: the route takes a SEAL envelope calling the
/// tool and runs it through the tool's pipeline.
async fn post_enrollment_token(
    State(s): State<EdgeApiState>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    route_action(
        s.sealed.as_deref(),
        "aegis.edge.enrollment.issue",
        &[],
        &body,
    )
    .await
}

/// How many issues one answer holds, the newest.
const ENROLLMENT_ISSUES_LISTED: i64 = 200;

/// Who had the workspace's enrollment tokens issued, and by which door,
/// newest first. It holds no token.
async fn list_enrollment_issues(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
) -> Result<Json<Vec<EnrollmentIssue>>, ApiError> {
    let log = s.enrollment_issues.as_ref().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "this node has no database, so it keeps no record of issued tokens",
        )
    })?;
    log.list(&tenant, ENROLLMENT_ISSUES_LISTED)
        .await
        .map(Json)
        .map_err(|e| ApiError::internal(e.to_string()))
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
    /// The labels the host advertises, among them the security contexts it
    /// holds ([`crate::domain::edge::SECURITY_CONTEXTS_LABEL`]) and those it
    /// has closed (`CLOSED_CONTEXTS_LABEL` of the edge daemon).
    labels: std::collections::HashMap<String, String>,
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
        labels: edge.capabilities.custom_labels.clone(),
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

/// `aegis.edge.host.update` over REST: the route takes a SEAL envelope calling the
/// tool and runs it through the tool's pipeline.
async fn patch_host(
    State(s): State<EdgeApiState>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    route_action(
        s.sealed.as_deref(),
        "aegis.edge.host.update",
        &[("node_id", id.as_str())],
        &body,
    )
    .await
}

/// `aegis.edge.host.revoke` over REST: the route takes a SEAL envelope calling the
/// tool and runs it through the tool's pipeline.
async fn delete_host(
    State(s): State<EdgeApiState>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    route_action(
        s.sealed.as_deref(),
        "aegis.edge.host.revoke",
        &[("node_id", id.as_str())],
        &body,
    )
    .await
}

// ── Groups ─────────────────────────────────────────────────────────────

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

/// `aegis.edge.group.create` over REST: the route takes a SEAL envelope calling the
/// tool and runs it through the tool's pipeline.
async fn create_group(
    State(s): State<EdgeApiState>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    route_action(s.sealed.as_deref(), "aegis.edge.group.create", &[], &body).await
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

/// `aegis.edge.group.update` over REST: the route takes a SEAL envelope calling the
/// tool and runs it through the tool's pipeline.
async fn patch_group(
    State(s): State<EdgeApiState>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    route_action(
        s.sealed.as_deref(),
        "aegis.edge.group.update",
        &[("group_id", id.as_str())],
        &body,
    )
    .await
}

/// `aegis.edge.group.delete` over REST: the route takes a SEAL envelope calling the
/// tool and runs it through the tool's pipeline.
async fn delete_group(
    State(s): State<EdgeApiState>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    route_action(
        s.sealed.as_deref(),
        "aegis.edge.group.delete",
        &[("group_id", id.as_str())],
        &body,
    )
    .await
}

fn map_group_err(e: crate::application::edge::manage_groups::ManageGroupError) -> ApiError {
    use crate::application::edge::manage_groups::ManageGroupError;
    match e {
        ManageGroupError::Exists => ApiError::conflict("group exists"),
        ManageGroupError::NotFound => ApiError::not_found("group"),
        ManageGroupError::CrossTenant => ApiError::not_found("group"),
        ManageGroupError::Name => ApiError::bad_request(e.to_string()),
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

/// `aegis.edge.fleet.invoke` over REST: the route takes a SEAL envelope calling the
/// tool and runs it through the tool's pipeline.
async fn fleet_invoke(
    State(s): State<EdgeApiState>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    route_action(s.sealed.as_deref(), "aegis.edge.fleet.invoke", &[], &body).await
}

/// Cancel a fleet command. Only the tenant that invoked it, or an
/// operator whose role may write, may cancel it (ADR-117 §F; ADR-073 §3e,
/// §12); anyone else is answered as for a command that does not exist.
/// `aegis.edge.fleet.cancel` over REST: the route takes a SEAL envelope calling the
/// tool and runs it through the tool's pipeline.
async fn fleet_cancel(
    State(s): State<EdgeApiState>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    route_action(
        s.sealed.as_deref(),
        "aegis.edge.fleet.cancel",
        &[("fleet_command_id", id.as_str())],
        &body,
    )
    .await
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
    use crate::application::edge::fleet::EdgeFleetResolver;
    use crate::application::edge::manage_groups::ManageGroupsService;
    use crate::domain::cluster::NodePeerStatus;
    use crate::domain::edge::{
        EdgeDaemon, EdgeDaemonRepository, EdgeGroup, EdgeGroupId, EdgeGroupRepoError,
        EdgeGroupRepository,
    };
    use crate::domain::shared_kernel::TenantId;
    use crate::infrastructure::edge::EdgeConnectionRegistry;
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
        build_state_with_repo_and_registry(Arc::new(StubEdgeRepo), EdgeConnectionRegistry::new())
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

    /// Issues kept in process.
    #[derive(Default)]
    struct IssuesInMemory(tokio::sync::Mutex<Vec<(TenantId, EnrollmentIssue)>>);

    #[async_trait::async_trait]
    impl EnrollmentIssueLog for IssuesInMemory {
        async fn record(&self, tenant: &TenantId, issue: &EnrollmentIssue) -> anyhow::Result<()> {
            self.0.lock().await.push((tenant.clone(), issue.clone()));
            Ok(())
        }
        async fn list(&self, tenant: &TenantId, _: i64) -> anyhow::Result<Vec<EnrollmentIssue>> {
            let issues = self.0.lock().await;
            Ok(issues
                .iter()
                .filter(|(of, _)| of == tenant)
                .map(|(_, issue)| issue.clone())
                .collect())
        }
    }

    /// A workspace reads who asked for its machines' tokens, and no other's.
    #[tokio::test]
    async fn a_workspace_reads_who_issued_its_machines_tokens() {
        let log = Arc::new(IssuesInMemory::default());
        for (tenant, who) in [("t-ours", "person-1"), ("t-theirs", "person-2")] {
            let now = chrono::Utc::now();
            log.record(
                &TenantId::new(tenant).unwrap(),
                &EnrollmentIssue {
                    issued_by: who.to_string(),
                    door: "seal_session".to_string(),
                    reference: Some("exec-1".to_string()),
                    machine_name: "web-1".to_string(),
                    issued_at: now,
                    expires_at: now,
                    machine: Default::default(),
                },
            )
            .await
            .unwrap();
        }
        let mut state = build_state();
        state.enrollment_issues = Some(log);
        let app = router(state).layer(Extension(TenantId::new("t-ours").unwrap()));
        let response = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/v1/edge/enrollment-tokens")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let issues: Vec<serde_json::Value> = serde_json::from_slice(&body).unwrap();
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert_eq!(issues[0]["issued_by"], "person-1");
        assert_eq!(issues[0]["door"], "seal_session");
        assert_eq!(issues[0]["machine_name"], "web-1");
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

    // ── Display-name projection ────────────────────────────────────────
    //
    // The hosts list carries each host's display name as `name`, which the
    // `aegis.edge.host.update` tool sets.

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
        let group_service = Arc::new(ManageGroupsService::new(group_repo.clone()));
        let resolver = Arc::new(EdgeFleetResolver::new(
            edge_repo.clone(),
            group_repo,
            conn_registry.clone(),
            Arc::new(crate::domain::edge_spoke::InMemorySpokeRepository::default()),
        ));
        EdgeApiState {
            edge_repo,
            group_service,
            resolver,
            connection_registry: conn_registry,
            host_states: None,
            provider_states: None,
            sealed: None,
            enrollment_issues: None,
            vault_audit: Arc::new(
                crate::infrastructure::repositories::postgres_vault_audit::InMemoryVaultAuditSink::new(),
            ),
            teams: None,
            memberships: None,
            secret_writes: None,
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

    /// The labels a host advertises reach its owner: Zaru's host page shows
    /// them, and an edge names its closed security contexts in one
    /// (zaru ITEM-2125).
    #[tokio::test]
    async fn list_hosts_emits_the_labels_a_host_advertises() {
        let tenant = TenantId::new("t-consumer").unwrap();
        let repo = Arc::new(InMemoryEdgeRepo::new());
        let mut edge = seed_edge(NodeId::new(), &tenant, "home-laptop");
        edge.capabilities
            .custom_labels
            .insert("region".to_string(), "home".to_string());
        repo.seed(edge).await;

        let req = HttpRequest::builder()
            .method("GET")
            .uri("/v1/edge/hosts")
            .header("X-Tenant-Id", "t-consumer")
            .body(Body::empty())
            .unwrap();
        let resp = router_with_repo(repo).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).expect("json body");
        assert_eq!(v[0]["labels"], serde_json::json!({ "region": "home" }));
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

    /// ADR-157 D11, the Update of 2026-12-07: provider registrations are
    /// read over REST. A workspace lists the platform's registrations with
    /// its own, and does not see another workspace's.
    #[tokio::test]
    async fn provider_registrations_are_listed_and_read_per_workspace() {
        use crate::application::provider_state_service::ProviderStateService;
        use crate::domain::provider_registration::InMemoryProviderRegistrationRepository;
        use crate::domain::provider_state::InMemoryProviderStateRepository;
        let cloudflare = serde_json::from_value(serde_json::json!({
            "name": "cloudflare", "server": "cloudflare",
            "kinds": [{ "kind": "dns_record", "mode": "code", "tool": "execute", "generator": "cloudflare" }],
        }))
        .unwrap();
        let service = Arc::new(ProviderStateService::new(
            Arc::new(InMemoryProviderStateRepository::default()),
            Arc::new(InMemoryProviderRegistrationRepository::with_platform(vec![
                cloudflare,
            ])),
        ));
        let labels = serde_json::from_value(serde_json::json!({
            "name": "gh-labels", "server": "github-ab12cd34",
            "kinds": [{ "kind": "label", "mode": "tools", "identity": ["owner", "repo", "name"],
                        "read": "get_label", "create": "create_label" }],
        }))
        .unwrap();
        service
            .save_provider(&TenantId::new("u-a").unwrap(), labels, "alice")
            .await
            .unwrap();
        let mut state = build_state();
        state.provider_states = Some(service);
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
        let get = |uri: &str, tenant: &str| {
            HttpRequest::builder()
                .method("GET")
                .uri(uri)
                .header("X-Tenant-Id", tenant)
                .body(Body::empty())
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

        let (status, v) = json_of(
            app.clone()
                .oneshot(get("/v1/provider-registrations", "u-a"))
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

        let (status, v) = json_of(
            app.clone()
                .oneshot(get("/v1/provider-registrations/gh-labels", "u-a"))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["server"], "github-ab12cd34");
        assert_eq!(v["created_by"], "alice");

        let resp = app
            .clone()
            .oneshot(get("/v1/provider-registrations/gh-labels", "u-b"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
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
        assert_eq!(SEALED_ROUTES.len(), 32);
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

    /// Each edge and state action route, sent a bearer and no envelope, is
    /// refused `401 seal_envelope_required`: whatever the body, with or
    /// without a SEAL pipeline on the node, no route runs an effect of its
    /// own and none hands the request to the pipeline.
    #[tokio::test]
    async fn every_edge_and_state_action_route_refuses_a_bearer_without_an_envelope() {
        use crate::api::rest::sealed::SEALED_ROUTES;
        const VALUE: &str = "11111111-2222-3333-4444-555555555555";
        assert_eq!(SEALED_ROUTES.len(), 32);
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
            // The body each route's bearer path read, and none.
            let plain = serde_json::json!({
                "name": VALUE,
                "issued_to": "alice",
                "manifest_yaml": "apiVersion: 100monkeys.ai/v1\n",
            });
            for (body, with_pipeline) in [
                (Some(plain.clone()), true),
                (None, true),
                (Some(plain), false),
                (None, false),
            ] {
                let pipeline = Arc::new(RecordingPipeline::default());
                let app = if with_pipeline {
                    sealed_router(pipeline.clone())
                } else {
                    let mut state = build_state();
                    state.sealed = None;
                    router(state).layer(from_fn(
                        |mut req: axum::extract::Request, next: Next| async move {
                            req.extensions_mut()
                                .insert(TenantId::new("t-sealed").unwrap());
                            next.run(req).await
                        },
                    ))
                };
                let req = HttpRequest::builder()
                    .method(route.method)
                    .uri(&uri)
                    .header("Authorization", "Bearer caller-jwt")
                    .header("content-type", "application/json")
                    .body(match &body {
                        Some(body) => Body::from(body.to_string()),
                        None => Body::empty(),
                    })
                    .unwrap();
                let resp = app.oneshot(req).await.unwrap();
                let status = resp.status();
                let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
                    .await
                    .unwrap();
                let answer: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
                let method = route.method;
                let given = if body.is_some() {
                    "a plain body"
                } else {
                    "no body"
                };
                assert_eq!(
                    status,
                    StatusCode::UNAUTHORIZED,
                    "{method} {uri} with a bearer and {given} (pipeline: {with_pipeline}): {answer}"
                );
                assert_eq!(
                    answer["error"], "seal_envelope_required",
                    "{method} {uri} with a bearer and {given} (pipeline: {with_pipeline})"
                );
                assert!(
                    pipeline.calls.lock().unwrap().is_empty(),
                    "{method} {uri} ran a sealed call without an envelope"
                );
            }
        }
        // No route keeps a bearer path to fall back on.
        let source = include_str!("edge.rs");
        let plain_paths: Vec<&str> = source
            .lines()
            .map(str::trim_start)
            .filter(|line| line.starts_with("async fn ") || line.starts_with("fn "))
            .filter(|line| line.contains("_plain("))
            .collect();
        assert!(
            plain_paths.is_empty(),
            "bearer paths remain: {plain_paths:?}"
        );
    }

    /// A provider state is planned and applied over REST as a host state
    /// is (ADR-157 D11): the route takes a SEAL envelope calling
    /// `aegis.provider_state.plan` or `apply` with its name, and runs it
    /// through the tool's pipeline, where the apply's approval card is.
    #[tokio::test]
    async fn a_provider_state_is_planned_and_applied_through_seal() {
        for (uri, tool) in [
            (
                "/v1/provider-states/edge-lb/plan",
                "aegis.provider_state.plan",
            ),
            (
                "/v1/provider-states/edge-lb/apply",
                "aegis.provider_state.apply",
            ),
        ] {
            let pipeline = Arc::new(RecordingPipeline::default());
            let status = send(
                sealed_router(pipeline.clone()),
                "POST",
                uri,
                envelope(tool, serde_json::json!({ "name": "edge-lb" })),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "POST {uri} did not run {tool}");
            let calls = pipeline.calls.lock().unwrap().clone();
            assert_eq!(
                calls.len(),
                1,
                "POST {uri} ran {} sealed calls",
                calls.len()
            );
            assert_eq!(calls[0]["params"]["name"], tool, "POST {uri}");

            // Signed for another state, it never reaches the pipeline.
            let pipeline = Arc::new(RecordingPipeline::default());
            let status = send(
                sealed_router(pipeline.clone()),
                "POST",
                uri,
                envelope(tool, serde_json::json!({ "name": "platform-dns" })),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{tool} at {uri}");
            assert!(pipeline.calls.lock().unwrap().is_empty());
        }
    }

    /// The workspace's vault is listed, written and deleted through SEAL:
    /// each route runs its own tool's call through the pipeline, which holds
    /// the tool's card and audit, and refuses an envelope calling another.
    #[tokio::test]
    async fn a_workspace_secret_is_listed_written_and_deleted_through_seal() {
        let routes = [
            (
                "/v1/vault/secrets/list",
                "aegis.secret.list",
                serde_json::json!({ "store": "workspace", "path": "github" }),
            ),
            (
                "/v1/vault/secrets",
                "aegis.secret.write",
                serde_json::json!({
                    "store": "workspace",
                    "path": "github",
                    "field": "token",
                    "value": "v"
                }),
            ),
            (
                "/v1/vault/secrets/delete",
                "aegis.secret.delete",
                serde_json::json!({
                    "store": "host_state",
                    "path": "web/tls",
                    "field": "key"
                }),
            ),
        ];
        for (uri, tool, arguments) in &routes {
            let pipeline = Arc::new(RecordingPipeline::default());
            let status = send(
                sealed_router(pipeline.clone()),
                "POST",
                uri,
                envelope(tool, arguments.clone()),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "POST {uri} did not run {tool}");
            let calls = pipeline.calls.lock().unwrap();
            assert_eq!(
                calls.len(),
                1,
                "POST {uri} ran {} sealed calls",
                calls.len()
            );
            assert_eq!(calls[0]["params"]["name"], *tool, "POST {uri}");
            assert_eq!(calls[0]["params"]["arguments"], *arguments, "POST {uri}");
        }
        // A delete or a write signed for the list route never runs.
        for (uri, _, _) in &routes[..1] {
            for (_, other, arguments) in &routes[1..] {
                let pipeline = Arc::new(RecordingPipeline::default());
                let status = send(
                    sealed_router(pipeline.clone()),
                    "POST",
                    uri,
                    envelope(other, arguments.clone()),
                )
                .await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{other} at {uri}");
                assert!(pipeline.calls.lock().unwrap().is_empty());
            }
        }
    }

    /// The key a browser encrypts a secret to is answered for the request's
    /// own workspace, its public half alone; a node with no vault answers 503.
    #[tokio::test]
    async fn a_workspaces_key_for_new_values_is_answered_without_its_private_half() {
        use crate::application::secret_write_service::SecretWriteService;
        use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
        let app = |writes: Option<Arc<SecretWriteService>>| {
            let mut state = build_state();
            state.secret_writes = writes;
            router(state).layer(from_fn(
                |mut req: axum::extract::Request, next: Next| async move {
                    req.extensions_mut()
                        .insert(TenantId::new("t-sealed").unwrap());
                    next.run(req).await
                },
            ))
        };
        let request = || {
            HttpRequest::builder()
                .uri("/v1/vault/secrets/key")
                .body(Body::empty())
                .unwrap()
        };
        let service = Arc::new(SecretWriteService::new(Arc::new(
            SecretsManager::from_store(
                Arc::new(TestSecretStore::new()),
                Arc::new(crate::infrastructure::event_bus::EventBus::new(16)),
            ),
        )));
        let res = app(Some(service)).oneshot(request()).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
            .await
            .unwrap();
        let key: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let mut members: Vec<&String> = key.as_object().unwrap().keys().collect();
        members.sort();
        assert_eq!(members, ["key_id", "public_key"]);

        let none = app(None).oneshot(request()).await.unwrap();
        assert_eq!(none.status(), StatusCode::SERVICE_UNAVAILABLE);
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

    /// zaru ITEM-2333: the stored versions of a host state and of a provider
    /// state are read over REST as `get` reads them for an agent: the list
    /// without the texts, one version whole, and what changed between two, in
    /// the request's workspace only. An archived state's versions stay
    /// readable by their number.
    #[tokio::test]
    async fn stored_versions_of_a_state_are_read_and_compared_over_rest() {
        use crate::application::edge::dispatch_to_edge::DispatchToEdgeService;
        use crate::application::edge::fleet::{FleetDispatcher, FleetRegistry};
        use crate::application::host_state_service::HostStateService;
        use crate::application::provider_state_service::ProviderStateService;
        use crate::domain::host_state::{
            HostState, HostStateManifest, HostStateRepository, HostStateStatus,
        };
        use crate::domain::provider_registration::InMemoryProviderRegistrationRepository;
        use crate::domain::provider_state::InMemoryProviderStateRepository;
        use crate::domain::repository::RepositoryError;
        use crate::domain::state_versions::StateVersion;

        /// The versions of `motd` in the workspace `u-a`, and nothing else.
        struct Kept(Vec<StateVersion>);

        #[async_trait::async_trait]
        impl HostStateRepository for Kept {
            async fn save_version(
                &self,
                _: &TenantId,
                _: &str,
                _: &HostStateManifest,
                _: &str,
            ) -> Result<HostState, RepositoryError> {
                Err(RepositoryError::Database("not exercised".into()))
            }
            async fn get_active(
                &self,
                _: &TenantId,
                _: &str,
            ) -> Result<Option<HostState>, RepositoryError> {
                Ok(None)
            }
            async fn get_version(
                &self,
                _: &TenantId,
                _: &str,
                _: i32,
            ) -> Result<Option<HostState>, RepositoryError> {
                Ok(None)
            }
            async fn list_versions(
                &self,
                tenant: &TenantId,
                name: &str,
            ) -> Result<Vec<StateVersion>, RepositoryError> {
                Ok(if tenant.as_str() == "u-a" && name == "motd" {
                    self.0.clone()
                } else {
                    Vec::new()
                })
            }
            async fn list_active(&self, _: &TenantId) -> Result<Vec<HostState>, RepositoryError> {
                Ok(vec![])
            }
            async fn archive(&self, _: &TenantId, _: &str) -> Result<bool, RepositoryError> {
                Ok(false)
            }
        }

        let stored = |version: i32, status: HostStateStatus, text: &str| StateVersion {
            version,
            status,
            manifest_yaml: format!("kind: HostState\nmotd: {text}\n"),
            created_by: "alice".to_string(),
            created_at: chrono::Utc::now(),
        };
        let mut state = build_state();
        let dispatch = Arc::new(DispatchToEdgeService::new(
            state.edge_repo.clone(),
            state.connection_registry.clone(),
        ));
        let host_states = Arc::new(HostStateService::new(
            Arc::new(Kept(vec![
                stored(2, HostStateStatus::Active, "hello"),
                stored(1, HostStateStatus::Archived, "hi"),
            ])),
            state.resolver.clone(),
            Arc::new(FleetDispatcher::new(dispatch, FleetRegistry::new())),
            None,
        ));
        state.host_states = Some(host_states);

        const DNS: &str = "apiVersion: 100monkeys.ai/v1\nkind: ProviderState\nmetadata: { name: zaru-dns }\nspec:\n  provider: cloudflare\n  resources:\n    - { id: api, kind: dns_record, zone: myzaru.com, type: CNAME, name: api.myzaru.com, content: lb.myzaru.com }\n";
        let cloudflare = serde_json::from_value(serde_json::json!({
            "name": "cloudflare", "server": "cloudflare",
            "kinds": [{ "kind": "dns_record", "mode": "code", "tool": "execute", "generator": "cloudflare" }],
        }))
        .unwrap();
        let provider_states = Arc::new(ProviderStateService::new(
            Arc::new(InMemoryProviderStateRepository::default()),
            Arc::new(InMemoryProviderRegistrationRepository::with_platform(vec![
                cloudflare,
            ])),
        ));
        let alice = TenantId::new("u-a").unwrap();
        provider_states
            .register(&alice, DNS, "alice")
            .await
            .unwrap();
        provider_states
            .register(
                &alice,
                &DNS.replace("lb.myzaru.com", "lb2.myzaru.com"),
                "alice",
            )
            .await
            .unwrap();
        state.provider_states = Some(provider_states.clone());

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
        let read = |uri: &'static str, tenant: &'static str| {
            let app = app.clone();
            async move {
                let req = HttpRequest::builder()
                    .method("GET")
                    .uri(uri)
                    .header("X-Tenant-Id", tenant)
                    .body(Body::empty())
                    .unwrap();
                let resp = app.oneshot(req).await.unwrap();
                let status = resp.status();
                let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
                    .await
                    .unwrap();
                let v = serde_json::from_slice::<serde_json::Value>(&body).unwrap_or_default();
                (status, v)
            }
        };
        let has = |v: &serde_json::Value, line: &str| {
            let diff = v["compared"]["diff"].as_str().unwrap_or_default();
            diff.lines().any(|l| l == line)
        };

        // A host state: every stored version, the newest first, without its text.
        let (status, v) = read("/v1/host-states/motd/versions", "u-a").await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["name"], "motd", "{v}");
        let listed = v["versions"].as_array().expect("versions");
        assert_eq!(listed.len(), 2, "{v}");
        assert_eq!(listed[0]["version"], 2, "{v}");
        assert_eq!(listed[0]["status"], "active", "{v}");
        assert_eq!(listed[1]["version"], 1, "{v}");
        assert_eq!(listed[1]["status"], "archived", "{v}");
        assert_eq!(listed[1]["created_by"], "alice", "{v}");
        assert_eq!(
            listed[1]["manifest_sha256"].as_str().map(str::len),
            Some(64),
            "{v}"
        );
        assert!(listed[1].get("manifest_yaml").is_none(), "{v}");
        assert!(v.get("version").is_none(), "{v}");
        assert!(v.get("compared").is_none(), "{v}");

        // One version, whole.
        let (status, v) = read("/v1/host-states/motd/versions/1", "u-a").await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["version"]["version"], 1, "{v}");
        assert_eq!(v["version"]["status"], "archived", "{v}");
        assert_eq!(
            v["version"]["manifest_yaml"], "kind: HostState\nmotd: hi\n",
            "{v}"
        );
        assert_eq!(v["versions"].as_array().map(Vec::len), Some(2), "{v}");

        // What changed from one version to another.
        let (status, v) = read("/v1/host-states/motd/versions/2/changes-from/1", "u-a").await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["compared"]["from"], 1, "{v}");
        assert_eq!(v["compared"]["to"], 2, "{v}");
        assert_eq!(v["compared"]["changed"], true, "{v}");
        assert!(has(&v, "- motd: hi"), "{v}");
        assert!(has(&v, "+ motd: hello"), "{v}");
        assert!(has(&v, "  kind: HostState"), "{v}");

        // A version that was never stored, and one that is no number.
        let (status, v) = read("/v1/host-states/motd/versions/7", "u-a").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{v}");
        assert_eq!(v["message"], "motd has no version 7; it has 2, 1", "{v}");
        let (status, v) = read("/v1/host-states/motd/versions/first", "u-a").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
        assert!(
            v["message"].as_str().is_some_and(|m| m.contains("`version`")),
            "{v}"
        );
        let (status, v) = read("/v1/host-states/motd/versions/2/changes-from/0", "u-a").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
        assert!(
            v["message"].as_str().is_some_and(|m| m.contains("`against`")),
            "{v}"
        );

        // Another workspace reads none of them.
        for uri in [
            "/v1/host-states/motd/versions",
            "/v1/host-states/motd/versions/1",
            "/v1/host-states/motd/versions/2/changes-from/1",
            "/v1/provider-states/zaru-dns/versions",
            "/v1/provider-states/zaru-dns/versions/1",
            "/v1/provider-states/zaru-dns/versions/2/changes-from/1",
        ] {
            let (status, v) = read(uri, "u-b").await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {v}");
            assert!(v.get("versions").is_none(), "{uri}: {v}");
        }

        // A provider state, the same.
        let (status, v) = read("/v1/provider-states/zaru-dns/versions", "u-a").await;
        assert_eq!(status, StatusCode::OK, "{v}");
        let listed = v["versions"].as_array().expect("versions");
        assert_eq!(listed.len(), 2, "{v}");
        assert_eq!(listed[0]["version"], 2, "{v}");
        assert_eq!(listed[0]["status"], "active", "{v}");
        assert_eq!(listed[1]["status"], "archived", "{v}");
        assert!(listed[1].get("manifest_yaml").is_none(), "{v}");
        let (status, v) =
            read("/v1/provider-states/zaru-dns/versions/2/changes-from/1", "u-a").await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert_eq!(v["compared"]["changed"], true, "{v}");
        let diff = v["compared"]["diff"].as_str().unwrap_or_default();
        let line = |sign: &str, text: &str| {
            diff.lines()
                .any(|l| l.starts_with(sign) && l.contains(text))
        };
        assert!(line("- ", "content: lb.myzaru.com"), "{diff}");
        assert!(line("+ ", "content: lb2.myzaru.com"), "{diff}");

        // Archived: the state itself is not found, and each version still is.
        provider_states.archive(&alice, "zaru-dns").await.unwrap();
        let (status, v) = read("/v1/provider-states/zaru-dns", "u-a").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{v}");
        let (status, v) = read("/v1/provider-states/zaru-dns/versions", "u-a").await;
        assert_eq!(status, StatusCode::OK, "{v}");
        let listed = v["versions"].as_array().expect("versions");
        assert_eq!(listed[0]["status"], "archived", "{v}");
        assert_eq!(listed[1]["status"], "archived", "{v}");
        let (status, v) = read("/v1/provider-states/zaru-dns/versions/1", "u-a").await;
        assert_eq!(status, StatusCode::OK, "{v}");
        assert!(
            v["version"]["manifest_yaml"]
                .as_str()
                .is_some_and(|text| text.contains("content: lb.myzaru.com")),
            "{v}"
        );
    }

    /// ADR-157 Update host-state-from-the-cut-2026-12-22, H4: a step whose
    /// pinned version is no longer the active one is refused as a conflict,
    /// and the sentence naming both versions reaches the caller.
    #[test]
    fn a_moved_host_state_is_a_conflict() {
        use crate::application::host_state_service::HostStateError;
        let e = host_state_error(HostStateError::Moved("v3 is active, not v2".into()));
        assert_eq!(e.status, StatusCode::CONFLICT.as_u16());
        assert_eq!(e.message, "v3 is active, not v2");
    }
}

// ── Host state (ADR-157 D2) ────────────────────────────────────────────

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
        E::Unavailable(_) => ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            e.to_string(),
        ),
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

/// `aegis.provider_state.create` over REST: the route takes a SEAL envelope calling the
/// tool and runs it through the tool's pipeline.
async fn create_provider_state(
    State(s): State<EdgeApiState>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    route_action(
        s.sealed.as_deref(),
        "aegis.provider_state.create",
        &[],
        &body,
    )
    .await
}

/// `aegis.provider_state.update` over REST: the route takes a SEAL envelope calling the
/// tool and runs it through the tool's pipeline.
async fn update_provider_state(
    State(s): State<EdgeApiState>,
    Path(name): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    route_action(
        s.sealed.as_deref(),
        "aegis.provider_state.update",
        &[("name", name.as_str())],
        &body,
    )
    .await
}

/// `aegis.provider_state.validate` over REST: the route takes a SEAL envelope calling the
/// tool and runs it through the tool's pipeline.
async fn validate_provider_state(
    State(s): State<EdgeApiState>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    route_action(
        s.sealed.as_deref(),
        "aegis.provider_state.validate",
        &[],
        &body,
    )
    .await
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

/// Whether the caller sees `tenant`'s own provider registrations (DEC-159
/// c3): in a team's workspace its active owner and admins do. A request with
/// no identity does not; a role that cannot be read is answered 503.
async fn sees_registrations(
    s: &EdgeApiState,
    identity: Option<&UserIdentity>,
    tenant: &TenantId,
) -> Result<bool, ApiError> {
    if !tenant.is_team() {
        return Ok(true);
    }
    let Some(person) = identity else {
        return Ok(false);
    };
    crate::application::registration_authority::authority_in(
        s.teams.as_deref(),
        s.memberships.as_deref(),
        &person.sub,
        tenant,
    )
    .await
    .map_err(|sentence| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "membership_unavailable",
            sentence,
        )
    })
}

/// The platform's registrations and the workspace's own. A team's own are
/// left out for anyone but its owner and admins, and the header
/// `x-aegis-note` then says so.
async fn list_provider_registrations(
    State(s): State<EdgeApiState>,
    identity: Option<Extension<UserIdentity>>,
    Extension(tenant): Extension<TenantId>,
) -> Result<axum::response::Response, ApiError> {
    let service = provider_states(&s)?;
    let whole = sees_registrations(&s, identity.as_ref().map(|i| &i.0), &tenant).await?;
    let list = if whole {
        service.list_providers(&tenant).await
    } else {
        service.list_platform_providers(&tenant).await
    }
    .map_err(provider_state_error)?;
    let views: Vec<ProviderRegistrationView> =
        list.iter().map(provider_registration_view).collect();
    let mut answer = Json(views).into_response();
    if !whole {
        answer.headers_mut().insert(
            "x-aegis-note",
            axum::http::HeaderValue::from_static(
                crate::application::provider_state_service::TEAM_PROVIDERS_NOTE,
            ),
        );
    }
    Ok(answer)
}

/// `aegis.provider_state.provider.put` over REST: the route takes a SEAL envelope calling the
/// tool and runs it through the tool's pipeline.
async fn create_provider_registration(
    State(s): State<EdgeApiState>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    route_action(
        s.sealed.as_deref(),
        "aegis.provider_state.provider.put",
        &[],
        &body,
    )
    .await
}

/// `aegis.provider_state.provider.put` over REST: the route takes a SEAL envelope calling the
/// tool and runs it through the tool's pipeline.
async fn update_provider_registration(
    State(s): State<EdgeApiState>,
    Path(name): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    route_action(
        s.sealed.as_deref(),
        "aegis.provider_state.provider.put",
        &[("registration.name", name.as_str())],
        &body,
    )
    .await
}

async fn get_provider_registration(
    State(s): State<EdgeApiState>,
    identity: Option<Extension<UserIdentity>>,
    Extension(tenant): Extension<TenantId>,
    Path(name): Path<String>,
) -> Result<Json<ProviderRegistrationView>, ApiError> {
    let service = provider_states(&s)?;
    let r = if sees_registrations(&s, identity.as_ref().map(|i| &i.0), &tenant).await? {
        service.get_provider(&tenant, &name).await
    } else {
        service.get_platform_provider(&tenant, &name).await
    }
    .map_err(provider_state_error)?;
    Ok(Json(provider_registration_view(&r)))
}

/// `aegis.provider_state.provider.delete` over REST: the route takes a SEAL envelope calling the
/// tool and runs it through the tool's pipeline.
async fn remove_provider_registration(
    State(s): State<EdgeApiState>,
    Path(name): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    route_action(
        s.sealed.as_deref(),
        "aegis.provider_state.provider.delete",
        &[("name", name.as_str())],
        &body,
    )
    .await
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

/// `aegis.provider_state.archive` over REST: the route takes a SEAL envelope calling the
/// tool and runs it through the tool's pipeline.
async fn archive_provider_state(
    State(s): State<EdgeApiState>,
    Path(name): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    route_action(
        s.sealed.as_deref(),
        "aegis.provider_state.archive",
        &[("name", name.as_str())],
        &body,
    )
    .await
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
        // ADR-157 Updates, 2026-12-11: the spoke already runs an enrolled
        // daemon.
        E::Enrolled(_) => ApiError::conflict(e.to_string()),
        // ADR-157 Update host-state-from-the-cut-2026-12-22, H4: another
        // version became active between the step's registration and its apply.
        E::Moved(_) => ApiError::conflict(e.to_string()),
        // No host of the target was on the approval card.
        E::NotApproved(_) => ApiError::conflict(e.to_string()),
    }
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

// ── Stored versions of a state (zaru ITEM-2333) ────────────────────────
//
// What `aegis.host_state.get` and `aegis.provider_state.get` tell an agent
// of a state's stored versions, a person reads here with the bearer:
//
// | Path under the state's own | Answer |
// | --- | --- |
// | /versions | `versions`: each stored one, the newest first, without its text. |
// | /versions/{version} | and `version`: that one, whole. |
// | /versions/{version}/changes-from/{against} | and `compared`: what changed from `against` to `version`. |
//
// An archived state's versions are read as any other's. An earlier text
// comes back only by registering it again as a new version.

/// The answer of a versions route for the state `name` with the stored
/// `versions`: the path's `version` and `against`, each a whole number of 1
/// or more (400 otherwise); a version that was never stored is not found,
/// by the sentence that names those that were.
fn stored_versions(
    name: &str,
    versions: &[crate::domain::state_versions::StateVersion],
    version: Option<&str>,
    against: Option<&str>,
) -> Result<Json<serde_json::Value>, ApiError> {
    use crate::domain::state_versions::{read, version_number};
    let number = |given: Option<&str>, key: &str| {
        let given = given.map(|text| serde_json::Value::String(text.to_string()));
        version_number(given.as_ref(), key).map_err(ApiError::bad_request)
    };
    let version = number(version, "version")?;
    let against = number(against, "against")?;
    read(name, versions, version, against)
        .map(Json)
        .map_err(ApiError::not_found)
}

async fn host_state_versions(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Path(name): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let versions = host_states(&s)?
        .versions(&tenant, &name)
        .await
        .map_err(host_state_error)?;
    stored_versions(&name, &versions, None, None)
}

async fn host_state_version(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Path((name, version)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let versions = host_states(&s)?
        .versions(&tenant, &name)
        .await
        .map_err(host_state_error)?;
    stored_versions(&name, &versions, Some(&version), None)
}

async fn host_state_version_changes(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Path((name, version, against)): Path<(String, String, String)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let versions = host_states(&s)?
        .versions(&tenant, &name)
        .await
        .map_err(host_state_error)?;
    stored_versions(&name, &versions, Some(&version), Some(&against))
}

async fn provider_state_versions(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Path(name): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let versions = provider_states(&s)?
        .versions(&tenant, &name)
        .await
        .map_err(provider_state_error)?;
    stored_versions(&name, &versions, None, None)
}

async fn provider_state_version(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Path((name, version)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let versions = provider_states(&s)?
        .versions(&tenant, &name)
        .await
        .map_err(provider_state_error)?;
    stored_versions(&name, &versions, Some(&version), None)
}

async fn provider_state_version_changes(
    State(s): State<EdgeApiState>,
    Extension(tenant): Extension<TenantId>,
    Path((name, version, against)): Path<(String, String, String)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let versions = provider_states(&s)?
        .versions(&tenant, &name)
        .await
        .map_err(provider_state_error)?;
    stored_versions(&name, &versions, Some(&version), Some(&against))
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

/// `aegis.edge.spoke.register` over REST: the route takes a SEAL envelope calling the
/// tool and runs it through the tool's pipeline.
async fn create_spoke(
    State(s): State<EdgeApiState>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    route_action(s.sealed.as_deref(), "aegis.edge.spoke.register", &[], &body).await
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

/// `aegis.edge.spoke.delete` over REST: the route takes a SEAL envelope calling the
/// tool and runs it through the tool's pipeline.
async fn delete_spoke(
    State(s): State<EdgeApiState>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    route_action(
        s.sealed.as_deref(),
        "aegis.edge.spoke.delete",
        &[("spoke_id", id.as_str())],
        &body,
    )
    .await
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

/// `aegis.edge.ring.declare` over REST: the route takes a SEAL envelope calling the
/// tool and runs it through the tool's pipeline.
async fn declare_ring(
    State(s): State<EdgeApiState>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    route_action(s.sealed.as_deref(), "aegis.edge.ring.declare", &[], &body).await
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

/// `aegis.edge.ring.delete` over REST: the route takes a SEAL envelope calling the
/// tool and runs it through the tool's pipeline.
async fn delete_ring(
    State(s): State<EdgeApiState>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    route_action(
        s.sealed.as_deref(),
        "aegis.edge.ring.delete",
        &[("ring_id", id.as_str())],
        &body,
    )
    .await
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

/// ADR-157 D10: the spoke's hub installs the release there and enrolls it
/// in this tenant, with a token issued for this request alone.
/// `aegis.edge.spoke.bootstrap` over REST: the route takes a SEAL envelope calling the
/// tool and runs it through the tool's pipeline.
async fn bootstrap_spoke(
    State(s): State<EdgeApiState>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    route_action(
        s.sealed.as_deref(),
        "aegis.edge.spoke.bootstrap",
        &[("spoke_id", id.as_str())],
        &body,
    )
    .await
}

/// ADR-157 D10: replace the edge daemon of every host the target names, each
/// by a different edge over SSH.
/// `aegis.edge.daemon.release` over REST: the route takes a SEAL envelope calling the
/// tool and runs it through the tool's pipeline.
async fn release_daemons(
    State(s): State<EdgeApiState>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    route_action(s.sealed.as_deref(), "aegis.edge.daemon.release", &[], &body).await
}

/// `aegis.host_state.create` over REST: the route takes a SEAL envelope calling the
/// tool and runs it through the tool's pipeline.
async fn create_host_state(
    State(s): State<EdgeApiState>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    route_action(s.sealed.as_deref(), "aegis.host_state.create", &[], &body).await
}

/// `aegis.host_state.update` over REST: the route takes a SEAL envelope calling the
/// tool and runs it through the tool's pipeline.
async fn update_host_state(
    State(s): State<EdgeApiState>,
    Path(name): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    route_action(
        s.sealed.as_deref(),
        "aegis.host_state.update",
        &[("name", name.as_str())],
        &body,
    )
    .await
}

/// The secret's fields, either readable or each encrypted to the workspace's
/// key (`GET /v1/vault/secrets/key`) and bound to this path and its field.
#[derive(Deserialize)]
struct HostStateSecretBody {
    #[serde(default)]
    fields: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    sealed_fields: std::collections::BTreeMap<String, serde_json::Value>,
}

/// ADR-157 D2: store a secret a host state names as `path#field`. The
/// values are write-only.
///
/// Who may write (aegis-architecture ITEM-183): in a person's workspace,
/// that person; in a team's, only the team's owner or an admin, because a
/// stored value reaches the team's edge hosts at their next apply. A member
/// is refused, and the write fails closed when the role cannot be read.
/// Every write, answered or refused, appends one `vault.secret_written` row
/// (ADR-150 V7).
async fn put_host_state_secret(
    State(s): State<EdgeApiState>,
    identity: Option<Extension<UserIdentity>>,
    Extension(tenant): Extension<TenantId>,
    Path(path): Path<String>,
    body: Result<Json<HostStateSecretBody>, axum::extract::rejection::JsonRejection>,
) -> Result<StatusCode, ApiError> {
    // The rejection's own text can quote the body, so it is not answered.
    let Json(body) = body.map_err(|rejection| {
        ApiError::new(
            rejection.status(),
            "bad_request",
            "The body must be JSON, sent as application/json: an object with \"fields\", an \
             object of names and texts, or \"sealed_fields\", an object of names and encrypted \
             values.",
        )
    })?;
    let actor = identity
        .as_ref()
        .map(|e| e.0.sub.as_str())
        .filter(|sub| !sub.is_empty());
    let answer = write_host_state_secret(&s, actor, &tenant, &path, body).await;
    let outcome = match &answer {
        Ok(()) => crate::domain::vault_audit::OUTCOME_ANSWERED,
        Err((code, _)) => *code,
    };
    audit_host_state_secret_write(&s, actor.unwrap_or("anonymous"), &tenant, &path, outcome).await;
    answer
        .map(|()| StatusCode::NO_CONTENT)
        .map_err(|(_, refusal)| refusal)
}

/// Write `body` at `path` in `tenant` as `actor`, or the refusal's audit
/// outcome and its answer.
async fn write_host_state_secret(
    s: &EdgeApiState,
    actor: Option<&str>,
    tenant: &TenantId,
    path: &str,
    body: HostStateSecretBody,
) -> Result<(), (&'static str, ApiError)> {
    let Some(sub) = actor else {
        return Err((
            "authentication_required",
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                "authentication_required",
                "A host state secret is written by a signed-in person.",
            ),
        ));
    };
    if tenant.is_team() {
        require_team_owner_or_admin(s, tenant, sub).await?;
    }
    let service = host_states(s).map_err(|e| ("store_unavailable", e))?;
    let fields = opened_fields(s, tenant, path, body).await?;
    service.put_secret(tenant, path, fields).await.map_err(|e| {
        let outcome = match &e {
            crate::application::host_state_service::HostStateError::Invalid(_) => "bad_request",
            _ => "store_unavailable",
        };
        (outcome, host_state_error(e))
    })
}

/// Each encrypted field is opened with a read of the vault.
const MAX_SEALED_FIELDS: usize = 32;

/// The fields of `body` as they are stored. An encrypted one is opened here;
/// one that does not open refuses the whole write.
async fn opened_fields(
    s: &EdgeApiState,
    tenant: &TenantId,
    path: &str,
    body: HostStateSecretBody,
) -> Result<std::collections::BTreeMap<String, String>, (&'static str, ApiError)> {
    use crate::application::secret_write_service::{SecretStoreKind, NO_SUBMISSION_KEY};
    if body.sealed_fields.is_empty() {
        return Ok(body.fields);
    }
    let refused = |message: String| ("bad_request", ApiError::bad_request(message));
    if !body.fields.is_empty() {
        let both = "give `fields` or `sealed_fields`, not both";
        return Err(refused(both.to_string()));
    }
    if body.sealed_fields.len() > MAX_SEALED_FIELDS {
        return Err(refused(format!(
            "a write holds at most {MAX_SEALED_FIELDS} encrypted fields"
        )));
    }
    let unavailable = |message: String| {
        let status = StatusCode::SERVICE_UNAVAILABLE;
        (
            "store_unavailable",
            ApiError::new(status, "vault_unavailable", message),
        )
    };
    let writes = s
        .secret_writes
        .as_ref()
        .ok_or_else(|| unavailable("this node opens no encrypted value".to_string()))?;
    let mut fields = std::collections::BTreeMap::new();
    for (field, sealed) in &body.sealed_fields {
        let value = writes
            .open_submission(tenant, sealed, SecretStoreKind::HostState, path, field)
            .await
            .map_err(|message| match message.as_str() {
                NO_SUBMISSION_KEY => unavailable(message),
                _ => refused(message),
            })?;
        fields.insert(field.clone(), value.expose_owned());
    }
    Ok(fields)
}

/// Refuse `sub` unless they are an active owner or admin of the team whose
/// workspace `team` is. Fails closed when the team or the membership cannot
/// be read (aegis-architecture ITEM-183, as ITEM-40 for workspace secrets).
async fn require_team_owner_or_admin(
    s: &EdgeApiState,
    team: &TenantId,
    sub: &str,
) -> Result<(), (&'static str, ApiError)> {
    use crate::domain::team::{MembershipRole, MembershipStatus};
    let unavailable = || {
        (
            "membership_unavailable",
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "membership_unavailable",
                "Your role in this team could not be read, so the secret was not written.",
            ),
        )
    };
    let refused = || {
        (
            "host_state_secret_role",
            ApiError::new(
                StatusCode::FORBIDDEN,
                "host_state_secret_role",
                "Only the team's owner or an admin can write a team's host state secret.",
            ),
        )
    };
    let (Some(teams), Some(memberships)) = (s.teams.as_ref(), s.memberships.as_ref()) else {
        return Err(unavailable());
    };
    let team = match teams.find_by_tenant_id(team).await {
        Ok(Some(team)) => team,
        Ok(None) => return Err(refused()),
        Err(_) => return Err(unavailable()),
    };
    let role = memberships
        .find_by_team(&team.id)
        .await
        .map_err(|_| unavailable())?
        .into_iter()
        .find(|m| m.user_id == sub && m.status == MembershipStatus::Active)
        .map(|m| m.role);
    match role {
        Some(MembershipRole::Owner | MembershipRole::Admin) => Ok(()),
        Some(MembershipRole::Member) | None => Err(refused()),
    }
}

/// Append the `vault.secret_written` row of one host state secret write:
/// who, where (the secret's path in the workspace's store) and its outcome.
/// No value is ever in it.
async fn audit_host_state_secret_write(
    s: &EdgeApiState,
    actor: &str,
    tenant: &TenantId,
    path: &str,
    outcome: &str,
) {
    use crate::domain::vault_audit::{
        append_after_act, BindingAuditState, VaultAction, VaultAuditRow, VaultCaller,
    };
    let at = crate::application::host_state_service::host_state_secret_path(tenant, path);
    append_after_act(
        s.vault_audit.as_ref(),
        VaultAuditRow::secret_path(
            actor,
            VaultAction::SecretWritten,
            &at.effective_mount(),
            at.path(),
            &BindingAuditState {
                caller: VaultCaller::Session,
                tenant_id: Some(tenant.as_str().to_string()),
                provider: None,
                binding_type: None,
                purpose: None,
                outcome: outcome.to_string(),
                execution_id: None,
            },
        ),
    )
    .await;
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

/// `aegis.host_state.validate` over REST: the route takes a SEAL envelope calling the
/// tool and runs it through the tool's pipeline.
async fn validate_host_state(
    State(s): State<EdgeApiState>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    route_action(s.sealed.as_deref(), "aegis.host_state.validate", &[], &body).await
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

/// `aegis.host_state.archive` over REST: the route takes a SEAL envelope calling the
/// tool and runs it through the tool's pipeline.
async fn archive_host_state(
    State(s): State<EdgeApiState>,
    Path(name): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    route_action(
        s.sealed.as_deref(),
        "aegis.host_state.archive",
        &[("name", name.as_str())],
        &body,
    )
    .await
}

/// `aegis.host_state.plan` over REST: the route takes a SEAL envelope calling the
/// tool and runs it through the tool's pipeline.
async fn plan_host_state(
    State(s): State<EdgeApiState>,
    Path(name): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    route_action(
        s.sealed.as_deref(),
        "aegis.host_state.plan",
        &[("name", name.as_str())],
        &body,
    )
    .await
}

/// `aegis.host_state.apply` over REST: the route takes a SEAL envelope calling the
/// tool and runs it through the tool's pipeline.
async fn apply_host_state(
    State(s): State<EdgeApiState>,
    Path(name): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    route_action(
        s.sealed.as_deref(),
        "aegis.host_state.apply",
        &[("name", name.as_str())],
        &body,
    )
    .await
}

/// `aegis.provider_state.plan` over REST: the route takes a SEAL envelope
/// calling the tool and runs it through the tool's pipeline.
async fn plan_provider_state(
    State(s): State<EdgeApiState>,
    Path(name): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    route_action(
        s.sealed.as_deref(),
        "aegis.provider_state.plan",
        &[("name", name.as_str())],
        &body,
    )
    .await
}

/// `aegis.provider_state.apply` over REST: the route takes a SEAL envelope
/// calling the tool and runs it through the tool's pipeline, where its
/// approval card is.
async fn apply_provider_state(
    State(s): State<EdgeApiState>,
    Path(name): Path<String>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    route_action(
        s.sealed.as_deref(),
        "aegis.provider_state.apply",
        &[("name", name.as_str())],
        &body,
    )
    .await
}

#[cfg(test)]
#[path = "edge_host_state_secret_tests.rs"]
mod host_state_secret_tests;

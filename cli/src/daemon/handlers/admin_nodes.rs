// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `/v1/admin/nodes` and `/v1/admin/nodes/{node_id}` (AEGIS ADR-073 §14,
//! clause 13; ADR-061): the node registry, for operators to read and to take
//! a node out of.
//!
//! - `GET /v1/admin/nodes?limit=&offset=` answers a JSON array of the
//!   registered nodes, the first registered first: `node_id`, `hostname`,
//!   `role`, `registry_status`, `software_version`, `metadata`,
//!   `config_version`, `registered_at`, `decommissioned_at`, `region`,
//!   `hardware`, `tags`; a region or hardware the node has not named is
//!   `null`. `limit` is [`DEFAULT_LIMIT`] unless given and at most
//!   [`MAX_LIMIT`].
//! - `GET /v1/admin/nodes/{node_id}` answers one node so, with its
//!   `config_assignments`; 404 for a node the registry does not know.
//!   `config_version` is the version of its configuration the node confirmed
//!   that it runs, `assignment_state` how far it is with the newest one
//!   (`assigned`, `distributed`, `acknowledged`, `stale`), and
//!   `pending_config_version` the newest one while the node does not run it.
//!   An edge daemon and a relay coordinator have no such versions: both are
//!   `null`.
//! - `GET /v1/admin/nodes/{node_id}/executions?limit=` answers a JSON array of
//!   the unfinished executions on the node, the newest first, with the same
//!   `limit`: whose each is and which agent runs, never its input or output.
//!   A node that has none, or that nobody knows, answers an empty one.
//! - Every operator role reads (ADR-073 §3e); a caller of any other kind is
//!   refused 403, one with no identity 401. The registry spans every tenant.
//! - `metadata` is what a node reports of itself. `aegis:readonly` is shown
//!   it without secrets, as a configuration layer is
//!   ([`without_secrets`]).
//! - `DELETE /v1/admin/nodes/{node_id}` decommissions the node: the same act
//!   as `POST /v1/cluster/nodes/{node_id}/decommission`, with its audit row
//!   ([`set_decommissioned`]). `aegis:admin` and `aegis:operator` may. The
//!   registry keeps the node, which joins again only once an operator has
//!   recommissioned it (`handlers::cluster`).
//! - `GET /v1/admin/nodes/pending` answers the nodes that wait for an
//!   approval, the first that asked first: each as in the list, with its
//!   `display_name`, `grpc_address` and `last_heartbeat_at`, `null` for one
//!   that has left the cluster. Every operator role reads it.
//! - `POST /v1/admin/nodes/{node_id}/approve` and `DELETE
//!   /v1/admin/nodes/{node_id}/reject` decide on one: `aegis:admin` and
//!   `aegis:operator` may. Each answers `node_id` and `registry_status`; 409
//!   `not_waiting` for a node that does not wait, 404 for one that is not a
//!   registered controller, worker or hybrid. An approved node is given work
//!   at once, a rejected one may not join until it is recommissioned.

use std::sync::Arc;

use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Extension, Json, Router};
use serde_json::{json, Value};

use aegis_orchestrator_core::domain::cluster::{
    NodeId, NodeRegistryRepository, NodeRole, RegisteredNode, RegistryStatus,
};
use aegis_orchestrator_core::domain::cluster_membership::{AdmissionAct, NodeAdmissionRepository};
use aegis_orchestrator_core::domain::iam::{AegisRole, IdentityKind, UserIdentity};
use aegis_orchestrator_core::domain::node_config_versions::NodeConfigVersions;
use aegis_orchestrator_core::infrastructure::cluster::overview::{NodeRun, PgClusterOverview};

use super::cluster::{set_decommissioned, NodeRegistryState};
use super::config_layers::without_secrets;

const DEFAULT_LIMIT: usize = 200;
/// The most nodes one request answers.
const MAX_LIMIT: usize = 1_000;

/// The unfinished executions on a node, the newest first.
#[async_trait::async_trait]
pub(crate) trait NodeRuns: Send + Sync {
    async fn runs_on(&self, node_id: &NodeId, limit: i64) -> anyhow::Result<Vec<NodeRun>>;
}

#[async_trait::async_trait]
impl NodeRuns for PgClusterOverview {
    async fn runs_on(&self, node_id: &NodeId, limit: i64) -> anyhow::Result<Vec<NodeRun>> {
        PgClusterOverview::runs_on(self, node_id, limit).await
    }
}

/// Each is `None` when the node has no Postgres pool; every route then
/// answers 503 to an authorised caller.
#[derive(Clone)]
pub(crate) struct AdminNodesState {
    pub(crate) registry: Option<Arc<dyn NodeRegistryRepository>>,
    pub(crate) runs: Option<Arc<dyn NodeRuns>>,
    pub(crate) versions: Option<Arc<dyn NodeConfigVersions>>,
    pub(crate) admission: Option<Arc<dyn NodeAdmissionRepository>>,
}

pub(crate) fn admin_nodes_router(state: AdminNodesState) -> Router {
    Router::new()
        .route("/v1/admin/nodes", get(list_nodes_handler))
        .route("/v1/admin/nodes/pending", get(waiting_nodes_handler))
        .route(
            "/v1/admin/nodes/{node_id}/approve",
            post(approve_node_handler),
        )
        .route(
            "/v1/admin/nodes/{node_id}/reject",
            delete(reject_node_handler),
        )
        .route(
            "/v1/admin/nodes/{node_id}",
            get(read_node_handler).delete(decommission_node_handler),
        )
        .route(
            "/v1/admin/nodes/{node_id}/executions",
            get(runs_on_node_handler),
        )
        .with_state(state)
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListParams {
    limit: Option<usize>,
    offset: Option<usize>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RunsParams {
    limit: Option<usize>,
}

pub(super) fn refusal(status: StatusCode, error: &str, message: &str) -> Response {
    (status, Json(json!({ "error": error, "message": message }))).into_response()
}

pub(super) fn bad_request(message: String) -> Response {
    refusal(StatusCode::BAD_REQUEST, "bad_request", &message)
}

pub(super) fn no_database() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"error": "This node keeps no node registry: it has no database"})),
    )
        .into_response()
}

pub(super) fn registry_failed(error: anyhow::Error) -> Response {
    tracing::error!(error = %error, "Reading the node registry failed");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": "The node registry could not be read."})),
    )
        .into_response()
}

pub(super) fn no_store(body: Value) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

/// The operator role a request reads as, or its refusal.
#[allow(clippy::result_large_err)]
pub(super) fn operator_role(identity: Option<&UserIdentity>) -> Result<&AegisRole, Response> {
    let Some(identity) = identity else {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "Authentication required"})),
        )
            .into_response());
    };
    match &identity.identity_kind {
        IdentityKind::Operator { aegis_role } => Ok(aegis_role),
        _ => Err(refusal(
            StatusCode::FORBIDDEN,
            "operator_required",
            "The node registry spans every tenant and is restricted to operators.",
        )),
    }
}

fn shown(role: &AegisRole, node: &RegisteredNode) -> Value {
    let metadata = json!(node.metadata);
    let metadata = if role.changes_scope() {
        metadata
    } else {
        without_secrets(metadata, false)
    };
    json!({
        "node_id": node.node_id.to_string(),
        "hostname": node.hostname,
        "role": node.role,
        "registry_status": node.registry_status,
        "software_version": node.software_version,
        "metadata": metadata,
        "config_version": node.config_version,
        "registered_at": node.registered_at,
        "decommissioned_at": node.decommissioned_at,
        "region": node.region,
        "hardware": node.hardware,
        "tags": node.tags,
    })
}

pub(crate) async fn list_nodes_handler(
    State(state): State<AdminNodesState>,
    identity: Option<Extension<UserIdentity>>,
    params: Result<Query<ListParams>, QueryRejection>,
) -> Response {
    let role = match operator_role(identity.as_ref().map(|Extension(id)| id)) {
        Ok(role) => role,
        Err(refusal) => return refusal,
    };
    let params = match params {
        Ok(Query(params)) => params,
        Err(rejection) => return bad_request(rejection.body_text()),
    };
    let limit = params.limit.unwrap_or(DEFAULT_LIMIT);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return bad_request(format!("limit must be from 1 to {MAX_LIMIT}"));
    }
    let offset = params.offset.unwrap_or(0);
    let Some(registry) = &state.registry else {
        return no_database();
    };
    match registry.list_registered_nodes().await {
        Ok(nodes) => no_store(Value::Array(
            nodes
                .iter()
                .skip(offset)
                .take(limit)
                .map(|node| shown(role, node))
                .collect(),
        )),
        Err(e) => registry_failed(e),
    }
}

pub(crate) async fn runs_on_node_handler(
    State(state): State<AdminNodesState>,
    identity: Option<Extension<UserIdentity>>,
    Path(node_id): Path<String>,
    params: Result<Query<RunsParams>, QueryRejection>,
) -> Response {
    if let Err(refusal) = operator_role(identity.as_deref()) {
        return refusal;
    }
    let Ok(node_id) = NodeId::from_string(&node_id) else {
        return bad_request("node_id must be a node's id, a UUID".to_string());
    };
    let limit = match params {
        Ok(Query(params)) => params.limit.unwrap_or(DEFAULT_LIMIT),
        Err(rejection) => return bad_request(rejection.body_text()),
    };
    if !(1..=MAX_LIMIT).contains(&limit) {
        return bad_request(format!("limit must be from 1 to {MAX_LIMIT}"));
    }
    let Some(runs) = &state.runs else {
        return no_database();
    };
    match runs.runs_on(&node_id, limit as i64).await {
        Ok(runs) => no_store(json!(runs)),
        Err(error) => {
            tracing::error!(node_id = %node_id, error = %error, "Reading the runs on a node failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "The runs on the node could not be read."})),
            )
                .into_response()
        }
    }
}

async fn waiting_nodes_handler(
    State(state): State<AdminNodesState>,
    identity: Option<Extension<UserIdentity>>,
) -> Response {
    let role = match operator_role(identity.as_deref()) {
        Ok(role) => role,
        Err(refusal) => return refusal,
    };
    let Some(admission) = &state.admission else {
        return no_database();
    };
    let waiting = match admission.waiting().await {
        Ok(waiting) => waiting,
        Err(e) => return registry_failed(e),
    };
    let nodes = waiting.iter().map(|waits| {
        let mut node = shown(role, &waits.node);
        node["display_name"] = json!(waits.display_name);
        node["grpc_address"] = json!(waits.grpc_address);
        node["last_heartbeat_at"] = json!(waits.last_heartbeat_at);
        node
    });
    no_store(Value::Array(nodes.collect()))
}

async fn approve_node_handler(
    State(state): State<AdminNodesState>,
    identity: Option<Extension<UserIdentity>>,
    Path(node_id): Path<String>,
) -> Response {
    let becomes = RegistryStatus::Active;
    decide(&state, identity.as_deref(), &node_id, becomes).await
}

async fn reject_node_handler(
    State(state): State<AdminNodesState>,
    identity: Option<Extension<UserIdentity>>,
    Path(node_id): Path<String>,
) -> Response {
    let becomes = RegistryStatus::Rejected;
    decide(&state, identity.as_deref(), &node_id, becomes).await
}

/// Approve a node that waits, or reject it.
async fn decide(
    state: &AdminNodesState,
    identity: Option<&UserIdentity>,
    node_id: &str,
    becomes: RegistryStatus,
) -> Response {
    match operator_role(identity) {
        Ok(role) if role.changes_scope() => {}
        Ok(_) => {
            return refusal(
                StatusCode::FORBIDDEN,
                "operator_required",
                "Only an operator who may write approves or rejects a node.",
            )
        }
        Err(refusal) => return refusal,
    }
    let operator = identity
        .map(|person| person.sub.as_str())
        .unwrap_or_default();
    let Ok(node) = NodeId::from_string(node_id) else {
        return bad_request("node_id must be a node's id, a UUID".to_string());
    };
    let Some(admission) = &state.admission else {
        return no_database();
    };
    let act = if becomes == RegistryStatus::Active {
        admission.approve(&node, operator).await
    } else {
        admission.reject(&node, operator).await
    };
    match act {
        Ok(AdmissionAct::Changed | AdmissionAct::Unchanged) => no_store(json!({
            "node_id": node.to_string(),
            "registry_status": becomes,
        })),
        Ok(AdmissionAct::NotWaiting(status)) => (
            StatusCode::CONFLICT,
            Json(json!({
                "error": "not_waiting",
                "message": "This node does not wait for an approval.",
                "registry_status": status,
            })),
        )
            .into_response(),
        Ok(AdmissionAct::UnknownNode) => refusal(
            StatusCode::NOT_FOUND,
            "not_found",
            "No such node is registered.",
        ),
        Err(error) => {
            tracing::error!(node_id = %node, error = %error, "A node could not be approved or rejected");
            refusal(
                StatusCode::INTERNAL_SERVER_ERROR,
                "registry_failed",
                "The node registry could not be changed.",
            )
        }
    }
}

pub(crate) async fn decommission_node_handler(
    State(state): State<AdminNodesState>,
    identity: Option<Extension<UserIdentity>>,
    Path(node_id): Path<String>,
) -> Response {
    let registry = NodeRegistryState {
        registry: state.registry,
    };
    set_decommissioned(&registry, identity.as_deref(), &node_id, true)
        .await
        .into_response()
}

pub(crate) async fn read_node_handler(
    State(state): State<AdminNodesState>,
    identity: Option<Extension<UserIdentity>>,
    Path(node_id): Path<String>,
) -> Response {
    let role = match operator_role(identity.as_ref().map(|Extension(id)| id)) {
        Ok(role) => role,
        Err(refusal) => return refusal,
    };
    let Ok(node_id) = NodeId::from_string(&node_id) else {
        return bad_request("node_id must be a node's id, a UUID".to_string());
    };
    let (Some(registry), Some(versions)) = (&state.registry, &state.versions) else {
        return no_database();
    };
    let node = match registry.find_registered_node(&node_id).await {
        Ok(Some(node)) => node,
        Ok(None) => {
            return refusal(
                StatusCode::NOT_FOUND,
                "not_found",
                "No such node is registered.",
            )
        }
        Err(e) => return registry_failed(e),
    };
    let assignments = match registry.get_config_assignments(&node_id).await {
        Ok(assignments) => assignments,
        Err(e) => return registry_failed(e),
    };
    let standing = match node.role {
        NodeRole::Controller | NodeRole::Worker | NodeRole::Hybrid => {
            match versions.standing(&node_id).await {
                Ok(standing) => standing,
                Err(e) => return registry_failed(e),
            }
        }
        NodeRole::Edge | NodeRole::RelayCoordinator => None,
    };
    let mut body = shown(role, &node);
    body["assignment_state"] = json!(standing.as_ref().map(|s| s.state()));
    body["pending_config_version"] = json!(standing
        .as_ref()
        .and_then(|s| s.pending())
        .map(|version| version.to_string()));
    body["config_assignments"] = Value::Array(
        assignments
            .iter()
            .map(|assignment| {
                json!({
                    "config_type": assignment.config_type.to_string(),
                    "scope": assignment.scope.to_string(),
                    "assigned_at": assignment.assigned_at,
                })
            })
            .collect(),
    );
    no_store(body)
}

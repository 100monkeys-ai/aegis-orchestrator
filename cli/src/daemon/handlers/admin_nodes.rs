// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `/v1/admin/nodes` and `/v1/admin/nodes/{node_id}` (AEGIS ADR-073 §14,
//! clause 13; ADR-061): the node registry, for operators to read and to take
//! a node out of.
//!
//! - `GET /v1/admin/nodes?limit=&offset=` answers a JSON array of the
//!   registered nodes, the first registered first: `node_id`, `hostname`,
//!   `role`, `registry_status`, `software_version`, `metadata`,
//!   `config_version`, `registered_at`, `decommissioned_at`. `limit` is
//!   [`DEFAULT_LIMIT`] unless given and at most [`MAX_LIMIT`].
//! - `GET /v1/admin/nodes/{node_id}` answers one node so, with its
//!   `config_assignments`; 404 for a node the registry does not know.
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

use std::sync::Arc;

use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use serde_json::{json, Value};

use aegis_orchestrator_core::domain::cluster::{NodeId, NodeRegistryRepository, RegisteredNode};
use aegis_orchestrator_core::domain::iam::{AegisRole, IdentityKind, UserIdentity};

use super::cluster::{set_decommissioned, NodeRegistryState};
use super::config_layers::without_secrets;

const DEFAULT_LIMIT: usize = 200;
/// The most nodes one request answers.
const MAX_LIMIT: usize = 1_000;

#[derive(Clone)]
pub(crate) struct AdminNodesState {
    /// `None` when the node has no Postgres pool; every route then answers
    /// 503 to an authorised caller.
    pub(crate) registry: Option<Arc<dyn NodeRegistryRepository>>,
}

pub(crate) fn admin_nodes_router(state: AdminNodesState) -> Router {
    Router::new()
        .route("/v1/admin/nodes", get(list_nodes_handler))
        .route(
            "/v1/admin/nodes/{node_id}",
            get(read_node_handler).delete(decommission_node_handler),
        )
        .with_state(state)
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListParams {
    limit: Option<usize>,
    offset: Option<usize>,
}

fn refusal(status: StatusCode, error: &str, message: &str) -> Response {
    (status, Json(json!({ "error": error, "message": message }))).into_response()
}

fn bad_request(message: String) -> Response {
    refusal(StatusCode::BAD_REQUEST, "bad_request", &message)
}

fn no_database() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"error": "This node keeps no node registry: it has no database"})),
    )
        .into_response()
}

fn registry_failed(error: anyhow::Error) -> Response {
    tracing::error!(error = %error, "Reading the node registry failed");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": "The node registry could not be read."})),
    )
        .into_response()
}

fn no_store(body: Value) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

/// The operator role a request reads as, or its refusal.
#[allow(clippy::result_large_err)]
fn operator_role(identity: Option<&UserIdentity>) -> Result<&AegisRole, Response> {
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
    let Some(registry) = &state.registry else {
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
    let mut body = shown(role, &node);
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

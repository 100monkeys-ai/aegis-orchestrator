// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `/v1/admin/nodes/{node_id}/drain` (AEGIS ADR-152, Update
//! `node-drain-2027-01-01`): an operator drains a node, sees what is left on
//! it, and ends the drain.
//!
//! - `POST` orders a drain and `DELETE` ends it: `aegis:admin` and
//!   `aegis:operator` only. The role decides, never a key's `node:drain`
//!   scope. An order that stands, or an end of none, changes nothing.
//! - `GET` answers every operator role.
//! - Each answers the same: `draining`, `ordered_by`, `ordered_at`, how many
//!   `runs`, workflow `states` and `edge_streams` are on the node, `empty`
//!   once there is no run and no state, and `others_lend_room`, whether
//!   another node lends room to workflow states.
//! - 409 `last_node` when no other live, active node that runs work would
//!   remain; 404 for a node nobody knows.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::get;
use axum::{Extension, Router};
use serde_json::json;

use aegis_orchestrator_core::domain::cluster::NodeId;
use aegis_orchestrator_core::domain::cluster_membership::{
    DrainAct, DrainView, NodeDrainRepository,
};
use aegis_orchestrator_core::domain::iam::UserIdentity;

use super::admin_nodes::{bad_request, no_store, operator_role, refusal};

/// `None` on a node without a database: every route then answers 503 to an
/// authorised caller.
#[derive(Clone)]
pub(crate) struct NodeDrainState {
    pub(crate) drains: Option<Arc<dyn NodeDrainRepository>>,
}

pub(crate) fn node_drain_router(state: NodeDrainState) -> Router {
    Router::new()
        .route(
            "/v1/admin/nodes/{node_id}/drain",
            get(read_drain_handler)
                .post(order_drain_handler)
                .delete(end_drain_handler),
        )
        .with_state(state)
}

#[derive(Clone, Copy)]
enum Ask {
    Read,
    Order,
    End,
}

async fn read_drain_handler(
    State(state): State<NodeDrainState>,
    identity: Option<Extension<UserIdentity>>,
    Path(node_id): Path<String>,
) -> Response {
    answer(&state, identity.as_deref(), &node_id, Ask::Read).await
}

async fn order_drain_handler(
    State(state): State<NodeDrainState>,
    identity: Option<Extension<UserIdentity>>,
    Path(node_id): Path<String>,
) -> Response {
    answer(&state, identity.as_deref(), &node_id, Ask::Order).await
}

async fn end_drain_handler(
    State(state): State<NodeDrainState>,
    identity: Option<Extension<UserIdentity>>,
    Path(node_id): Path<String>,
) -> Response {
    answer(&state, identity.as_deref(), &node_id, Ask::End).await
}

fn unknown_node() -> Response {
    refusal(
        StatusCode::NOT_FOUND,
        "not_found",
        "No such node is in the cluster.",
    )
}

fn failed(node: NodeId, error: anyhow::Error) -> Response {
    tracing::error!(node_id = %node, error = %error, "A node's drain could not be read or changed");
    refusal(
        StatusCode::INTERNAL_SERVER_ERROR,
        "drain_failed",
        "The node's drain could not be read or changed.",
    )
}

fn shown(node: NodeId, view: &DrainView) -> Response {
    no_store(json!({
        "node_id": node.to_string(),
        "draining": view.order.is_some(),
        "ordered_by": view.order.as_ref().map(|order| &order.ordered_by),
        "ordered_at": view.order.as_ref().map(|order| order.ordered_at),
        "runs": view.runs,
        "states": view.states,
        "edge_streams": view.edge_streams,
        "empty": view.is_empty(),
        "others_lend_room": view.others_lend_room,
    }))
}

async fn answer(
    state: &NodeDrainState,
    identity: Option<&UserIdentity>,
    node_id: &str,
    ask: Ask,
) -> Response {
    let role = match operator_role(identity) {
        Ok(role) => role,
        Err(refusal) => return refusal,
    };
    if !matches!(ask, Ask::Read) && !role.changes_scope() {
        return refusal(
            StatusCode::FORBIDDEN,
            "operator_required",
            "Only an operator who may write drains a node or ends its drain.",
        );
    }
    let operator = identity
        .map(|person| person.sub.as_str())
        .unwrap_or_default();
    let Ok(node) = NodeId::from_string(node_id) else {
        return bad_request("node_id must be a node's id, a UUID".to_string());
    };
    let Some(drains) = &state.drains else {
        return refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "no_database",
            "This node has no database, so it is in no cluster. Stop it instead.",
        );
    };
    let act = match ask {
        Ask::Read => Ok(DrainAct::Unchanged),
        Ask::Order => drains.order(node, operator).await,
        Ask::End => drains.end(node, operator).await,
    };
    match act {
        Ok(DrainAct::Changed | DrainAct::Unchanged) => {}
        Ok(DrainAct::UnknownNode) => return unknown_node(),
        Ok(DrainAct::LastNode) => {
            return refusal(
                StatusCode::CONFLICT,
                "last_node",
                "No other live node that runs work would remain, so all new work would be refused.",
            );
        }
        Err(e) => return failed(node, e),
    }
    match drains.view(node).await {
        Ok(Some(view)) => shown(node, &view),
        // The drain of a node that has left the cluster was ended.
        Ok(None) if matches!(ask, Ask::End) => shown(node, &DrainView::default()),
        Ok(None) => unknown_node(),
        Err(e) => failed(node, e),
    }
}

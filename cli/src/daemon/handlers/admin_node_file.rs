// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `GET /v1/admin/nodes/{node_id}/local-yaml` (AEGIS ADR-073 section 5b,
//! clause 7): the configuration file a node read at its start, for operators.
//!
//! - It answers `node_id`, `content` and `loaded_at`. The node takes its
//!   secrets out of the file first, for every role (`domain::local_config`).
//!   `content` and `loaded_at` are `null` for a node that started without a
//!   file.
//! - Every operator role reads (ADR-073 §3e); a caller of any other kind is
//!   refused 403, one with no identity 401.
//! - The registry holds no such file (ADR-061), so the node itself is asked.
//!   One that cannot be asked or does not answer is a 503
//!   `node_does_not_answer`; one that nobody knows is a 404.
//! - The file is one source of what the node runs. No answer here says which
//!   source wins.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::get;
use axum::{Extension, Router};
use serde_json::json;

use aegis_orchestrator_core::application::cluster::LocalConfigs;
use aegis_orchestrator_core::domain::cluster::{
    NodeClusterRepository, NodeId, NodeRegistryRepository,
};
use aegis_orchestrator_core::domain::iam::UserIdentity;
use aegis_orchestrator_core::domain::local_config::LocalConfig;
use aegis_orchestrator_core::infrastructure::cluster::PgNodeRegistryRepository;

use super::admin_nodes::{
    bad_request, no_database, no_store, operator_role, refusal, registry_failed,
};
use crate::daemon::state::AppState;

/// Where a node is.
pub(crate) enum Place {
    /// A member of this cluster, reached at this address.
    Member(String),
    /// In the registry and no member: there is nobody to ask.
    Elsewhere,
    Unknown,
}

#[async_trait::async_trait]
pub(crate) trait NodePlaces: Send + Sync {
    async fn place_of(&self, node: &NodeId) -> anyhow::Result<Place>;
}

struct StoredPlaces {
    /// `None` on a node that is in no cluster.
    members: Option<Arc<dyn NodeClusterRepository>>,
    registry: PgNodeRegistryRepository,
}

#[async_trait::async_trait]
impl NodePlaces for StoredPlaces {
    async fn place_of(&self, node: &NodeId) -> anyhow::Result<Place> {
        if let Some(members) = &self.members {
            if let Some(member) = members.find_peer(node).await? {
                return Ok(Place::Member(member.grpc_address));
            }
        }
        Ok(match self.registry.find_registered_node(node).await? {
            Some(_) => Place::Elsewhere,
            None => Place::Unknown,
        })
    }
}

#[derive(Clone)]
pub(crate) struct AdminNodeFileState {
    /// `None` when the node has no Postgres pool: it then answers for itself
    /// alone.
    pub(crate) places: Option<Arc<dyn NodePlaces>>,
    pub(crate) local_configs: Arc<LocalConfigs>,
}

pub(crate) fn routes(state: &AppState) -> Router {
    admin_node_file_router(AdminNodeFileState {
        places: state.db_pool.clone().map(|pool| {
            Arc::new(StoredPlaces {
                members: state.cluster_repo.clone(),
                registry: PgNodeRegistryRepository::new(pool),
            }) as Arc<dyn NodePlaces>
        }),
        local_configs: state.local_configs.clone(),
    })
}

pub(crate) fn admin_node_file_router(state: AdminNodeFileState) -> Router {
    Router::new()
        .route(
            "/v1/admin/nodes/{node_id}/local-yaml",
            get(read_node_file_handler),
        )
        .with_state(state)
}

fn answer(node: NodeId, file: Option<&LocalConfig>) -> Response {
    no_store(json!({
        "node_id": node.to_string(),
        "content": file.map(LocalConfig::content),
        "loaded_at": file.map(LocalConfig::loaded_at),
    }))
}

fn does_not_answer() -> Response {
    refusal(
        StatusCode::SERVICE_UNAVAILABLE,
        "node_does_not_answer",
        "The node could not be asked for its file, or did not answer.",
    )
}

pub(crate) async fn read_node_file_handler(
    State(state): State<AdminNodeFileState>,
    identity: Option<Extension<UserIdentity>>,
    Path(node_id): Path<String>,
) -> Response {
    if let Err(refusal) = operator_role(identity.as_deref()) {
        return refusal;
    }
    let Ok(node) = NodeId::from_string(&node_id) else {
        return bad_request("node_id must be a node's id, a UUID".to_string());
    };
    if state.local_configs.is_me(node) {
        return answer(node, state.local_configs.own());
    }
    let Some(places) = &state.places else {
        return no_database();
    };
    let address = match places.place_of(&node).await {
        Ok(Place::Member(address)) => address,
        Ok(Place::Elsewhere) => return does_not_answer(),
        Ok(Place::Unknown) => {
            return refusal(
                StatusCode::NOT_FOUND,
                "not_found",
                "No such node is registered.",
            )
        }
        Err(e) => return registry_failed(e),
    };
    match state.local_configs.ask(&address, node).await {
        Ok(file) => answer(node, file.as_ref()),
        Err(e) => {
            tracing::warn!(node_id = %node, error = %format!("{e:#}"), "A node did not answer its configuration file");
            does_not_answer()
        }
    }
}

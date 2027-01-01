// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Cluster status and node handlers.

use std::sync::Arc;

use axum::extract::{Extension, Path, Query, State};
use axum::routing::post;
use axum::{Json, Router};

use aegis_orchestrator_core::domain::cluster::{NodeId, NodeRegistryRepository};
use aegis_orchestrator_core::domain::iam::{IdentityKind, UserIdentity};
use aegis_orchestrator_core::presentation::keycloak_auth::ScopeGuard;

use crate::daemon::cluster_helpers::{cluster_status_view, load_cluster_nodes};
use crate::daemon::handlers::{bounded_limit, LimitQuery};
use crate::daemon::state::AppState;

pub(crate) async fn cluster_status_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: ScopeGuard,
) -> Result<
    impl axum::response::IntoResponse,
    (axum::http::StatusCode, axum::Json<serde_json::Value>),
> {
    scope_guard.require("node:read")?;
    Ok(Json(cluster_status_view(&state).await))
}

pub(crate) async fn cluster_nodes_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: ScopeGuard,
    Query(query): Query<LimitQuery>,
) -> Result<
    impl axum::response::IntoResponse,
    (axum::http::StatusCode, axum::Json<serde_json::Value>),
> {
    scope_guard.require("node:list")?;
    let nodes = load_cluster_nodes(&state).await;
    let limit = bounded_limit(query.limit, nodes.len().max(1), 500);
    Ok(Json(serde_json::json!({
        "source": if state.cluster_repo.is_some() { "cluster_repository" } else { "local_fallback" },
        "items": nodes.into_iter().take(limit).collect::<Vec<_>>(),
    })))
}

fn unavailable(msg: &str) -> (axum::http::StatusCode, Json<serde_json::Value>) {
    (
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        Json(serde_json::json!({ "error": msg })),
    )
}

/// ADR-152: members with their leases, load and edge streams, the duties
/// and their holders, and the last day's executions by status.
pub(crate) async fn cluster_overview_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: ScopeGuard,
) -> Result<impl axum::response::IntoResponse, (axum::http::StatusCode, Json<serde_json::Value>)> {
    scope_guard.require("node:read")?;
    let Some(overview) = state.cluster_overview.as_ref() else {
        return Err(unavailable(
            "the cluster view needs the orchestrator's database",
        ));
    };
    match overview.overview().await {
        Ok(view) => Ok(Json(view)),
        Err(e) => {
            tracing::warn!(error = %e, "cluster overview query failed");
            Err(unavailable("the cluster view could not be read"))
        }
    }
}

#[derive(Debug, serde::Deserialize)]
pub(crate) struct MetricsQuery {
    /// A named series, or `targets_up` for the status matrix.
    series: String,
    /// The range in minutes, for a series (default 60, at most 1440).
    range_mins: Option<u32>,
}

/// ADR-152: one named graph series, or the scrape-target status matrix, from
/// the cluster's Prometheus. Only the fixed expressions in
/// `overview::METRIC_SERIES` are ever evaluated.
pub(crate) async fn cluster_metrics_handler(
    State(state): State<Arc<AppState>>,
    scope_guard: ScopeGuard,
    Query(query): Query<MetricsQuery>,
) -> Result<impl axum::response::IntoResponse, (axum::http::StatusCode, Json<serde_json::Value>)> {
    use aegis_orchestrator_core::infrastructure::cluster::overview::{
        series_query, TARGETS_UP_QUERY,
    };
    scope_guard.require("node:read")?;
    let Some(base) = state
        .config
        .spec
        .observability
        .as_ref()
        .and_then(|o| o.metrics.as_ref())
        .and_then(|m| {
            aegis_orchestrator_core::domain::node_config::resolve_env_value_optional(&m.query_url)
        })
    else {
        return Err(unavailable("no metrics source is configured"));
    };
    let base = base.trim_end_matches('/').to_string();
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|_| unavailable("metrics client"))?;
    let request = if query.series == "targets_up" {
        client
            .get(format!("{base}/api/v1/query"))
            .query(&[("query", TARGETS_UP_QUERY)])
    } else {
        let Some(promql) = series_query(&query.series) else {
            return Err((
                axum::http::StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": "unknown series" })),
            ));
        };
        let range = i64::from(query.range_mins.unwrap_or(60).clamp(5, 1440)) * 60;
        let end = chrono::Utc::now().timestamp();
        let step = (range / 120).max(15);
        client.get(format!("{base}/api/v1/query_range")).query(&[
            ("query", promql.to_string()),
            ("start", (end - range).to_string()),
            ("end", end.to_string()),
            ("step", step.to_string()),
        ])
    };
    let answer = request
        .send()
        .await
        .map_err(|_| unavailable("the metrics source did not answer"))?;
    let body: serde_json::Value = answer
        .json()
        .await
        .map_err(|_| unavailable("the metrics source answered no JSON"))?;
    Ok(Json(serde_json::json!({
        "series": query.series,
        "data": body.get("data").cloned().unwrap_or(serde_json::Value::Null),
    })))
}

/// State of the routes that decommission and recommission a node.
#[derive(Clone)]
pub(crate) struct NodeRegistryState {
    /// `None` on a node without a database: both routes answer 503.
    pub(crate) registry: Option<Arc<dyn NodeRegistryRepository>>,
}

/// `POST /v1/cluster/nodes/{node_id}/decommission` and `/recommission`
/// (AEGIS ADR-061, Update of 2026-12-23), merged beneath the same
/// authentication layers as every other route.
pub(crate) fn node_registry_router(state: NodeRegistryState) -> Router {
    Router::new()
        .route(
            "/v1/cluster/nodes/{node_id}/decommission",
            post(decommission_node_handler),
        )
        .route(
            "/v1/cluster/nodes/{node_id}/recommission",
            post(recommission_node_handler),
        )
        .with_state(state)
}

pub(super) type NodeAnswer =
    Result<Json<serde_json::Value>, (axum::http::StatusCode, Json<serde_json::Value>)>;

async fn decommission_node_handler(
    State(state): State<NodeRegistryState>,
    identity: Option<Extension<UserIdentity>>,
    Path(node_id): Path<String>,
) -> NodeAnswer {
    set_decommissioned(&state, identity.as_deref(), &node_id, true).await
}

async fn recommission_node_handler(
    State(state): State<NodeRegistryState>,
    identity: Option<Extension<UserIdentity>>,
    Path(node_id): Path<String>,
) -> NodeAnswer {
    set_decommissioned(&state, identity.as_deref(), &node_id, false).await
}

/// Only an operator whose role may write does either (never
/// `aegis:readonly`), and the audit row names them.
pub(super) async fn set_decommissioned(
    state: &NodeRegistryState,
    identity: Option<&UserIdentity>,
    node_id: &str,
    decommissioned: bool,
) -> NodeAnswer {
    use axum::http::StatusCode;
    let refused = |status: StatusCode, error: &str| {
        Err((status, Json(serde_json::json!({ "error": error }))))
    };
    let operator = identity.filter(|person| {
        matches!(
            &person.identity_kind,
            IdentityKind::Operator { aegis_role } if aegis_role.changes_scope()
        )
    });
    let Some(operator) = operator else {
        return refused(
            StatusCode::FORBIDDEN,
            "Only an operator decommissions or recommissions a node.",
        );
    };
    let Ok(node) = NodeId::from_string(node_id) else {
        return refused(StatusCode::BAD_REQUEST, "node_id must be a UUID");
    };
    let Some(registry) = state.registry.as_ref() else {
        return Err(unavailable(
            "the node registry needs the orchestrator's database",
        ));
    };
    match registry
        .set_decommissioned(&node, decommissioned, &operator.sub)
        .await
    {
        Ok(Some(node)) => Ok(Json(serde_json::json!({
            "node_id": node.node_id.0,
            "hostname": node.hostname,
            "registry_status": node.registry_status,
            "decommissioned_at": node.decommissioned_at,
        }))),
        Ok(None) => refused(StatusCode::NOT_FOUND, "no such node is registered"),
        Err(e) => {
            tracing::error!(node_id = %node_id, error = %e, "a node's registry status could not be changed");
            Err(unavailable("the node registry could not be changed"))
        }
    }
}

#[cfg(test)]
mod decommission_tests {
    use super::*;
    use aegis_orchestrator_core::domain::cluster::{
        NodeConfigAssignment, NodeRole, RegisteredNode, RegistryStatus, RuntimeRegistryAssignment,
    };
    use aegis_orchestrator_core::domain::iam::AegisRole;
    use parking_lot::Mutex;
    use reqwest::Method;
    use serde_json::json;

    use crate::daemon::handlers::test_support::{
        consumer, identity_provider, operator, send, serve, service_account,
    };

    /// A registry of one node, and who changed it.
    struct OneNode {
        node: Mutex<RegisteredNode>,
        by: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl NodeRegistryRepository for OneNode {
        async fn find_registered_node(
            &self,
            _: &NodeId,
        ) -> anyhow::Result<Option<RegisteredNode>> {
            unreachable!("not read by these routes")
        }
        async fn list_registered_nodes(&self) -> anyhow::Result<Vec<RegisteredNode>> {
            unreachable!("not read by these routes")
        }
        async fn upsert_registered_node(&self, _: &RegisteredNode) -> anyhow::Result<()> {
            unreachable!("not written by these routes")
        }
        async fn set_decommissioned(
            &self,
            node_id: &NodeId,
            decommissioned: bool,
            operator: &str,
        ) -> anyhow::Result<Option<RegisteredNode>> {
            let mut node = self.node.lock();
            if node.node_id != *node_id {
                return Ok(None);
            }
            self.by.lock().push(operator.to_string());
            if decommissioned {
                node.decommission()?;
            } else {
                node.recommission()?;
            }
            Ok(Some(node.clone()))
        }
        async fn assign_config(&self, _: &NodeConfigAssignment) -> anyhow::Result<()> {
            unreachable!("not written by these routes")
        }
        async fn get_config_assignments(
            &self,
            _: &NodeId,
        ) -> anyhow::Result<Vec<NodeConfigAssignment>> {
            unreachable!("not read by these routes")
        }
        async fn assign_runtime_registry(
            &self,
            _: &RuntimeRegistryAssignment,
        ) -> anyhow::Result<()> {
            unreachable!("not written by these routes")
        }
        async fn get_runtime_registry_assignments(
            &self,
            _: &NodeId,
        ) -> anyhow::Result<Vec<RuntimeRegistryAssignment>> {
            unreachable!("not read by these routes")
        }
    }

    /// zaru ITEM-1839 (AEGIS ADR-061, Update of 2026-12-23): only an
    /// operator who may write decommissions or recommissions a node, and the
    /// registry is told who.
    #[tokio::test]
    async fn only_an_operator_decommissions_and_recommissions_a_node() {
        let node_id = NodeId(uuid::Uuid::new_v4());
        let registry = Arc::new(OneNode {
            node: Mutex::new(RegisteredNode {
                node_id,
                hostname: "worker-7".to_string(),
                role: NodeRole::Worker,
                registry_status: RegistryStatus::Active,
                software_version: String::new(),
                metadata: Default::default(),
                config_version: None,
                registered_at: chrono::Utc::now(),
                decommissioned_at: None,
                region: None,
                hardware: None,
                tags: vec![],
            }),
            by: Mutex::new(Vec::new()),
        });
        let iam = identity_provider(&[
            ("admin", operator(AegisRole::Admin), ""),
            ("readonly", operator(AegisRole::Readonly), ""),
            ("person", consumer("person-sub"), ""),
            ("service", service_account(), ""),
        ]);
        let base = serve(
            node_registry_router(NodeRegistryState {
                registry: Some(registry.clone()),
            }),
            Some(iam),
            None,
        )
        .await;
        let act = |id: String, act: &str| format!("/v1/cluster/nodes/{id}/{act}");
        let node = node_id.0.to_string();

        for path in [
            act(node.clone(), "decommission"),
            act(node.clone(), "recommission"),
        ] {
            let (status, _) = send(&base, &Method::POST, &path, &None, None).await;
            assert_eq!(status, 401, "{path} unauthenticated");
            for who in ["readonly", "person", "service"] {
                let (status, body) = send(&base, &Method::POST, &path, &None, Some(who)).await;
                assert_eq!(status, 403, "{path} as {who}: {body}");
            }
        }
        assert!(registry.by.lock().is_empty(), "a refused caller changed it");

        let path = act(node.clone(), "decommission");
        let (status, body) = send(&base, &Method::POST, &path, &None, Some("admin")).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["registry_status"], "decommissioned", "{body}");
        assert!(body["decommissioned_at"].is_string(), "{body}");

        let path = act(node, "recommission");
        let (status, body) = send(&base, &Method::POST, &path, &None, Some("admin")).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["registry_status"], "pending", "{body}");
        assert_eq!(body["decommissioned_at"], json!(null), "{body}");
        assert_eq!(body["hostname"], "worker-7", "{body}");
        let admin = operator(AegisRole::Admin).sub;
        assert_eq!(*registry.by.lock(), vec![admin.clone(), admin]);

        let unknown = act(uuid::Uuid::new_v4().to_string(), "decommission");
        let (status, body) = send(&base, &Method::POST, &unknown, &None, Some("admin")).await;
        assert_eq!(status, 404, "{body}");
        let bad = act("worker-7".to_string(), "decommission");
        let (status, body) = send(&base, &Method::POST, &bad, &None, Some("admin")).await;
        assert_eq!(status, 400, "{body}");
    }
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `/v1/admin/nodes` and `/v1/admin/nodes/{node_id}` (AEGIS ADR-073, clause
//! 13; ADR-061): who reads the node registry, what a role that only reads is
//! shown, who decommissions a node, and what the routes refuse.

use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;
use reqwest::Method;
use serde_json::{json, Value};

use super::admin_nodes::{admin_nodes_router, AdminNodesState};
use super::test_support::{
    consumer, identity_provider, operator, send, send_with_headers, serve, service_account,
    tenant_user,
};
use aegis_orchestrator_core::domain::cluster::{
    ConfigScope, ConfigType, NodeConfigAssignment, NodeId, NodeRegistryRepository, NodeRole,
    RegisteredNode, RegistryStatus, RuntimeRegistryAssignment,
};
use aegis_orchestrator_core::domain::iam::AegisRole;

const NODES: &str = "/v1/admin/nodes";
const WORKER: &str = "7b0c4a7e-2f0b-4d57-9a43-0c1d2e3f4a5b";
const EDGE: &str = "0d9a5a1c-6d6e-4f0e-8a0b-5f2f4c3b2a19";

fn node(id: &str, hostname: &str, role: NodeRole) -> RegisteredNode {
    RegisteredNode {
        node_id: NodeId::from_string(id).unwrap(),
        hostname: hostname.to_string(),
        role,
        registry_status: RegistryStatus::Active,
        software_version: "1.4.0".to_string(),
        metadata: HashMap::from([
            ("zone".to_string(), "eu-1".to_string()),
            ("join_token".to_string(), "jt-1".to_string()),
        ]),
        config_version: Some("abc".to_string()),
        registered_at: "2026-12-01T00:00:00Z".parse().unwrap(),
        decommissioned_at: None,
    }
}

/// A node as the routes answer it, with `join_token` as given.
fn answered(id: &str, hostname: &str, role: &str, join_token: &str) -> Value {
    json!({
        "node_id": id,
        "hostname": hostname,
        "role": role,
        "registry_status": "active",
        "software_version": "1.4.0",
        "metadata": { "zone": "eu-1", "join_token": join_token },
        "config_version": "abc",
        "registered_at": "2026-12-01T00:00:00Z",
        "decommissioned_at": null,
    })
}

/// A registry of two nodes that counts its reads and notes each node taken
/// out, with who did it.
struct Registry {
    nodes: Vec<RegisteredNode>,
    reads: Mutex<usize>,
    decommissioned: Mutex<Vec<(NodeId, String)>>,
}

impl Registry {
    fn of_two() -> Arc<Self> {
        Arc::new(Self {
            nodes: vec![
                node(WORKER, "worker-7", NodeRole::Worker),
                node(EDGE, "laptop", NodeRole::Edge),
            ],
            reads: Mutex::new(0),
            decommissioned: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait::async_trait]
impl NodeRegistryRepository for Registry {
    async fn find_registered_node(
        &self,
        node_id: &NodeId,
    ) -> anyhow::Result<Option<RegisteredNode>> {
        *self.reads.lock() += 1;
        Ok(self.nodes.iter().find(|n| n.node_id == *node_id).cloned())
    }
    async fn list_registered_nodes(&self) -> anyhow::Result<Vec<RegisteredNode>> {
        *self.reads.lock() += 1;
        Ok(self.nodes.clone())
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
        assert!(decommissioned, "these routes bring no node back");
        let Some(mut node) = self.nodes.iter().find(|n| n.node_id == *node_id).cloned() else {
            return Ok(None);
        };
        self.decommissioned
            .lock()
            .push((*node_id, operator.to_string()));
        node.decommission()?;
        Ok(Some(node))
    }
    async fn assign_config(&self, _: &NodeConfigAssignment) -> anyhow::Result<()> {
        unreachable!("not written by these routes")
    }
    async fn get_config_assignments(
        &self,
        node_id: &NodeId,
    ) -> anyhow::Result<Vec<NodeConfigAssignment>> {
        Ok(vec![NodeConfigAssignment {
            node_id: *node_id,
            config_type: ConfigType::AegisConfig,
            scope: ConfigScope::Node,
            assigned_at: "2026-12-02T00:00:00Z".parse().unwrap(),
        }])
    }
    async fn assign_runtime_registry(&self, _: &RuntimeRegistryAssignment) -> anyhow::Result<()> {
        unreachable!("not written by these routes")
    }
    async fn get_runtime_registry_assignments(
        &self,
        _: &NodeId,
    ) -> anyhow::Result<Vec<RuntimeRegistryAssignment>> {
        unreachable!("not read by these routes")
    }
}

async fn served(registry: Option<Arc<Registry>>) -> String {
    serve(
        admin_nodes_router(AdminNodesState {
            registry: registry.map(|registry| registry as Arc<dyn NodeRegistryRepository>),
        }),
        Some(identity_provider(&[
            ("admin", operator(AegisRole::Admin), ""),
            ("operator", operator(AegisRole::Operator), ""),
            ("readonly", operator(AegisRole::Readonly), ""),
            ("consumer", consumer("u-1"), "node:read node:list"),
            ("tenant", tenant_user("u-2", "acme"), "node:read node:list"),
            ("service", service_account(), "node:read node:list"),
        ])),
        None,
    )
    .await
}

#[tokio::test]
async fn every_operator_role_reads_the_registry_and_no_one_else_does() {
    let registry = Registry::of_two();
    let base = served(Some(registry.clone())).await;
    let one = format!("{NODES}/{WORKER}");
    for role in ["admin", "operator"] {
        let (status, headers, body) =
            send_with_headers(&base, &Method::GET, NODES, &None, Some(role)).await;
        assert_eq!(status, 200, "{role}: {body}");
        assert_eq!(headers["cache-control"], "no-store", "{role}");
        assert_eq!(
            body,
            json!([
                answered(WORKER, "worker-7", "worker", "jt-1"),
                answered(EDGE, "laptop", "edge", "jt-1"),
            ]),
            "{role}"
        );

        let (status, body) = send(&base, &Method::GET, &one, &None, Some(role)).await;
        assert_eq!(status, 200, "{role}: {body}");
        let mut node = answered(WORKER, "worker-7", "worker", "jt-1");
        node["config_assignments"] = json!([{
            "config_type": "aegis-config",
            "scope": "node",
            "assigned_at": "2026-12-02T00:00:00Z",
        }]);
        assert_eq!(body, node, "{role}");
    }
    assert_eq!(*registry.reads.lock(), 4);

    for path in [NODES, one.as_str()] {
        for caller in ["consumer", "tenant", "service"] {
            let (status, body) = send(&base, &Method::GET, path, &None, Some(caller)).await;
            assert_eq!(status, 403, "{path} as {caller}: {body}");
            assert_eq!(body["error"], "operator_required", "{caller}");
        }
        let (status, _) = send(&base, &Method::GET, path, &None, None).await;
        assert_eq!(status, 401, "{path}");
    }
    assert_eq!(*registry.reads.lock(), 4, "a refused caller reads nothing");
}

/// What a node reports of itself may hold a credential: a role that only
/// reads is shown none.
#[tokio::test]
async fn a_readonly_operator_is_shown_no_secret_a_node_reports() {
    let base = served(Some(Registry::of_two())).await;
    let (status, body) = send(&base, &Method::GET, NODES, &None, Some("readonly")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body,
        json!([
            answered(WORKER, "worker-7", "worker", "[REDACTED]"),
            answered(EDGE, "laptop", "edge", "[REDACTED]"),
        ])
    );
    let path = format!("{NODES}/{EDGE}");
    let (status, body) = send(&base, &Method::GET, &path, &None, Some("readonly")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["metadata"],
        json!({ "zone": "eu-1", "join_token": "[REDACTED]" })
    );
    assert_eq!(body["hostname"], "laptop", "{body}");
}

#[tokio::test]
async fn the_list_is_paged_and_a_request_the_routes_cannot_serve_is_refused() {
    let registry = Registry::of_two();
    let base = served(Some(registry.clone())).await;
    let path = format!("{NODES}?limit=1&offset=1");
    let (status, body) = send(&base, &Method::GET, &path, &None, Some("admin")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, json!([answered(EDGE, "laptop", "edge", "jt-1")]));
    let path = format!("{NODES}?limit=1000&offset=2");
    let (status, body) = send(&base, &Method::GET, &path, &None, Some("admin")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, json!([]));
    assert_eq!(*registry.reads.lock(), 2);

    for query in ["limit=0", "limit=1001", "limit=-1", "offset=-1", "role=edge"] {
        let path = format!("{NODES}?{query}");
        let (status, body) = send(&base, &Method::GET, &path, &None, Some("admin")).await;
        assert_eq!(status, 400, "{query}: {body}");
    }
    let path = format!("{NODES}/worker-7");
    let (status, body) = send(&base, &Method::GET, &path, &None, Some("admin")).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(*registry.reads.lock(), 2, "a refused request read the registry");

    let path = format!("{NODES}/{}", uuid::Uuid::new_v4());
    let (status, body) = send(&base, &Method::GET, &path, &None, Some("admin")).await;
    assert_eq!(status, 404, "{body}");
}

#[tokio::test]
async fn an_operator_who_may_write_decommissions_a_node() {
    let registry = Registry::of_two();
    let base = served(Some(registry.clone())).await;
    let one = format!("{NODES}/{WORKER}");
    for caller in ["readonly", "consumer", "tenant", "service"] {
        let (status, body) = send(&base, &Method::DELETE, &one, &None, Some(caller)).await;
        assert_eq!(status, 403, "{caller}: {body}");
    }
    let (status, _) = send(&base, &Method::DELETE, &one, &None, None).await;
    assert_eq!(status, 401);
    assert!(
        registry.decommissioned.lock().is_empty(),
        "a refused caller took a node out"
    );

    for role in ["admin", "operator"] {
        let (status, body) = send(&base, &Method::DELETE, &one, &None, Some(role)).await;
        assert_eq!(status, 200, "{role}: {body}");
        assert_eq!(body["node_id"], WORKER, "{role}: {body}");
        assert_eq!(body["registry_status"], "decommissioned", "{role}: {body}");
        assert!(body["decommissioned_at"].is_string(), "{role}: {body}");
    }
    let worker = NodeId::from_string(WORKER).unwrap();
    assert_eq!(
        *registry.decommissioned.lock(),
        [AegisRole::Admin, AegisRole::Operator].map(|role| (worker, operator(role).sub)),
        "the registry is told who did it"
    );

    let unknown = format!("{NODES}/{}", uuid::Uuid::new_v4());
    let (status, body) = send(&base, &Method::DELETE, &unknown, &None, Some("admin")).await;
    assert_eq!(status, 404, "{body}");
    let bad = format!("{NODES}/worker-7");
    let (status, body) = send(&base, &Method::DELETE, &bad, &None, Some("admin")).await;
    assert_eq!(status, 400, "{body}");
}

#[tokio::test]
async fn no_other_method_is_served_and_a_node_without_a_database_says_so() {
    let base = served(Some(Registry::of_two())).await;
    let one = format!("{NODES}/{WORKER}");
    for path in [NODES, one.as_str()] {
        for method in [Method::POST, Method::PUT, Method::PATCH] {
            let (status, _) = send(&base, &method, path, &None, Some("admin")).await;
            assert_eq!(status, 405, "{method} {path}");
        }
    }
    let (status, _) = send(&base, &Method::DELETE, NODES, &None, Some("admin")).await;
    assert_eq!(status, 405, "DELETE {NODES}");

    let base = served(None).await;
    for path in [NODES, one.as_str()] {
        let (status, _) = send(&base, &Method::GET, path, &None, Some("admin")).await;
        assert_eq!(status, 503, "{path}");
        let (status, _) = send(&base, &Method::GET, path, &None, Some("consumer")).await;
        assert_eq!(status, 403, "{path}: the role is checked first");
    }
    let (status, _) = send(&base, &Method::DELETE, &one, &None, Some("admin")).await;
    assert_eq!(status, 503, "DELETE {one}");
}

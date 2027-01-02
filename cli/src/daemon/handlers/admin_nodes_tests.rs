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

use super::admin_nodes::{admin_nodes_router, AdminNodesState, NodeRuns};
use super::test_support::{
    consumer, identity_provider, operator, send, send_with_headers, serve, service_account,
    tenant_user,
};
use aegis_orchestrator_core::domain::cluster::{
    ConfigScope, ConfigType, NodeConfigAssignment, NodeHardware, NodeId, NodeRegistryRepository,
    NodeRole, RegisteredNode, RegistryStatus, RuntimeRegistryAssignment,
};
use aegis_orchestrator_core::domain::cluster_membership::{
    AdmissionAct, NodeAdmissionRepository, WaitingNode,
};
use aegis_orchestrator_core::domain::iam::AegisRole;
use aegis_orchestrator_core::domain::node_config_versions::{
    ConfigVersion, NodeConfigSnapshot, NodeConfigStanding, NodeConfigVersions,
};
use aegis_orchestrator_core::infrastructure::cluster::overview::NodeRun;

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
        region: Some("eu-west".to_string()),
        hardware: Some(NodeHardware {
            cpu_cores: 8,
            memory_gb: 32,
            gpu_count: 1,
            vram_gb: 24,
        }),
        tags: vec!["ssd".to_string()],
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
        "region": "eu-west",
        "hardware": { "cpu_cores": 8, "memory_gb": 32, "gpu_count": 1, "vram_gb": 24 },
        "tags": ["ssd"],
    })
}

/// One run, on [`WORKER`], and each read that was asked for.
#[derive(Default)]
struct Runs {
    asked: Mutex<Vec<(String, i64)>>,
}

const RUN: &str = "3f0e6f5a-52a5-4f1c-8f0e-2b1f3d4c5e6f";
const AGENT: &str = "5b2d7c1e-9a4f-4c3b-8d2e-1f0a9b8c7d6e";

#[async_trait::async_trait]
impl NodeRuns for Runs {
    async fn runs_on(&self, node_id: &NodeId, limit: i64) -> anyhow::Result<Vec<NodeRun>> {
        self.asked.lock().push((node_id.to_string(), limit));
        if node_id.to_string() != WORKER {
            return Ok(vec![]);
        }
        Ok(vec![NodeRun {
            execution_id: RUN.parse()?,
            tenant_id: "acme".to_string(),
            agent_id: AGENT.parse()?,
            agent_name: Some("reviewer".to_string()),
            workflow_execution_id: None,
            status: "running".to_string(),
            started_at: "2026-12-31T10:00:00Z".parse()?,
        }])
    }
}

/// Every node's newest configuration is version 8, and each confirmed the
/// version given here; `Err` when the versions cannot be read.
struct Versions(Result<Option<i64>, ()>);

#[async_trait::async_trait]
impl NodeConfigVersions for Versions {
    async fn standing(&self, _: &NodeId) -> anyhow::Result<Option<NodeConfigStanding>> {
        let acknowledged = self.0.map_err(|()| anyhow::anyhow!("no answer"))?;
        Ok(Some(NodeConfigStanding {
            assigned: NodeConfigSnapshot {
                version: ConfigVersion::new(8).unwrap(),
                aegis_config: json!({ "llm": { "api_key": "sk-1" } }),
                runtime_registry: json!({}),
                assigned_at: "2026-12-02T00:00:00Z".parse().unwrap(),
            },
            distributed: false,
            acknowledged: acknowledged.and_then(ConfigVersion::new),
        }))
    }
    async fn record_distributed(&self, _: &NodeId, _: ConfigVersion) -> anyhow::Result<()> {
        unreachable!("not written by these routes")
    }
    async fn acknowledge(&self, _: &NodeId, _: ConfigVersion) -> anyhow::Result<bool> {
        unreachable!("only the node confirms")
    }
}

/// A registry of two nodes that counts its reads and notes each node taken
/// out, with who did it.
struct Registry {
    nodes: Vec<RegisteredNode>,
    reads: Mutex<usize>,
    decommissioned: Mutex<Vec<(NodeId, String)>>,
    /// Each approval and rejection that was asked for, and by whom.
    decided: Mutex<Vec<(&'static str, NodeId, String)>>,
}

/// The worker waits for an approval; [`REJECTED`] was rejected.
#[async_trait::async_trait]
impl NodeAdmissionRepository for Registry {
    async fn waiting(&self) -> anyhow::Result<Vec<WaitingNode>> {
        Ok(vec![WaitingNode {
            node: RegisteredNode {
                registry_status: RegistryStatus::Pending,
                ..node(WORKER, "worker-7", NodeRole::Worker)
            },
            display_name: Some("Worker seven".to_string()),
            grpc_address: Some("10.0.0.7:50056".to_string()),
            last_heartbeat_at: None,
        }])
    }
    async fn approve(&self, node_id: &NodeId, operator: &str) -> anyhow::Result<AdmissionAct> {
        self.decide("approve", node_id, operator)
    }
    async fn reject(&self, node_id: &NodeId, operator: &str) -> anyhow::Result<AdmissionAct> {
        self.decide("reject", node_id, operator)
    }
    async fn is_admitted(&self, _: &NodeId) -> anyhow::Result<bool> {
        unreachable!("not asked by these routes")
    }
}

const REJECTED: &str = "5c1f0b9e-7a3d-4e2c-9b8a-6d5e4f3a2b1c";

impl Registry {
    fn decide(
        &self,
        act: &'static str,
        node_id: &NodeId,
        operator: &str,
    ) -> anyhow::Result<AdmissionAct> {
        self.decided
            .lock()
            .push((act, *node_id, operator.to_string()));
        Ok(match node_id.to_string().as_str() {
            WORKER => AdmissionAct::Changed,
            REJECTED => AdmissionAct::NotWaiting(RegistryStatus::Rejected),
            _ => AdmissionAct::UnknownNode,
        })
    }

    fn of_two() -> Arc<Self> {
        Arc::new(Self {
            nodes: vec![
                node(WORKER, "worker-7", NodeRole::Worker),
                node(EDGE, "laptop", NodeRole::Edge),
            ],
            reads: Mutex::new(0),
            decommissioned: Mutex::new(Vec::new()),
            decided: Mutex::new(Vec::new()),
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
    let runs = registry.as_ref().map(|_| Arc::new(Runs::default()));
    served_with(registry, runs).await
}

async fn served_with(registry: Option<Arc<Registry>>, runs: Option<Arc<Runs>>) -> String {
    let versions = registry.as_ref().map(|_| Versions(Ok(Some(7))));
    served_with_versions(registry, runs, versions).await
}

async fn served_with_versions(
    registry: Option<Arc<Registry>>,
    runs: Option<Arc<Runs>>,
    versions: Option<Versions>,
) -> String {
    serve(
        admin_nodes_router(AdminNodesState {
            admission: registry
                .clone()
                .map(|registry| registry as Arc<dyn NodeAdmissionRepository>),
            registry: registry.map(|registry| registry as Arc<dyn NodeRegistryRepository>),
            runs: runs.map(|runs| runs as Arc<dyn NodeRuns>),
            versions: versions.map(|versions| Arc::new(versions) as Arc<dyn NodeConfigVersions>),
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
        node["assignment_state"] = json!("stale");
        node["pending_config_version"] = json!("8");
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

/// ADR-073 §5d: the state of a node's configuration and the version that
/// waits for it, never the configuration itself. An edge daemon keeps its own
/// configuration, so it has neither.
#[tokio::test]
async fn a_node_is_read_with_the_state_of_its_configuration() {
    for (confirmed, state, pending) in [
        (None, "assigned", json!("8")),
        (Some(7), "stale", json!("8")),
        (Some(8), "acknowledged", Value::Null),
    ] {
        let versions = Some(Versions(Ok(confirmed)));
        let base = served_with_versions(Some(Registry::of_two()), None, versions).await;
        for role in ["admin", "operator", "readonly"] {
            let path = format!("{NODES}/{WORKER}");
            let (status, body) = send(&base, &Method::GET, &path, &None, Some(role)).await;
            assert_eq!(status, 200, "{role}: {body}");
            assert_eq!(body["assignment_state"], state, "{role}: {body}");
            assert_eq!(body["pending_config_version"], pending, "{role}: {body}");
            assert!(!body.to_string().contains("sk-1"), "{role}: {body}");
        }
        let path = format!("{NODES}/{EDGE}");
        let (status, body) = send(&base, &Method::GET, &path, &None, Some("admin")).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["assignment_state"], Value::Null, "{body}");
        assert_eq!(body["pending_config_version"], Value::Null, "{body}");
    }

    let unread = Some(Versions(Err(())));
    let base = served_with_versions(Some(Registry::of_two()), None, unread).await;
    let path = format!("{NODES}/{WORKER}");
    let (status, body) = send(&base, &Method::GET, &path, &None, Some("admin")).await;
    assert_eq!(status, 500, "a state not read is not left out: {body}");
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

    for query in [
        "limit=0",
        "limit=1001",
        "limit=-1",
        "offset=-1",
        "role=edge",
    ] {
        let path = format!("{NODES}?{query}");
        let (status, body) = send(&base, &Method::GET, &path, &None, Some("admin")).await;
        assert_eq!(status, 400, "{query}: {body}");
    }
    let path = format!("{NODES}/worker-7");
    let (status, body) = send(&base, &Method::GET, &path, &None, Some("admin")).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(
        *registry.reads.lock(),
        2,
        "a refused request read the registry"
    );

    let path = format!("{NODES}/{}", uuid::Uuid::new_v4());
    let (status, body) = send(&base, &Method::GET, &path, &None, Some("admin")).await;
    assert_eq!(status, 404, "{body}");
}

#[tokio::test]
async fn every_operator_role_reads_the_runs_on_a_node_and_no_one_else_does() {
    let runs = Arc::new(Runs::default());
    let base = served_with(Some(Registry::of_two()), Some(runs.clone())).await;
    let path = format!("{NODES}/{WORKER}/executions");
    for role in ["admin", "operator", "readonly"] {
        let (status, headers, body) =
            send_with_headers(&base, &Method::GET, &path, &None, Some(role)).await;
        assert_eq!(status, 200, "{role}: {body}");
        assert_eq!(headers["cache-control"], "no-store", "{role}");
        assert_eq!(
            body,
            json!([{
                "execution_id": RUN,
                "tenant_id": "acme",
                "agent_id": AGENT,
                "agent_name": "reviewer",
                "workflow_execution_id": null,
                "status": "running",
                "started_at": "2026-12-31T10:00:00Z",
            }]),
            "{role}"
        );
    }
    let idle = format!("{NODES}/{EDGE}/executions?limit=5");
    let (status, body) = send(&base, &Method::GET, &idle, &None, Some("admin")).await;
    assert_eq!((status, body), (200, json!([])));
    let asked = |id: &str, limit| (id.to_string(), limit);
    let expected = [
        asked(WORKER, 200),
        asked(WORKER, 200),
        asked(WORKER, 200),
        asked(EDGE, 5),
    ];
    assert_eq!(*runs.asked.lock(), expected);

    for caller in ["consumer", "tenant", "service"] {
        let (status, body) = send(&base, &Method::GET, &path, &None, Some(caller)).await;
        assert_eq!(status, 403, "{caller}: {body}");
    }
    let (status, _) = send(&base, &Method::GET, &path, &None, None).await;
    assert_eq!(status, 401);
    for bad in [
        format!("{NODES}/worker-7/executions"),
        format!("{path}?limit=0"),
        format!("{path}?limit=1001"),
        format!("{path}?tenant=acme"),
    ] {
        let (status, body) = send(&base, &Method::GET, &bad, &None, Some("admin")).await;
        assert_eq!(status, 400, "{bad}: {body}");
    }
    assert_eq!(
        runs.asked.lock().len(),
        4,
        "a refused request read the runs"
    );

    let base = served(None).await;
    let (status, _) = send(&base, &Method::GET, &path, &None, Some("admin")).await;
    assert_eq!(status, 503);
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

/// DEC-61 clause 6: every operator role sees the nodes that wait, and only
/// one that may write approves or rejects one.
#[tokio::test]
async fn an_operator_who_may_write_approves_or_rejects_a_waiting_node() {
    let registry = Registry::of_two();
    let base = served(Some(registry.clone())).await;
    let pending = format!("{NODES}/pending");
    for (role, token) in [
        ("admin", "jt-1"),
        ("operator", "jt-1"),
        ("readonly", "[REDACTED]"),
    ] {
        let (status, headers, body) =
            send_with_headers(&base, &Method::GET, &pending, &None, Some(role)).await;
        assert_eq!(status, 200, "{role}: {body}");
        assert_eq!(headers["cache-control"], "no-store", "{role}");
        let mut node = answered(WORKER, "worker-7", "worker", token);
        node["registry_status"] = json!("pending");
        node["display_name"] = json!("Worker seven");
        node["grpc_address"] = json!("10.0.0.7:50056");
        node["last_heartbeat_at"] = Value::Null;
        assert_eq!(body, json!([node]), "{role}");
    }
    for caller in ["consumer", "tenant", "service"] {
        let (status, body) = send(&base, &Method::GET, &pending, &None, Some(caller)).await;
        assert_eq!(status, 403, "{caller}: {body}");
    }

    let acts = [
        (Method::POST, "approve", "active"),
        (Method::DELETE, "reject", "rejected"),
    ];
    for (method, act, _) in &acts {
        let path = format!("{NODES}/{WORKER}/{act}");
        for caller in ["readonly", "consumer", "tenant", "service"] {
            let (status, body) = send(&base, method, &path, &None, Some(caller)).await;
            assert_eq!(status, 403, "{act} as {caller}: {body}");
        }
        let (status, _) = send(&base, method, &path, &None, None).await;
        assert_eq!(status, 401, "{act}");
    }
    assert!(
        registry.decided.lock().is_empty(),
        "a refused caller decided"
    );

    for (method, act, becomes) in &acts {
        let path = format!("{NODES}/{WORKER}/{act}");
        let (status, body) = send(&base, method, &path, &None, Some("operator")).await;
        assert_eq!(status, 200, "{act}: {body}");
        assert_eq!(
            body,
            json!({ "node_id": WORKER, "registry_status": becomes }),
            "{act}"
        );
        let path = format!("{NODES}/{REJECTED}/{act}");
        let (status, body) = send(&base, method, &path, &None, Some("admin")).await;
        assert_eq!(status, 409, "{act}: {body}");
        assert_eq!(body["error"], "not_waiting", "{act}: {body}");
        assert_eq!(body["registry_status"], "rejected", "{act}: {body}");
        let path = format!("{NODES}/{EDGE}/{act}");
        let (status, body) = send(&base, method, &path, &None, Some("admin")).await;
        assert_eq!(status, 404, "{act}: {body}");
        let path = format!("{NODES}/worker-7/{act}");
        let (status, body) = send(&base, method, &path, &None, Some("admin")).await;
        assert_eq!(status, 400, "{act}: {body}");
    }
    let worker = NodeId::from_string(WORKER).unwrap();
    let by = operator(AegisRole::Operator).sub;
    let decided = registry.decided.lock().clone();
    assert_eq!(decided[0], ("approve", worker, by.clone()));
    assert_eq!(decided[3], ("reject", worker, by));

    let base = served(None).await;
    let (status, _) = send(&base, &Method::GET, &pending, &None, Some("admin")).await;
    assert_eq!(status, 503);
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

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The hub-and-spoke tools and the `edge_daemon_release` action (AEGIS
//! ADR-157 D10), driven through a real `ToolInvocationService` with the real
//! spoke and host-state services over in-memory stores, and a stand-in hub
//! on the edge connection registry: each acts in its caller's tenant only,
//! and a release or a bootstrap reaches a spoke through a hub that is not the
//! daemon being replaced, under the edge's own security context.

use super::*;
use crate::application::edge::dispatch_to_edge::DispatchToEdgeService;
use crate::application::edge::fleet::{EdgeFleetResolver, FleetDispatcher, FleetRegistry};
use crate::application::edge::issue_enrollment_token::{
    EnrollmentCaller, EnrollmentTokenIssuer, IssuedEnrollmentToken,
};
use crate::application::edge::manage_spokes::ManageSpokesService;
use crate::application::host_state_service::HostStateService;
use crate::domain::cluster::NodePeerStatus;
use crate::domain::edge::{
    EdgeCapabilities, EdgeConnectionState, EdgeDaemon, EdgeDaemonRepository, EdgeGroup,
    EdgeGroupId, EdgeGroupRepoError, EdgeGroupRepository,
};
use crate::domain::edge_spoke::{InMemorySpokeRepository, SpokeRepository, SSH_HUB_CAPABILITY};
use crate::domain::host_state::{HostState, HostStateManifest, HostStateRepository};
use crate::domain::iam::{IdentityKind, TenantScope, UserIdentity, ZaruTier};
use crate::domain::repository::RepositoryError;
use crate::domain::shared_kernel::NodeId;
use crate::domain::workflow::{Blackboard, StateName, WorkflowExecution, WorkflowId};
use crate::infrastructure::aegis_cluster_proto::{edge_command, EdgeCommand, EdgeResult};
use crate::infrastructure::cluster::call_attestation::{
    CallAttestation, ISSUE_ENROLLMENT_TOKEN_METHOD, MAX_LIFETIME,
};
use crate::infrastructure::edge::EdgeConnectionRegistry;
use serde_json::json;

const ALICE: &str = "5e6f0000-alice";
const BOB: &str = "7a8b0000-bob";
const KEY_MARKER: &str = "Mk7-spoke-private-key-marker";
const TOKEN_MARKER: &str = "Mk7-enrollment-token-marker";
const HOST_KEY: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIazEu89wgQZ4bqs3d63QSMzYVa0MuJ2e2gKTKqu+UUO";
const SHA: &str = "6b86b273ff34fce19d6b804eff5a3f5747ada4eaa22f1d49c01e52ddb7875b4b";
const ENROLLED: &str = "9b2e3c4d-0000-4000-8000-0000000000aa";

fn identity(sub: &str) -> UserIdentity {
    UserIdentity {
        sub: sub.to_string(),
        realm_slug: "zaru-consumer".to_string(),
        email: None,
        email_verified: false,
        name: None,
        identity_kind: IdentityKind::ConsumerUser {
            zaru_tier: ZaruTier::Pro,
            tenant_id: TenantId::for_consumer_user(sub).unwrap(),
        },
    }
}

fn tenant(sub: &str) -> TenantId {
    TenantId::for_consumer_user(sub).unwrap()
}

fn scope(sub: &str) -> TenantScope {
    TenantScope::new(tenant(sub), identity(sub).identity_kind)
}

#[derive(Default)]
struct Edges(parking_lot::Mutex<Vec<EdgeDaemon>>);

#[async_trait]
impl EdgeDaemonRepository for Edges {
    async fn upsert(&self, e: &EdgeDaemon) -> anyhow::Result<()> {
        self.0.lock().push(e.clone());
        Ok(())
    }
    async fn get(&self, id: &NodeId) -> anyhow::Result<Option<EdgeDaemon>> {
        Ok(self.0.lock().iter().find(|e| &e.node_id == id).cloned())
    }
    async fn list_by_tenant(&self, t: &TenantId) -> anyhow::Result<Vec<EdgeDaemon>> {
        Ok(self
            .0
            .lock()
            .iter()
            .filter(|e| &e.tenant_id == t)
            .cloned()
            .collect())
    }
    async fn list_all(&self) -> anyhow::Result<Vec<EdgeDaemon>> {
        Ok(self.0.lock().clone())
    }
    async fn update_status(&self, _: &NodeId, _: NodePeerStatus) -> anyhow::Result<()> {
        Ok(())
    }
    async fn record_heartbeat(&self, _: &NodeId) -> anyhow::Result<()> {
        Ok(())
    }
    async fn update_tags(&self, _: &NodeId, _: &[String]) -> anyhow::Result<()> {
        Ok(())
    }
    async fn update_display_name(&self, _: &NodeId, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn update_capabilities(&self, _: &NodeId, _: &EdgeCapabilities) -> anyhow::Result<()> {
        Ok(())
    }
    async fn delete(&self, _: &NodeId) -> anyhow::Result<()> {
        Ok(())
    }
}

struct NoGroups;

#[async_trait]
impl EdgeGroupRepository for NoGroups {
    async fn create(&self, _: &EdgeGroup) -> Result<(), EdgeGroupRepoError> {
        Ok(())
    }
    async fn get(&self, _: &EdgeGroupId) -> Result<Option<EdgeGroup>, EdgeGroupRepoError> {
        Ok(None)
    }
    async fn list_by_tenant(&self, _: &TenantId) -> Result<Vec<EdgeGroup>, EdgeGroupRepoError> {
        Ok(vec![])
    }
    async fn list_all(&self) -> Result<Vec<EdgeGroup>, EdgeGroupRepoError> {
        Ok(vec![])
    }
    async fn update(&self, _: &EdgeGroup) -> Result<(), EdgeGroupRepoError> {
        Ok(())
    }
    async fn delete(&self, _: &EdgeGroupId) -> Result<(), EdgeGroupRepoError> {
        Ok(())
    }
}

struct NoStates;

#[async_trait]
impl HostStateRepository for NoStates {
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
    async fn list_active(&self, _: &TenantId) -> Result<Vec<HostState>, RepositoryError> {
        Ok(vec![])
    }
    async fn archive(&self, _: &TenantId, _: &str) -> Result<bool, RepositoryError> {
        Ok(false)
    }
}

/// Issues a marked token, recording the tenant it was issued for and the
/// attestation it was handed, if any.
#[derive(Default)]
struct Issuer(parking_lot::Mutex<Vec<(TenantId, Option<CallAttestation>)>>);

impl Issuer {
    fn tenants(&self) -> Vec<TenantId> {
        self.0.lock().iter().map(|(t, _)| t.clone()).collect()
    }
}

#[async_trait]
impl EnrollmentTokenIssuer for Issuer {
    async fn issue(
        &self,
        tenant_id: &TenantId,
        _: &str,
        caller: EnrollmentCaller<'_>,
    ) -> anyhow::Result<IssuedEnrollmentToken> {
        let attestation = match caller {
            EnrollmentCaller::Attested(a) => Some(a.clone()),
            _ => None,
        };
        self.0.lock().push((tenant_id.clone(), attestation));
        Ok(IssuedEnrollmentToken {
            token: SensitiveString::new(TOKEN_MARKER.to_string()),
            expires_at: chrono::Utc::now(),
            controller_endpoint: "controller:50051".into(),
            qr_payload: SensitiveString::new(String::new()),
            command_hint: SensitiveString::new(String::new()),
        })
    }
}

struct World {
    service: ToolInvocationService,
    host_states: Arc<HostStateService>,
    registry: EdgeConnectionRegistry,
    edges: Arc<Edges>,
    spokes: Arc<InMemorySpokeRepository>,
    runs: Arc<InMemoryWorkflowExecutionRepository>,
    issuer: Arc<Issuer>,
}

fn world() -> World {
    let edges = Arc::new(Edges::default());
    let spokes = Arc::new(InMemorySpokeRepository::default());
    let registry = EdgeConnectionRegistry::new();
    let resolver = Arc::new(EdgeFleetResolver::new(
        edges.clone(),
        Arc::new(NoGroups),
        registry.clone(),
        spokes.clone(),
    ));
    let dispatch = Arc::new(DispatchToEdgeService::new(edges.clone(), registry.clone()));
    let dispatcher = Arc::new(FleetDispatcher::new(dispatch, FleetRegistry::new()));
    let secrets = Arc::new(
        crate::infrastructure::secrets_manager::SecretsManager::from_store(
            Arc::new(crate::infrastructure::secrets_manager::TestSecretStore::new()),
            Arc::new(crate::infrastructure::event_bus::EventBus::new(16)),
        ),
    );
    let host_states = Arc::new(HostStateService::new(
        Arc::new(NoStates),
        resolver,
        dispatcher,
        Some(secrets),
    ));
    let runs = Arc::new(InMemoryWorkflowExecutionRepository::new());
    let issuer = Arc::new(Issuer::default());
    let agent = test_agent_with_tools(&[]);
    let execution = Execution::new_with_id(
        ExecutionId::new(),
        agent.id,
        ExecutionInput {
            intent: None,
            input: json!({}),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        },
        5,
        "zaru-pro".to_string(),
    );
    let (fsal, volume_registry, _root) = test_fsal_deps();
    let service = ToolInvocationService::new(
        Arc::new(InMemorySealSessionRepository::new()),
        Arc::new(crate::infrastructure::security_context::InMemorySecurityContextRepository::new()),
        Arc::new(SealMiddleware::new()),
        Arc::new(ToolRouter::new(ToolRouter::builtin_dispatchers())),
        fsal,
        volume_registry,
        Arc::new(FilteringAgentLifecycleService { agent }),
        Arc::new(LogsTestExecutionService { execution }),
        Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(64)),
        None,
    )
    .with_host_state_service(host_states.clone())
    .with_spoke_service(Arc::new(ManageSpokesService::new(
        edges.clone(),
        spokes.clone(),
    )))
    .with_enrollment_token_issuer(issuer.clone())
    .with_workflow_execution_repo(runs.clone());
    World {
        service,
        host_states,
        registry,
        edges,
        spokes,
        runs,
        issuer,
    }
}

fn edge(tenant: &TenantId, tools: &[&str]) -> EdgeDaemon {
    EdgeDaemon {
        node_id: NodeId::new(),
        tenant_id: tenant.clone(),
        public_key: vec![0; 32],
        capabilities: EdgeCapabilities {
            local_tools: tools.iter().map(|t| t.to_string()).collect(),
            ..EdgeCapabilities::default()
        },
        status: NodePeerStatus::Active,
        connection: EdgeConnectionState::Disconnected {
            since: chrono::Utc::now(),
        },
        last_heartbeat_at: None,
        enrolled_at: chrono::Utc::now(),
        display_name: "edge".into(),
    }
}

/// A hub on the registry answering every call with `reply`; the calls it
/// was sent come back from the task once the guard is dropped.
fn hub(
    w: &World,
    node: NodeId,
    reply: fn(&str, &Value) -> Value,
) -> (
    crate::infrastructure::edge::EdgeConnectionGuard,
    tokio::task::JoinHandle<Vec<(String, String, Value)>>,
) {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<EdgeCommand>(8);
    let guard = w.registry.register(node, tx);
    let pending = w.registry.pending().clone();
    let task = tokio::spawn(async move {
        let mut seen = Vec::new();
        while let Some(EdgeCommand {
            command: Some(edge_command::Command::InvokeTool(inv)),
        }) = rx.recv().await
        {
            let args = crate::application::edge::prost_struct_to_json(inv.args.as_ref().unwrap());
            let report = reply(&inv.tool_name, &args);
            seen.push((
                inv.tool_name.clone(),
                inv.security_context_name.clone(),
                args,
            ));
            pending.complete(
                &uuid::Uuid::parse_str(&inv.command_id).unwrap(),
                EdgeResult {
                    ok: true,
                    exit_code: 0,
                    stdout: vec![],
                    stderr: vec![],
                    structured_result: crate::application::edge::json_value_to_prost_struct(report)
                        .ok(),
                    error_kind: String::new(),
                    error_message: String::new(),
                },
            );
        }
        seen
    });
    (guard, task)
}

fn installed(_: &str, args: &Value) -> Value {
    json!({
        "changed": 1, "failed": 0,
        "resources": [{ "id": "edge-daemon", "status": "changed", "diff": "" }],
        "install": { "node_id": ENROLLED, "echo": args["enrollment_token"] },
        "ssh_session": { "spoke": args["spoke"]["name"] },
    })
}

async fn call(w: &World, sub: &str, tool: &str, mut args: Value) -> Value {
    let id = identity(sub);
    match w
        .service
        .invoke_aegis_edge_spoke_tool(tool, &mut args, ExecutionId::new(), Some(&id), &scope(sub))
        .await
    {
        Ok(ToolInvocationResult::Direct(v)) => v,
        other => panic!("{tool} answered {other:?}"),
    }
}

fn registration(name: &str, hub: NodeId) -> Value {
    json!({
        "name": name,
        "hub": hub.to_string(),
        "address": "10.121.0.9",
        "port": 2222,
        "user": "aegis",
        "host_key": HOST_KEY,
        "ssh_key": format!("ssh/{name}#private_key"),
        "tags": ["appliance"],
    })
}

async fn store_key(w: &World, sub: &str, name: &str) {
    w.host_states
        .put_secret(
            &tenant(sub),
            &format!("ssh/{name}"),
            [("private_key".to_string(), KEY_MARKER.to_string())].into(),
        )
        .await
        .unwrap();
}

fn release() -> Value {
    json!({ "url": "https://releases.example/aegis-x86_64", "sha256": SHA })
}

#[tokio::test]
async fn the_spoke_tools_act_in_the_callers_tenant_only() {
    let w = world();
    let hub_a = edge(&tenant(ALICE), &[SSH_HUB_CAPABILITY]);
    w.edges.upsert(&hub_a).await.unwrap();

    let registered = call(
        &w,
        ALICE,
        "aegis.edge.spoke.register",
        registration("appliance-1", hub_a.node_id),
    )
    .await;
    let spoke = registered["spoke"].clone();
    assert_eq!(spoke["host_key"], HOST_KEY, "{registered}");
    assert_eq!(spoke["port"], 2222);
    let id = spoke["id"].as_str().unwrap().to_string();

    let listed = call(&w, ALICE, "aegis.edge.spoke.list", json!({})).await;
    assert_eq!(listed["spokes"].as_array().unwrap().len(), 1, "{listed}");
    let got = call(&w, ALICE, "aegis.edge.spoke.get", json!({ "spoke_id": id })).await;
    assert_eq!(got["spoke"]["name"], "appliance-1", "{got}");

    // Bob sees none of it, cannot remove it, and cannot use Alice's hub.
    let bobs = call(&w, BOB, "aegis.edge.spoke.list", json!({})).await;
    assert_eq!(bobs["spokes"], json!([]), "{bobs}");
    let read = call(&w, BOB, "aegis.edge.spoke.get", json!({ "spoke_id": id })).await;
    assert!(read.get("error").is_some(), "{read}");
    let removed = call(
        &w,
        BOB,
        "aegis.edge.spoke.delete",
        json!({ "spoke_id": id }),
    )
    .await;
    assert!(removed.get("error").is_some(), "{removed}");
    assert!(w
        .spokes
        .get(&tenant(ALICE), &NodeId::from_string(&id).unwrap())
        .await
        .unwrap()
        .is_some());
    let borrowed = call(
        &w,
        BOB,
        "aegis.edge.spoke.register",
        registration("appliance-2", hub_a.node_id),
    )
    .await;
    assert!(borrowed.get("error").is_some(), "{borrowed}");
    // A tenant named in the arguments is not a way into another tenant.
    let mut args = json!({ "tenant_id": tenant(ALICE).as_str() });
    let id_b = identity(BOB);
    let named = w
        .service
        .invoke_aegis_edge_spoke_tool(
            "aegis.edge.spoke.list",
            &mut args,
            ExecutionId::new(),
            Some(&id_b),
            &scope(BOB),
        )
        .await;
    assert!(named.is_err(), "{named:?}");

    let deleted = call(
        &w,
        ALICE,
        "aegis.edge.spoke.delete",
        json!({ "spoke_id": id }),
    )
    .await;
    assert_eq!(deleted["deleted"], id.as_str(), "{deleted}");
}

#[tokio::test]
async fn a_release_through_the_tool_runs_on_a_different_hub_under_the_edges_context() {
    let w = world();
    let a = tenant(ALICE);
    let hub_a = edge(&a, &[SSH_HUB_CAPABILITY]);
    let member = edge(&a, &[]);
    w.edges.upsert(&hub_a).await.unwrap();
    w.edges.upsert(&member).await.unwrap();
    let mut entry = registration("member-1", hub_a.node_id);
    entry["daemon"] = json!(member.node_id.to_string());
    call(&w, ALICE, "aegis.edge.spoke.register", entry).await;
    store_key(&w, ALICE, "member-1").await;
    let (guard, seen) = hub(&w, hub_a.node_id, installed);

    // Bob cannot release Alice's daemon.
    let refused = call(
        &w,
        BOB,
        "aegis.edge.daemon.release",
        json!({ "target": { "Node": member.node_id.to_string() }, "release": release() }),
    )
    .await;
    assert_eq!(refused["failed_hosts"], 1, "{refused}");
    assert_eq!(refused["hosts"][0]["ok"], false, "{refused}");

    let run = call(
        &w,
        ALICE,
        "aegis.edge.daemon.release",
        json!({ "target": { "Node": member.node_id.to_string() }, "release": release() }),
    )
    .await;
    assert_eq!(run["failed_hosts"], 0, "{run}");
    assert!(!run.to_string().contains(KEY_MARKER), "{run}");
    drop(guard);
    let sent = seen.await.unwrap();
    assert_eq!(sent.len(), 1, "only Alice's release reached the hub");
    let (tool, context, args) = &sent[0];
    assert_eq!(tool, "ssh.edge.install");
    assert_eq!(context, "host-admin");
    assert_eq!(args["spoke"]["daemon"], member.node_id.to_string());
    assert_eq!(args["release"]["sha256"], SHA);
}

#[tokio::test]
async fn a_bootstrap_through_the_tool_enrolls_in_the_callers_tenant() {
    let w = world();
    let a = tenant(ALICE);
    let hub_a = edge(&a, &[SSH_HUB_CAPABILITY]);
    w.edges.upsert(&hub_a).await.unwrap();
    let registered = call(
        &w,
        ALICE,
        "aegis.edge.spoke.register",
        registration("new-host", hub_a.node_id),
    )
    .await;
    let id = registered["spoke"]["id"].as_str().unwrap().to_string();
    store_key(&w, ALICE, "new-host").await;
    let (guard, seen) = hub(&w, hub_a.node_id, installed);

    let refused = call(
        &w,
        BOB,
        "aegis.edge.spoke.bootstrap",
        json!({ "spoke_id": id, "release": release() }),
    )
    .await;
    assert!(refused.get("error").is_some(), "{refused}");

    let host = call(
        &w,
        ALICE,
        "aegis.edge.spoke.bootstrap",
        json!({ "spoke_id": id, "release": release(), "ssh_hub": true }),
    )
    .await;
    assert_eq!(host["ok"], true, "{host}");
    assert!(!host.to_string().contains(TOKEN_MARKER), "{host}");
    assert!(!host.to_string().contains(KEY_MARKER), "{host}");
    assert_eq!(
        w.spokes
            .get(&a, &NodeId::from_string(&id).unwrap())
            .await
            .unwrap()
            .unwrap()
            .daemon,
        Some(NodeId::from_string(ENROLLED).unwrap())
    );
    assert_eq!(
        w.issuer.tenants(),
        vec![a],
        "issued for Alice's tenant only"
    );
    drop(guard);
    let sent = seen.await.unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, "ssh.edge.install");
    assert_eq!(sent[0].1, "host-admin");
    assert_eq!(sent[0].2["enrollment_token"], TOKEN_MARKER);
    assert_eq!(sent[0].2["ssh_hub"], true);
}

#[tokio::test]
async fn a_bootstrap_through_the_tool_hands_the_issuer_an_attestation_for_the_callers_tenant() {
    let w = world();
    let a = tenant(ALICE);
    let hub_a = edge(&a, &[SSH_HUB_CAPABILITY]);
    w.edges.upsert(&hub_a).await.unwrap();
    let registered = call(
        &w,
        ALICE,
        "aegis.edge.spoke.register",
        registration("attested-host", hub_a.node_id),
    )
    .await;
    let id = registered["spoke"]["id"].as_str().unwrap().to_string();
    store_key(&w, ALICE, "attested-host").await;
    let (guard, _seen) = hub(&w, hub_a.node_id, installed);

    let before = chrono::Utc::now().timestamp_millis();
    let host = call(
        &w,
        ALICE,
        "aegis.edge.spoke.bootstrap",
        json!({ "spoke_id": id, "release": release() }),
    )
    .await;
    drop(guard);
    assert_eq!(host["ok"], true, "{host}");

    let issued = w.issuer.0.lock().clone();
    assert_eq!(issued.len(), 1, "{issued:?}");
    let (issued_in, attestation) = &issued[0];
    let attestation = attestation
        .as_ref()
        .expect("the tool hands the issuer the orchestrator's attestation, not nothing");
    assert_eq!(issued_in, &a);
    assert_eq!(attestation.tenant, a.as_str(), "attested in Alice's tenant");
    assert_eq!(attestation.principal, ALICE);
    assert_eq!(attestation.via, "seal_session");
    assert!(!attestation.reference.is_empty());
    assert_eq!(attestation.method, ISSUE_ENROLLMENT_TOKEN_METHOD);
    assert!(
        attestation.expires_at_ms > before
            && attestation.expires_at_ms
                <= chrono::Utc::now().timestamp_millis() + MAX_LIFETIME.num_milliseconds(),
        "expires within a minute: {attestation:?}"
    );
    assert_eq!(attestation.nonce.len(), 32, "16 random bytes in hex");

    // The run's record names the attestation, never the token.
    assert_eq!(
        host["enrollment_attestation"]["nonce"],
        attestation.nonce.as_str()
    );
    assert_eq!(host["enrollment_attestation"]["tenant"], a.as_str());
    assert_eq!(host["enrollment_attestation"]["principal"], ALICE);
    assert!(!host.to_string().contains(TOKEN_MARKER), "{host}");
}

async fn run_of(w: &World, sub: &str) -> uuid::Uuid {
    let id = ExecutionId::new();
    let now = chrono::Utc::now();
    let run = WorkflowExecution {
        id,
        workflow_id: WorkflowId::new(),
        tenant_id: tenant(sub),
        status: crate::domain::execution::ExecutionStatus::Running,
        current_state: StateName::new("RELEASE").unwrap(),
        blackboard: Blackboard::new(),
        input: json!({}),
        state_outputs: HashMap::new(),
        final_output: None,
        started_at: now,
        last_transition_at: now,
        initiating_user_sub: Some(sub.to_string()),
    };
    w.runs.save_for_tenant(&tenant(sub), &run).await.unwrap();
    id.0
}

#[tokio::test]
async fn the_release_action_releases_through_a_hub_as_the_run() {
    let w = world();
    let a = tenant(ALICE);
    let hub_a = edge(&a, &[SSH_HUB_CAPABILITY]);
    let member = edge(&a, &[]);
    w.edges.upsert(&hub_a).await.unwrap();
    w.edges.upsert(&member).await.unwrap();
    let mut entry = registration("member-1", hub_a.node_id);
    entry["daemon"] = json!(member.node_id.to_string());
    call(&w, ALICE, "aegis.edge.spoke.register", entry).await;
    store_key(&w, ALICE, "member-1").await;
    let (guard, seen) = hub(&w, hub_a.node_id, installed);
    let run = run_of(&w, ALICE).await;
    // A step's arguments are rendered strings: the target is JSON text.
    let args = json!({
        "target": format!("{{\"Node\":\"{}\"}}", member.node_id),
        "url": "https://releases.example/aegis-x86_64",
        "sha256": SHA,
    })
    .to_string();

    // The run belongs to Alice: in Bob's tenant there is no such run.
    let other = w
        .service
        .run_host_action(&tenant(BOB), run, "edge_daemon_release", &args)
        .await;
    assert!(!other.ok);

    let answer = w
        .service
        .run_host_action(&a, run, "edge_daemon_release", &args)
        .await;
    assert!(answer.ok, "{:?}", answer.sentence);
    assert_eq!(answer.result["failed_hosts"], 0, "{}", answer.result);
    drop(guard);
    let sent = seen.await.unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, "ssh.edge.install");
    assert_eq!(sent[0].2["spoke"]["daemon"], member.node_id.to_string());
}

#[tokio::test]
async fn the_tools_are_listed_and_release_and_bootstrap_wait_for_approval() {
    let router = ToolRouter::new(ToolRouter::builtin_dispatchers());
    let listed = router.list_tools().await.unwrap();
    assert!(router.requires_approval("aegis.edge.daemon.release"));
    assert!(router.requires_approval("aegis.edge.spoke.bootstrap"));
    for tool in [
        "aegis.edge.spoke.register",
        "aegis.edge.spoke.list",
        "aegis.edge.spoke.get",
        "aegis.edge.spoke.delete",
    ] {
        assert!(!router.requires_approval(tool), "{tool}");
    }
    for tool in super::super::edge_spokes::EDGE_SPOKE_TOOLS {
        let schema = &listed
            .iter()
            .find(|t| t.name == tool)
            .unwrap_or_else(|| panic!("{tool} is not listed"))
            .input_schema;
        assert_eq!(schema["type"], "object", "{tool}");
        let required: Vec<&str> = schema["required"]
            .as_array()
            .map(|r| r.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        assert_eq!(
            required,
            crate::domain::mcp::ToolInputContract::required_fields(tool),
            "{tool}: the schema and the argument check agree"
        );
    }
}

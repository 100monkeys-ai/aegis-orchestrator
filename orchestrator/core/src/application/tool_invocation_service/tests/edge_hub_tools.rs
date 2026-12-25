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
use crate::application::edge::manage_rings::ManageRingsService;
use crate::application::edge::manage_spokes::ManageSpokesService;
use crate::application::host_state_service::HostStateService;
use crate::domain::cluster::NodePeerStatus;
use crate::domain::edge::{
    EdgeCapabilities, EdgeConnectionState, EdgeDaemon, EdgeDaemonRepository, EdgeGroup,
    EdgeGroupId, EdgeGroupRepoError, EdgeGroupRepository,
};
use crate::domain::edge_ring::InMemoryHubRingRepository;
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
    async fn update_public_key(
        &self,
        _: &crate::domain::shared_kernel::NodeId,
        _: &[u8],
    ) -> anyhow::Result<()> {
        Ok(())
    }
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
    async fn update_tags(&self, id: &NodeId, tags: &[String]) -> anyhow::Result<()> {
        for e in self.0.lock().iter_mut().filter(|e| &e.node_id == id) {
            e.capabilities.tags = tags.to_vec();
        }
        Ok(())
    }
    async fn update_display_name(&self, id: &NodeId, name: &str) -> anyhow::Result<()> {
        for e in self.0.lock().iter_mut().filter(|e| &e.node_id == id) {
            e.display_name = name.to_string();
        }
        Ok(())
    }
    async fn update_capabilities(&self, _: &NodeId, _: &EdgeCapabilities) -> anyhow::Result<()> {
        Ok(())
    }
    async fn delete(&self, id: &NodeId) -> anyhow::Result<()> {
        self.0.lock().retain(|e| &e.node_id != id);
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

/// A tenant's edge groups, in memory.
#[derive(Default)]
struct Groups(parking_lot::Mutex<Vec<EdgeGroup>>);

#[async_trait]
impl EdgeGroupRepository for Groups {
    async fn create(&self, group: &EdgeGroup) -> Result<(), EdgeGroupRepoError> {
        self.0.lock().push(group.clone());
        Ok(())
    }
    async fn get(&self, id: &EdgeGroupId) -> Result<Option<EdgeGroup>, EdgeGroupRepoError> {
        Ok(self.0.lock().iter().find(|g| &g.id == id).cloned())
    }
    async fn list_by_tenant(&self, t: &TenantId) -> Result<Vec<EdgeGroup>, EdgeGroupRepoError> {
        Ok(self
            .0
            .lock()
            .iter()
            .filter(|g| &g.tenant_id == t)
            .cloned()
            .collect())
    }
    async fn list_all(&self) -> Result<Vec<EdgeGroup>, EdgeGroupRepoError> {
        Ok(self.0.lock().clone())
    }
    async fn update(&self, group: &EdgeGroup) -> Result<(), EdgeGroupRepoError> {
        let mut all = self.0.lock();
        let at = all
            .iter_mut()
            .find(|g| g.id == group.id)
            .ok_or(EdgeGroupRepoError::NotFound)?;
        *at = group.clone();
        Ok(())
    }
    async fn delete(&self, id: &EdgeGroupId) -> Result<(), EdgeGroupRepoError> {
        self.0.lock().retain(|g| &g.id != id);
        Ok(())
    }
}

/// The host states, in memory; the newest version of a name is its active one.
#[derive(Default)]
struct States(parking_lot::Mutex<Vec<HostState>>);

#[async_trait]
impl HostStateRepository for States {
    async fn save_version(
        &self,
        tenant: &TenantId,
        yaml: &str,
        manifest: &HostStateManifest,
        by: &str,
    ) -> Result<HostState, RepositoryError> {
        let mut states = self.0.lock();
        let name = manifest.metadata.name.clone();
        let earlier = states
            .iter()
            .filter(|s| &s.tenant_id == tenant && s.name == name)
            .count();
        let state = HostState {
            id: uuid::Uuid::new_v4(),
            tenant_id: tenant.clone(),
            name,
            version: earlier as i32 + 1,
            status: crate::domain::host_state::HostStateStatus::Active,
            manifest_yaml: yaml.to_string(),
            manifest: manifest.clone(),
            created_by: by.to_string(),
            created_at: chrono::Utc::now(),
        };
        states.push(state.clone());
        Ok(state)
    }
    async fn get_active(
        &self,
        tenant: &TenantId,
        name: &str,
    ) -> Result<Option<HostState>, RepositoryError> {
        let states = self.0.lock();
        let mut newest = states.iter().rev();
        Ok(newest
            .find(|s| &s.tenant_id == tenant && s.name == name)
            .cloned())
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
    /// The inner envelope of every call a hub stand-in was sent.
    inner: Arc<parking_lot::Mutex<Vec<crate::infrastructure::aegis_cluster_proto::SealEnvelope>>>,
    /// The fleet runs in flight on this node.
    fleets: FleetRegistry,
}

fn world() -> World {
    world_with(None, None)
}

/// The world, on a node whose own host runs the edge daemon `own` (ADR-157
/// D6), with the approval gate `approvals` when given (ADR-126).
fn world_with(
    own: Option<NodeId>,
    approvals: Option<Arc<crate::application::tool_approval_service::ToolApprovalService>>,
) -> World {
    let edges = Arc::new(Edges::default());
    let groups = Arc::new(Groups::default());
    let spokes = Arc::new(InMemorySpokeRepository::default());
    let registry = EdgeConnectionRegistry::new();
    let resolver = Arc::new(EdgeFleetResolver::new(
        edges.clone(),
        Arc::new(NoGroups),
        registry.clone(),
        spokes.clone(),
    ));
    let dispatch = Arc::new(DispatchToEdgeService::new(edges.clone(), registry.clone()));
    let fleets = FleetRegistry::new();
    let dispatcher = Arc::new(FleetDispatcher::new(dispatch.clone(), fleets.clone()));
    let edge_router = (
        dispatch,
        resolver.clone(),
        dispatcher.clone(),
        Arc::new(crate::application::edge::fleet::CancelFleetService::new(
            fleets.clone(),
            registry.clone(),
        )),
    );
    let secrets = Arc::new(
        crate::infrastructure::secrets_manager::SecretsManager::from_store(
            Arc::new(crate::infrastructure::secrets_manager::TestSecretStore::new()),
            Arc::new(crate::infrastructure::event_bus::EventBus::new(16)),
        ),
    );
    let host_states = HostStateService::new(
        Arc::new(States::default()),
        resolver,
        dispatcher,
        Some(secrets),
    );
    let host_states = Arc::new(match own {
        Some(node) => host_states.with_own_host(node),
        None => host_states,
    });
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
        Arc::new(FilteringAgentLifecycleService { agent, owner: None }),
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
    .with_ring_service(Arc::new(ManageRingsService::new(
        edges.clone(),
        spokes.clone(),
        Arc::new(InMemoryHubRingRepository::default()),
        registry.clone(),
    )))
    .with_enrollment_token_issuer(issuer.clone())
    .with_edge_router(edge_router.0, edge_router.1, edge_router.2, edge_router.3)
    .with_edge_host_services(
        Arc::new(crate::application::edge::manage_groups::ManageGroupsService::new(groups.clone())),
        Arc::new(crate::application::edge::manage_tags::ManageTagsService::new(edges.clone())),
        Arc::new(
            crate::application::edge::revoke_edge::RevokeEdgeService::new(
                edges.clone(),
                registry.clone(),
            ),
        ),
    )
    .with_workflow_execution_repo(runs.clone());
    let service = match approvals {
        Some(approvals) => service.with_tool_approvals(approvals),
        None => service,
    };
    World {
        service,
        host_states,
        registry,
        edges,
        spokes,
        runs,
        issuer,
        inner: Default::default(),
        fleets,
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

/// The calls a hub was sent, each as its three recorded parts.
type HubCalls = tokio::task::JoinHandle<Vec<(String, String, Value)>>;

/// A hub on the registry answering every call with `reply`; the calls it
/// was sent come back from the task once the guard is dropped.
fn hub(
    w: &World,
    node: NodeId,
    reply: fn(&str, &Value) -> Value,
) -> (crate::infrastructure::edge::EdgeConnectionGuard, HubCalls) {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<EdgeCommand>(8);
    let guard = w.registry.register(node, tx);
    let pending = w.registry.pending().clone();
    let inner = w.inner.clone();
    let task = tokio::spawn(async move {
        let mut seen = Vec::new();
        while let Some(EdgeCommand {
            command: Some(edge_command::Command::InvokeTool(inv)),
        }) = rx.recv().await
        {
            let args = crate::application::edge::prost_struct_to_json(inv.args.as_ref().unwrap());
            inner.lock().extend(inv.seal_envelope.clone());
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

/// ADR-157 Updates, 2026-12-11: a bootstrap of a spoke that already runs an
/// enrolled daemon is refused before any token is issued or any hub is
/// asked to install, through the tool as through the route.
#[tokio::test]
async fn a_bootstrap_of_an_enrolled_spoke_is_refused_before_a_token_is_issued() {
    let w = world();
    let a = tenant(ALICE);
    let hub_a = edge(&a, &[SSH_HUB_CAPABILITY]);
    w.edges.upsert(&hub_a).await.unwrap();
    let registered = call(
        &w,
        ALICE,
        "aegis.edge.spoke.register",
        registration("enrolled-host", hub_a.node_id),
    )
    .await;
    let id = registered["spoke"]["id"].as_str().unwrap().to_string();
    store_key(&w, ALICE, "enrolled-host").await;
    let (guard, seen) = hub(&w, hub_a.node_id, installed);
    let first = call(
        &w,
        ALICE,
        "aegis.edge.spoke.bootstrap",
        json!({ "spoke_id": id, "release": release(), "ssh_hub": true }),
    )
    .await;
    assert_eq!(first["ok"], true, "{first}");

    let again = call(
        &w,
        ALICE,
        "aegis.edge.spoke.bootstrap",
        json!({ "spoke_id": id, "release": release(), "ssh_hub": true }),
    )
    .await;
    let sentence = again["error"].as_str().unwrap_or_default().to_string();
    assert!(
        sentence.contains("already runs the enrolled edge daemon")
            && sentence.contains("aegis.edge.daemon.release"),
        "{again}"
    );
    assert_eq!(w.issuer.tenants().len(), 1, "no second token was issued");
    drop(guard);
    assert_eq!(seen.await.unwrap().len(), 1, "the hub installed once");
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
    run_with_input(w, sub, json!({})).await
}

/// A running workflow run of `sub`'s whose stored input is `input`.
async fn run_with_input(w: &World, sub: &str, input: Value) -> uuid::Uuid {
    let id = ExecutionId::new();
    let now = chrono::Utc::now();
    let run = WorkflowExecution {
        workload_initiator: None,
        seal_attestation: None,
        id,
        workflow_id: WorkflowId::new(),
        tenant_id: tenant(sub),
        status: crate::domain::execution::ExecutionStatus::Running,
        current_state: StateName::new("RELEASE").unwrap(),
        blackboard: Blackboard::new(),
        input,
        state_outputs: HashMap::new(),
        final_output: None,
        started_at: now,
        last_transition_at: now,
        initiating_user_sub: Some(sub.to_string()),
        initiating_identity_kind: None,
        security_context_name: "aegis-system-operator".to_string(),
        running_states: Vec::new(),
    };
    w.runs.save_for_tenant(&tenant(sub), &run).await.unwrap();
    id.0
}

/// A release from a workflow's step waits for the run's person: nothing
/// reaches the host until they answer (the release on approval is
/// `a_gated_host_action_answers_pending_at_once_and_runs_as_the_run_once_approved`).
/// In another tenant there is no such run.
#[tokio::test]
async fn the_release_action_waits_for_the_runs_person_and_another_tenant_has_no_such_run() {
    let w = world_with(None, Some(approvals()));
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
        .run_host_action(&tenant(BOB), run, None, "edge_daemon_release", &args)
        .await;
    assert!(!other.ok);
    assert!(other.result.get("approval_pending").is_none());

    let answer = w
        .service
        .run_host_action(&a, run, None, "edge_daemon_release", &args)
        .await;
    assert!(!answer.ok);
    assert!(
        answer.result["approval_pending"]["approval_id"].is_string(),
        "the release did not wait for the run's person: {}",
        answer.result
    );
    drop(guard);
    assert!(
        seen.await.unwrap().is_empty(),
        "the release reached the host unanswered"
    );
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
    for tool in super::super::edge_spokes::EDGE_SPOKE_TOOLS
        .iter()
        .chain(super::super::edge_spokes::EDGE_HOST_TOOLS.iter())
        .chain(["aegis.edge.ring.delete"].iter())
        .copied()
    {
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

fn approvals() -> Arc<crate::application::tool_approval_service::ToolApprovalService> {
    Arc::new(
        crate::application::tool_approval_service::ToolApprovalService::new(
            Arc::new(
                crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository::new(),
            ),
            Arc::new(crate::infrastructure::event_bus::EventBus::new(16)),
        ),
    )
}

/// ADR-157 D6, Placement: a workflow's step that would act on the host of
/// the node running it is refused before the gate, with the reason and a
/// `placement_refused` answer the worker re-places the step on; nothing
/// reaches the host and no person is asked.
#[tokio::test]
async fn a_workflow_step_on_this_nodes_own_host_is_refused_for_placement_before_the_gate() {
    let a = tenant(ALICE);
    let mut own = edge(&a, &[]);
    let own_id = own.node_id;
    own.display_name = "own-host".into();
    let gate = approvals();
    let w = world_with(Some(own_id), Some(gate.clone()));
    w.edges.upsert(&own).await.unwrap();
    let (guard, seen) = hub(&w, own_id, installed);
    let run = run_of(&w, ALICE).await;
    let args = json!({
        "target": format!("{{\"Node\":\"{own_id}\"}}"),
        "tool": "cmd.run",
        "args": "{\"command\":\"systemctl restart aegis-core\"}",
    })
    .to_string();

    let answer = w
        .service
        .run_host_action(&a, run, None, "edge_fleet_invoke", &args)
        .await;
    assert!(!answer.ok);
    let sentence = answer.sentence.clone().unwrap_or_default();
    assert!(
        sentence.contains(&own_id.to_string()) && sentence.contains("never run from that host"),
        "the reason names the host and the rule: {sentence}"
    );
    assert!(
        answer.result.get("placement_refused").is_some(),
        "the worker reads a placement refusal: {}",
        answer.result
    );
    assert!(
        gate.list_all(None, crate::domain::tool_approval::RequestPage::ALL)
            .await
            .unwrap()
            .is_empty(),
        "no person was asked"
    );
    drop(guard);
    assert!(seen.await.unwrap().is_empty(), "nothing reached the host");
}

/// A plan is not gated, so every way to ask for one sends a host the same: a
/// person's call (over MCP, or over REST, whose route takes a sealed call of
/// this tool), a workflow's step, and the step of a run a schedule started.
/// None sends a command of a version nobody approved, and each says which.
#[tokio::test]
async fn every_way_to_plan_sends_no_command_of_a_version_not_approved() {
    let w = world();
    let a = tenant(ALICE);
    let host = edge(&a, &[]);
    w.edges.upsert(&host).await.unwrap();
    let (guard, seen) = hub(&w, host.node_id, |_, args| {
        let motd = json!({ "id": "motd", "kind": "file", "status": "ok", "diff": "in place" });
        json!({ "check": args["check"], "changed": 0, "failed": 0, "resources": [motd] })
    });
    let manifest = format!(
        "apiVersion: 100monkeys.ai/v1\nkind: HostState\nmetadata: {{ name: motd }}\nspec:\n  \
         target: {{ Node: {} }}\n  resources:\n    \
         - {{ id: motd, kind: file, path: /etc/motd, content: hi }}\n    \
         - {{ id: look, kind: command, run: [touch, /run-a], unless: [guard-a] }}\n",
        host.node_id
    );
    let id = identity(ALICE);
    let tool = |name: &'static str, mut args: Value| {
        let (w, id) = (&w, &id);
        async move {
            let run = ExecutionId::new();
            let answer = w
                .service
                .invoke_aegis_host_state_tool(name, &mut args, run, Some(id), &scope(ALICE))
                .await;
            match answer {
                Ok(ToolInvocationResult::Direct(v)) => v,
                other => panic!("{name} answered {other:?}"),
            }
        }
    };
    let saved = tool(
        "aegis.host_state.create",
        json!({ "manifest_yaml": manifest }),
    )
    .await;
    assert_eq!(saved["host_state"]["version"], 1, "{saved}");

    let args = json!({ "name": "motd" });
    let mut answers = vec![tool("aegis.host_state.plan", args.clone()).await];
    let step = run_of(&w, ALICE).await;
    let scheduled = run_of(&w, ALICE).await;
    let mut run = w
        .runs
        .find_by_id_for_tenant(&a, ExecutionId(scheduled))
        .await
        .unwrap()
        .unwrap();
    run.security_context_name = crate::domain::schedule::SCHEDULED_RUN_SECURITY_CONTEXT.to_string();
    w.runs.save_for_tenant(&a, &run).await.unwrap();
    for run in [step, scheduled] {
        let answer = w
            .service
            .run_host_action(&a, run, None, "host_state_plan", &args.to_string())
            .await;
        assert!(answer.ok, "{:?} {}", answer.sentence, answer.result);
        answers.push(answer.result);
    }

    drop(guard);
    let sent = seen.await.unwrap();
    assert_eq!(sent.len(), 3);
    for (tool, _, args) in &sent {
        assert_eq!(tool, "host.apply");
        assert_eq!(args["check"], true);
        let resources = args["state"]["resources"].as_array().unwrap();
        assert_eq!(resources.len(), 1, "{args}");
        assert_eq!(resources[0]["id"], "motd", "{args}");
    }
    for answer in &answers {
        let look = &answer["hosts"][0]["report"]["resources"][1];
        assert_eq!(look["id"], "look", "{answer}");
        let diff = look["diff"].as_str().unwrap_or_default();
        assert!(
            diff.starts_with("not checked: this version is not approved yet"),
            "{answer}"
        );
    }
}

/// A workflow's step names a host its state targets and it did not reach.
/// The step succeeds as before: a run fails a step that answers a sentence,
/// so its result says it.
#[tokio::test]
async fn a_step_names_the_host_it_did_not_reach_and_a_failed_one_says_why() {
    use crate::domain::tool_approval::{ToolApprovalDecision, ToolApprovalId};

    let a = tenant(ALICE);
    let gate = approvals();
    let w = world_with(None, Some(gate.clone()));
    let mut reached = edge(&a, &[]);
    reached.display_name = "node-1".into();
    let mut away = edge(&a, &[]);
    away.display_name = "node-2".into();
    w.edges.upsert(&reached).await.unwrap();
    w.edges.upsert(&away).await.unwrap();
    let manifest = "apiVersion: 100monkeys.ai/v1\nkind: HostState\nmetadata: { name: motd }\n\
                    spec:\n  target: All\n  resources:\n    \
                    - { id: motd, kind: file, path: /etc/motd, content: hi }\n";
    w.host_states.register(&a, manifest, ALICE).await.unwrap();
    let args = json!({ "name": "motd" }).to_string();
    let run = run_of(&w, ALICE).await;
    let (guard, _) = hub(
        &w,
        reached.node_id,
        |_, _| json!({ "changed": 0, "failed": 0, "resources": [] }),
    );
    let step = |action: &'static str| w.service.run_host_action(&a, run, None, action, &args);

    let answer = step("host_state_plan").await;

    assert!(answer.ok, "{:?}", answer.sentence);
    assert_eq!(answer.sentence, None);
    let summary = answer.result["summary"].as_str().unwrap_or_default();
    assert!(
        summary.starts_with("checked 1 of 2 hosts; node-2: not reached"),
        "{summary}"
    );
    drop(guard);
    let _guard = failing_edge(&w, reached.node_id);
    let asked = step("host_state_apply").await;
    let id = asked.result["approval_pending"]["approval_id"].clone();
    let id = ToolApprovalId::from_string(id.as_str().unwrap()).unwrap();
    gate.decide(id, &a, ALICE, ToolApprovalDecision::Once, &w.service)
        .await
        .unwrap();
    let outcome = json!({ "approval_id": id.to_string() }).to_string();
    let failed = w
        .service
        .run_host_action(&a, run, None, "host_action_outcome", &outcome)
        .await;
    assert!(!failed.ok);
    let sentence = failed.sentence.unwrap_or_default();
    assert!(
        sentence.starts_with("applied to 0 of 2 hosts; node-1 failed: a pod did not start"),
        "{sentence}"
    );
    assert!(sentence.contains("; node-2: not reached"), "{sentence}");
}

/// An edge whose every call fails.
fn failing_edge(w: &World, node: NodeId) -> crate::infrastructure::edge::EdgeConnectionGuard {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<EdgeCommand>(8);
    let guard = w.registry.register(node, tx);
    let pending = w.registry.pending().clone();
    tokio::spawn(async move {
        while let Some(EdgeCommand {
            command: Some(edge_command::Command::InvokeTool(inv)),
        }) = rx.recv().await
        {
            pending.complete(
                &uuid::Uuid::parse_str(&inv.command_id).unwrap(),
                EdgeResult {
                    ok: false,
                    exit_code: 1,
                    stdout: vec![],
                    stderr: vec![],
                    structured_result: None,
                    error_kind: "apply_failed".into(),
                    error_message: "a pod did not start".into(),
                },
            );
        }
    });
    guard
}

/// The approval wait is the workflow's, not the call's (ADR-126 D2): a
/// gated host action answers its pending approval at once; the run reads
/// the outcome by `host_action_outcome`; once the person approves, the
/// orchestrator runs the step as the run's own (its arguments, its
/// placement), and the outcome is the step's result.
#[tokio::test]
async fn a_gated_host_action_answers_pending_at_once_and_runs_as_the_run_once_approved() {
    let a = tenant(ALICE);
    let gate = approvals();
    let w = world_with(None, Some(gate.clone()));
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
    let args = json!({
        "target": format!("{{\"Node\":\"{}\"}}", member.node_id),
        "url": "https://releases.example/aegis-x86_64",
        "sha256": SHA,
    })
    .to_string();

    let answer = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        w.service
            .run_host_action(&a, run, None, "edge_daemon_release", &args),
    )
    .await
    .expect("a gated host action answers at once, not when its person answers");
    assert!(!answer.ok);
    let approval_id = answer.result["approval_pending"]["approval_id"]
        .as_str()
        .unwrap_or_else(|| panic!("no pending approval in {}", answer.result))
        .to_string();
    let outcome_args = json!({ "approval_id": approval_id }).to_string();

    let waiting = w
        .service
        .run_host_action(&a, run, None, "host_action_outcome", &outcome_args)
        .await;
    assert_eq!(
        waiting.result["approval_pending"]["approval_id"], approval_id,
        "still waiting: {}",
        waiting.result
    );
    let foreign = w
        .service
        .run_host_action(
            &tenant(BOB),
            run,
            None,
            "host_action_outcome",
            &outcome_args,
        )
        .await;
    assert!(!foreign.ok);
    assert!(foreign.result.get("approval_pending").is_none());

    gate.decide(
        crate::domain::tool_approval::ToolApprovalId::from_string(&approval_id).unwrap(),
        &a,
        ALICE,
        crate::domain::tool_approval::ToolApprovalDecision::Once,
        &w.service,
    )
    .await
    .unwrap();

    let outcome = w
        .service
        .run_host_action(&a, run, None, "host_action_outcome", &outcome_args)
        .await;
    assert!(outcome.ok, "{:?} {}", outcome.sentence, outcome.result);
    assert_eq!(outcome.result["failed_hosts"], 0, "{}", outcome.result);
    drop(guard);
    let sent = seen.await.unwrap();
    assert_eq!(sent.len(), 1, "released once, on approval");
    assert_eq!(sent[0].0, "ssh.edge.install");
    assert_eq!(sent[0].2["spoke"]["daemon"], member.node_id.to_string());
}

/// A workflow's gated host action on a node with no approval store has no
/// person to ask, so it is refused and nothing reaches the host.
#[tokio::test]
async fn a_gated_host_action_on_a_node_with_no_approval_store_is_refused() {
    let a = tenant(ALICE);
    let w = world_with(None, None);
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
    let args = json!({
        "target": format!("{{\"Node\":\"{}\"}}", member.node_id),
        "url": "https://releases.example/aegis-x86_64",
        "sha256": SHA,
    })
    .to_string();

    let answer = w
        .service
        .run_host_action(&a, run, None, "edge_daemon_release", &args)
        .await;
    assert!(!answer.ok, "a gated host action ran with no approval store");
    let sentence = answer.sentence.clone().unwrap_or_default();
    assert!(
        sentence.contains("no approval store"),
        "the refusal says why: {sentence}"
    );
    drop(guard);
    assert!(seen.await.unwrap().is_empty(), "nothing reached the host");
}

/// Each member a spoke of the other's hub, with its pinned host key.
async fn trust(w: &World, sub: &str, a: NodeId, b: NodeId) {
    for (hub, member, name) in [(a, b, "b-by-a"), (b, a, "a-by-b")] {
        let mut r = registration(name, hub);
        r["daemon"] = json!(member.to_string());
        let answer = call(w, sub, "aegis.edge.spoke.register", r).await;
        assert!(answer.get("spoke").is_some(), "{answer}");
    }
}

#[tokio::test]
async fn the_ring_tools_declare_list_and_get_in_the_callers_tenant_only() {
    let w = world();
    let a = edge(&tenant(ALICE), &[SSH_HUB_CAPABILITY]);
    let b = edge(&tenant(ALICE), &[SSH_HUB_CAPABILITY]);
    w.edges.upsert(&a).await.unwrap();
    w.edges.upsert(&b).await.unwrap();
    let ring = json!({
        "name": "hubs",
        "members": [a.node_id.to_string(), b.node_id.to_string()],
    });

    // Refused, with its reason, until each member is a spoke of the other's hub.
    let early = call(&w, ALICE, "aegis.edge.ring.declare", ring.clone()).await;
    assert!(
        early["error"]
            .as_str()
            .unwrap_or("")
            .contains("is not a spoke of hub"),
        "{early}"
    );

    trust(&w, ALICE, a.node_id, b.node_id).await;
    let declared = call(&w, ALICE, "aegis.edge.ring.declare", ring.clone()).await;
    let id = declared["ring"]["id"].as_str().expect("a ring").to_string();
    assert_eq!(
        declared["ring"]["members"],
        json!([a.node_id.to_string(), b.node_id.to_string()]),
        "{declared}"
    );
    assert_eq!(declared["ring"]["grace_seconds"], 120);

    let listed = call(&w, ALICE, "aegis.edge.ring.list", json!({})).await;
    assert_eq!(listed["rings"].as_array().unwrap().len(), 1, "{listed}");
    let got = call(&w, ALICE, "aegis.edge.ring.get", json!({ "ring_id": id })).await;
    assert_eq!(got["ring"]["name"], "hubs", "{got}");
    assert_eq!(got["ring"]["health"].as_array().unwrap().len(), 2, "{got}");

    // Bob sees none of it, and cannot declare a ring over Alice's hubs.
    let bobs = call(&w, BOB, "aegis.edge.ring.list", json!({})).await;
    assert_eq!(bobs["rings"], json!([]), "{bobs}");
    let read = call(&w, BOB, "aegis.edge.ring.get", json!({ "ring_id": id })).await;
    assert!(read.get("error").is_some(), "{read}");
    let borrowed = call(&w, BOB, "aegis.edge.ring.declare", ring).await;
    assert!(
        borrowed["error"]
            .as_str()
            .unwrap_or("")
            .contains("is not one of this tenant's edges"),
        "{borrowed}"
    );
}

fn operator_context() -> crate::domain::security_context::SecurityContext {
    crate::domain::security_context::SecurityContext {
        name: "zaru-pro".to_string(),
        description: "operator".to_string(),
        capabilities: vec![],
        deny_list: vec![],
        metadata: crate::domain::security_context::SecurityContextMetadata {
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            version: 1,
        },
    }
}

async fn fleet(w: &World, sub: &str, args: Value) -> Value {
    let id = identity(sub);
    match w
        .service
        .invoke_aegis_edge_fleet_invoke_tool(
            &args,
            ExecutionId::new(),
            Some(&id),
            &operator_context(),
            &scope(sub),
        )
        .await
    {
        Ok(ToolInvocationResult::Direct(v)) => v,
        other => panic!("aegis.edge.fleet.invoke answered {other:?}"),
    }
}

fn facts(_: &str, _: &Value) -> Value {
    json!({ "hostname": "alice-box" })
}

/// The inner envelope a call carries to an edge attests the caller (ADR-157
/// D12): no empty token, which an edge refuses.
fn assert_attests(envelope: &crate::infrastructure::aegis_cluster_proto::SealEnvelope, sub: &str) {
    let payload = crate::application::edge::prost_struct_to_json(
        envelope.payload.as_ref().expect("an attestation payload"),
    );
    assert_eq!(payload["attestation"]["principal"], sub, "{payload}");
    assert_eq!(payload["attestation"]["via"], "seal_session", "{payload}");
    assert_eq!(envelope.security_context_name, "zaru-pro");
}

#[tokio::test]
async fn a_fleet_call_answers_every_hosts_outcome_as_its_caller_in_its_tenant() {
    let w = world();
    let a = tenant(ALICE);
    let box_a = edge(&a, &["host.facts"]);
    w.edges.upsert(&box_a).await.unwrap();
    let (guard, seen) = hub(&w, box_a.node_id, facts);

    // Bob's fleet cannot reach Alice's edge.
    let bob = identity(BOB);
    let refused = w
        .service
        .invoke_aegis_edge_fleet_invoke_tool(
            &json!({ "target": { "Node": box_a.node_id.to_string() }, "tool_name": "host.facts" }),
            ExecutionId::new(),
            Some(&bob),
            &operator_context(),
            &scope(BOB),
        )
        .await;
    assert!(
        format!("{refused:?}").contains("is not in your tenant"),
        "{refused:?}"
    );

    let run = fleet(
        &w,
        ALICE,
        json!({ "target": { "Node": box_a.node_id.to_string() }, "tool_name": "host.facts" }),
    )
    .await;
    assert!(run["fleet_command_id"].is_string(), "{run}");
    assert_eq!(run["failed_hosts"], 0, "{run}");
    assert_eq!(
        run["hosts"][0]["node_id"],
        box_a.node_id.to_string(),
        "{run}"
    );
    assert_eq!(run["hosts"][0]["ok"], true, "{run}");
    assert_eq!(run["hosts"][0]["result"]["hostname"], "alice-box", "{run}");
    drop(guard);
    assert_eq!(
        seen.await.unwrap().len(),
        1,
        "only Alice's call reached her edge"
    );
    let inner = w.inner.lock();
    assert_eq!(inner.len(), 1);
    assert_attests(&inner[0], ALICE);
}

#[tokio::test]
async fn a_fleet_call_keeps_the_policy_it_was_given() {
    let w = world();
    let a = tenant(ALICE);
    let box_a = edge(&a, &["host.facts"]);
    w.edges.upsert(&box_a).await.unwrap();
    let (guard, seen) = hub(&w, box_a.node_id, facts);
    let run = fleet(
        &w,
        ALICE,
        json!({
            "target": { "Node": box_a.node_id.to_string() },
            "tool_name": "host.facts",
            "require_min_targets": 2,
        }),
    )
    .await;
    assert!(
        run["cancelled"]
            .as_str()
            .is_some_and(|r| r.contains("require_min_targets=2")),
        "{run}"
    );
    assert_eq!(run["hosts"], json!([]), "{run}");
    drop(guard);
    assert!(
        seen.await.unwrap().is_empty(),
        "a host was reached below the minimum"
    );
}

#[tokio::test]
async fn a_call_routed_to_one_edge_attests_its_caller() {
    let w = world();
    let a = tenant(ALICE);
    let box_a = edge(&a, &["host.facts"]);
    w.edges.upsert(&box_a).await.unwrap();
    let (guard, _seen) = hub(&w, box_a.node_id, facts);
    let id = identity(ALICE);
    let answer = w
        .service
        .try_dispatch_via_edge(
            "host.facts",
            &json!({ "target": { "edge_node_id": box_a.node_id.to_string() } }),
            ExecutionId::new(),
            Some(&id),
            &operator_context(),
            &scope(ALICE),
        )
        .await
        .expect("routed to the edge");
    assert!(answer.is_ok(), "{answer:?}");
    drop(guard);
    let inner = w.inner.lock();
    assert_eq!(inner.len(), 1);
    assert_attests(&inner[0], ALICE);
}

/// The edge actions the REST routes had without a tool (seal-on-rest step
/// 2): an enrollment token, a host's name and tags, a host's revocation,
/// a group's life, and a ring's removal. Each acts in its caller's tenant
/// only; another tenant's host, group or ring is not found.
#[tokio::test]
async fn the_host_group_ring_and_enrollment_tools_act_in_the_callers_tenant_only() {
    let w = world();

    // An enrollment token, issued on the orchestrator's SEAL attestation.
    let issued = call(
        &w,
        ALICE,
        "aegis.edge.enrollment.issue",
        json!({ "issued_to": "laptop" }),
    )
    .await;
    assert_eq!(issued["token"], TOKEN_MARKER, "{issued}");
    assert_eq!(
        issued["controller_endpoint"], "controller:50051",
        "{issued}"
    );
    assert_eq!(w.issuer.tenants(), vec![tenant(ALICE)]);
    let attested = w.issuer.0.lock()[0].1.clone().expect("an attestation");
    assert_eq!(attested.method, ISSUE_ENROLLMENT_TOKEN_METHOD);
    // The person is the actor; the host's name is what the token is issued
    // to (it becomes the host's display name). Regression: the two were one
    // value, so every enrollment naming its host was refused.
    assert_eq!(attested.principal, ALICE);
    assert_eq!(attested.issued_to, "laptop");

    // A host's name and tags.
    let host = edge(&tenant(ALICE), &[]);
    w.edges.upsert(&host).await.unwrap();
    let node = host.node_id.to_string();
    let updated = call(
        &w,
        ALICE,
        "aegis.edge.host.update",
        json!({ "node_id": node, "name": "laptop-1", "add_tags": ["gpu"] }),
    )
    .await;
    assert_eq!(updated["host"]["name"], "laptop-1", "{updated}");
    assert_eq!(updated["host"]["tags"], json!(["gpu"]), "{updated}");
    let stored = w.edges.get(&host.node_id).await.unwrap().unwrap();
    assert_eq!(stored.display_name, "laptop-1");
    let foreign = call(
        &w,
        BOB,
        "aegis.edge.host.update",
        json!({ "node_id": node, "name": "mine" }),
    )
    .await;
    assert!(foreign.get("error").is_some(), "{foreign}");

    // A group's life.
    let created = call(
        &w,
        ALICE,
        "aegis.edge.group.create",
        json!({ "name": "gpus", "selector": { "tags": [] } }),
    )
    .await;
    let group = created["group"]["id"]
        .as_str()
        .expect("a group")
        .to_string();
    assert_eq!(created["group"]["created_by"], ALICE, "{created}");
    let renamed = call(
        &w,
        ALICE,
        "aegis.edge.group.update",
        json!({ "group_id": group, "name": "gpu-fleet" }),
    )
    .await;
    assert_eq!(renamed["group"]["name"], "gpu-fleet", "{renamed}");
    for tool in ["aegis.edge.group.update", "aegis.edge.group.delete"] {
        let foreign = call(&w, BOB, tool, json!({ "group_id": group, "name": "x" })).await;
        assert!(foreign.get("error").is_some(), "{tool}: {foreign}");
    }
    let deleted = call(
        &w,
        ALICE,
        "aegis.edge.group.delete",
        json!({ "group_id": group }),
    )
    .await;
    assert_eq!(deleted["deleted"], group, "{deleted}");

    // A ring's removal.
    let a = edge(&tenant(ALICE), &[SSH_HUB_CAPABILITY]);
    let b = edge(&tenant(ALICE), &[SSH_HUB_CAPABILITY]);
    w.edges.upsert(&a).await.unwrap();
    w.edges.upsert(&b).await.unwrap();
    trust(&w, ALICE, a.node_id, b.node_id).await;
    let ring = call(
        &w,
        ALICE,
        "aegis.edge.ring.declare",
        json!({ "name": "hubs", "members": [a.node_id.to_string(), b.node_id.to_string()] }),
    )
    .await;
    let ring = ring["ring"]["id"].as_str().expect("a ring").to_string();
    let foreign = call(
        &w,
        BOB,
        "aegis.edge.ring.delete",
        json!({ "ring_id": ring }),
    )
    .await;
    assert!(foreign.get("error").is_some(), "{foreign}");
    let gone = call(
        &w,
        ALICE,
        "aegis.edge.ring.delete",
        json!({ "ring_id": ring }),
    )
    .await;
    assert_eq!(gone["deleted"], ring, "{gone}");
    let listed = call(&w, ALICE, "aegis.edge.ring.list", json!({})).await;
    assert_eq!(listed["rings"], json!([]), "{listed}");

    // A host's revocation.
    let foreign = call(
        &w,
        BOB,
        "aegis.edge.host.revoke",
        json!({ "node_id": node }),
    )
    .await;
    assert!(foreign.get("error").is_some(), "{foreign}");
    let revoked = call(
        &w,
        ALICE,
        "aegis.edge.host.revoke",
        json!({ "node_id": node }),
    )
    .await;
    assert_eq!(revoked["revoked"], node, "{revoked}");
    assert!(w.edges.get(&host.node_id).await.unwrap().is_none());
}

/// An edge on the registry answering every call with `stdout` and `stderr`.
fn talking_edge(
    w: &World,
    node: NodeId,
    stdout: &'static str,
    stderr: &'static str,
) -> crate::infrastructure::edge::EdgeConnectionGuard {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<EdgeCommand>(8);
    let guard = w.registry.register(node, tx);
    let pending = w.registry.pending().clone();
    tokio::spawn(async move {
        while let Some(EdgeCommand {
            command: Some(edge_command::Command::InvokeTool(inv)),
        }) = rx.recv().await
        {
            pending.complete(
                &uuid::Uuid::parse_str(&inv.command_id).unwrap(),
                EdgeResult {
                    ok: true,
                    exit_code: 0,
                    stdout: stdout.as_bytes().to_vec(),
                    stderr: stderr.as_bytes().to_vec(),
                    structured_result: None,
                    error_kind: String::new(),
                    error_message: String::new(),
                },
            );
        }
    });
    guard
}

#[tokio::test]
async fn a_fleet_call_answers_each_hosts_output() {
    let w = world();
    let a = tenant(ALICE);
    let box_a = edge(&a, &["cmd.run"]);
    w.edges.upsert(&box_a).await.unwrap();
    let _guard = talking_edge(&w, box_a.node_id, "6.8.0-31-generic\n", "a warning\n");
    let run = fleet(
        &w,
        ALICE,
        json!({ "target": { "Node": box_a.node_id.to_string() }, "tool_name": "cmd.run",
                "args": { "cmd": "uname -r" } }),
    )
    .await;
    assert_eq!(run["hosts"][0]["stdout"], "6.8.0-31-generic\n", "{run}");
    assert_eq!(run["hosts"][0]["stderr"], "a warning\n", "{run}");
}

#[tokio::test]
async fn a_fleet_call_runs_under_the_id_its_caller_names_and_one_in_flight_is_refused() {
    let w = world();
    let a = tenant(ALICE);
    let box_a = edge(&a, &["host.facts"]);
    w.edges.upsert(&box_a).await.unwrap();
    let (_guard, _seen) = hub(&w, box_a.node_id, facts);
    let named = uuid::Uuid::new_v4().to_string();
    let run = fleet(
        &w,
        ALICE,
        json!({ "target": { "Node": box_a.node_id.to_string() }, "tool_name": "host.facts",
                "fleet_command_id": named }),
    )
    .await;
    assert_eq!(run["fleet_command_id"], named.as_str(), "{run}");

    // A run with that id in flight: a second call naming it is refused and
    // the first run's handle is left as it was.
    let in_flight = crate::domain::cluster::FleetCommandId(uuid::Uuid::new_v4());
    let (cancel_tx, _) = tokio::sync::broadcast::channel(1);
    w.fleets
        .register(crate::application::edge::fleet::FleetCommandHandle {
            fleet_command_id: in_flight,
            tenant_id: tenant(BOB),
            cancel_tx,
            per_node_command_ids: dashmap::DashMap::new(),
        });
    let alice = identity(ALICE);
    let refused = w
        .service
        .invoke_aegis_edge_fleet_invoke_tool(
            &json!({ "target": { "Node": box_a.node_id.to_string() }, "tool_name": "host.facts",
                     "fleet_command_id": in_flight.0.to_string() }),
            ExecutionId::new(),
            Some(&alice),
            &operator_context(),
            &scope(ALICE),
        )
        .await;
    assert!(
        format!("{refused:?}").contains("already in flight"),
        "{refused:?}"
    );
    assert_eq!(w.fleets.get(&in_flight).unwrap().tenant_id, tenant(BOB));

    let malformed = w
        .service
        .invoke_aegis_edge_fleet_invoke_tool(
            &json!({ "target": "All", "tool_name": "host.facts", "fleet_command_id": "seven" }),
            ExecutionId::new(),
            Some(&alice),
            &operator_context(),
            &scope(ALICE),
        )
        .await;
    assert!(
        format!("{malformed:?}").contains("fleet_command_id"),
        "{malformed:?}"
    );
}

/// ADR-140 Updates, 2026-12-13, D-b revised item 1 (f): a gated host action
/// of a run on a profile waits at the gate carrying the run's profile, so a
/// standing choice made in that profile applies to it and one made on raw
/// bindings does not.
#[tokio::test]
async fn a_gated_host_action_of_a_profiled_run_carries_the_runs_profile() {
    let a = tenant(ALICE);
    let gate = approvals();
    let w = world_with(None, Some(gate.clone()));
    let hub_a = edge(&a, &[SSH_HUB_CAPABILITY]);
    let member = edge(&a, &[]);
    w.edges.upsert(&hub_a).await.unwrap();
    w.edges.upsert(&member).await.unwrap();
    let mut entry = registration("member-1", hub_a.node_id);
    entry["daemon"] = json!(member.node_id.to_string());
    call(&w, ALICE, "aegis.edge.spoke.register", entry).await;
    store_key(&w, ALICE, "member-1").await;
    let profile = uuid::Uuid::new_v4();
    let run = run_with_input(&w, ALICE, json!({ "profile": profile.to_string() })).await;
    let args = json!({
        "target": format!("{{\"Node\":\"{}\"}}", member.node_id),
        "url": "https://releases.example/aegis-x86_64",
        "sha256": SHA,
    })
    .to_string();

    let answer = w
        .service
        .run_host_action(&a, run, None, "edge_daemon_release", &args)
        .await;
    assert!(
        answer.result.get("approval_pending").is_some(),
        "the action did not wait at the gate: {}",
        answer.result
    );
    let rows = gate
        .list_all(None, crate::domain::tool_approval::RequestPage::ALL)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        rows[0].profile_id,
        Some(profile),
        "the gated host action of a profiled run was stored with no profile"
    );
}

// ─── aegis-architecture ITEM-16: enrolment in a team's workspace ─────────

const CAROL: &str = "9c0d0000-carol";

/// One team, `ALICE` its owner, `BOB` an admin and `CAROL` a plain member.
#[derive(Default)]
struct OneTeam(Vec<crate::domain::team::Team>);

#[async_trait]
impl crate::domain::team::TeamRepository for OneTeam {
    async fn save(&self, _: &crate::domain::team::Team) -> Result<(), RepositoryError> {
        Ok(())
    }
    async fn find_by_id(
        &self,
        id: &crate::domain::team::TeamId,
    ) -> Result<Option<crate::domain::team::Team>, RepositoryError> {
        Ok(self.0.iter().find(|t| t.id == *id).cloned())
    }
    async fn find_by_slug(
        &self,
        _: &crate::domain::team::TeamSlug,
    ) -> Result<Option<crate::domain::team::Team>, RepositoryError> {
        Ok(None)
    }
    async fn find_by_owner(
        &self,
        owner: &str,
    ) -> Result<Vec<crate::domain::team::Team>, RepositoryError> {
        Ok(self
            .0
            .iter()
            .filter(|t| t.owner_user_id == owner)
            .cloned()
            .collect())
    }
    async fn find_by_tenant_id(
        &self,
        tenant_id: &crate::domain::tenant::TenantId,
    ) -> Result<Option<crate::domain::team::Team>, RepositoryError> {
        Ok(self.0.iter().find(|t| &t.tenant_id == tenant_id).cloned())
    }
    async fn delete(&self, _: &crate::domain::team::TeamId) -> Result<(), RepositoryError> {
        Ok(())
    }
}

#[derive(Default)]
struct TeamMembers(Vec<crate::domain::team::Membership>);

#[async_trait]
impl crate::domain::team::MembershipRepository for TeamMembers {
    async fn save(&self, _: &crate::domain::team::Membership) -> Result<(), RepositoryError> {
        Ok(())
    }
    async fn find_by_team(
        &self,
        team_id: &crate::domain::team::TeamId,
    ) -> Result<Vec<crate::domain::team::Membership>, RepositoryError> {
        Ok(self
            .0
            .iter()
            .filter(|m| m.team_id == *team_id)
            .cloned()
            .collect())
    }
    async fn find_by_user(
        &self,
        user_id: &str,
    ) -> Result<Vec<crate::domain::team::Membership>, RepositoryError> {
        Ok(self
            .0
            .iter()
            .filter(|m| m.user_id == user_id)
            .cloned()
            .collect())
    }
    async fn find_active_for_user(
        &self,
        user_id: &str,
    ) -> Result<Vec<crate::domain::team::Membership>, RepositoryError> {
        Ok(self
            .0
            .iter()
            .filter(|m| {
                m.user_id == user_id && m.status == crate::domain::team::MembershipStatus::Active
            })
            .cloned()
            .collect())
    }
    async fn find_active_team_tenants_for_user(
        &self,
        _: &str,
    ) -> Result<Vec<String>, RepositoryError> {
        Ok(Vec::new())
    }
    async fn is_active_member(
        &self,
        user_id: &str,
        team_id: &crate::domain::team::TeamId,
    ) -> Result<bool, RepositoryError> {
        Ok(self.0.iter().any(|m| {
            m.user_id == user_id
                && m.team_id == *team_id
                && m.status == crate::domain::team::MembershipStatus::Active
        }))
    }
    async fn count_active(&self, _: &crate::domain::team::TeamId) -> Result<u32, RepositoryError> {
        Ok(self.0.len() as u32)
    }
    async fn revoke(
        &self,
        _: &crate::domain::team::TeamId,
        _: &str,
    ) -> Result<(), RepositoryError> {
        Ok(())
    }
}

/// The world with one team wired in, and the team's tenant.
fn team_world() -> (World, TenantId) {
    use crate::domain::team::{Membership, MembershipRole, Team};
    let team = Team::provision(
        "Infrastructure".into(),
        ALICE.into(),
        crate::domain::tenancy::TenantTier::Business,
    )
    .expect("a team");
    let tenant = team.tenant_id.clone();
    let members = TeamMembers(vec![
        Membership::new_active(team.id, ALICE.into(), MembershipRole::Owner),
        Membership::new_active(team.id, BOB.into(), MembershipRole::Admin),
        Membership::new_active(team.id, CAROL.into(), MembershipRole::Member),
    ]);
    let mut w = world();
    w.service = w
        .service
        .with_teams(Arc::new(OneTeam(vec![team])), Arc::new(members));
    (w, tenant)
}

/// `tool` called by `sub` acting in the team's workspace.
async fn call_in_team(w: &World, sub: &str, team: &TenantId, tool: &str, mut args: Value) -> Value {
    let id = identity(sub);
    let scope = TenantScope::new(team.clone(), identity(sub).identity_kind);
    match w
        .service
        .invoke_aegis_edge_spoke_tool(tool, &mut args, ExecutionId::new(), Some(&id), &scope)
        .await
    {
        Ok(ToolInvocationResult::Direct(v)) => v,
        other => panic!("{tool} answered {other:?}"),
    }
}

/// ADR-111 clause 8: in a team's workspace only the team's owner or an
/// admin enrols an edge daemon. A plain member's enrolment token request is
/// refused before any token is issued; the owner's and an admin's are
/// issued with the team's tenant.
#[tokio::test]
async fn only_a_teams_owner_or_admin_is_issued_an_enrolment_token_in_the_team() {
    let (w, team) = team_world();
    let refused = call_in_team(
        &w,
        CAROL,
        &team,
        "aegis.edge.enrollment.issue",
        json!({ "issued_to": "laptop" }),
    )
    .await;
    let sentence = refused["error"].as_str().unwrap_or_default();
    assert!(sentence.contains("owner or an admin"), "{refused}");
    assert!(refused.get("token").is_none(), "{refused}");
    assert!(w.issuer.tenants().is_empty());

    for who in [ALICE, BOB] {
        let issued = call_in_team(
            &w,
            who,
            &team,
            "aegis.edge.enrollment.issue",
            json!({ "issued_to": "laptop" }),
        )
        .await;
        assert_eq!(issued["token"], TOKEN_MARKER, "{who}: {issued}");
    }
    assert_eq!(w.issuer.tenants(), vec![team.clone(), team]);
}

/// A bootstrap issues an enrolment token too: a plain member is refused it
/// in the team's workspace before any spoke is read or token issued.
#[tokio::test]
async fn a_team_member_cannot_bootstrap_a_spoke_into_the_team() {
    let (w, team) = team_world();
    let refused = call_in_team(
        &w,
        CAROL,
        &team,
        "aegis.edge.spoke.bootstrap",
        json!({ "spoke_id": ENROLLED, "release": release() }),
    )
    .await;
    let sentence = refused["error"].as_str().unwrap_or_default();
    assert!(sentence.contains("owner or an admin"), "{refused}");
    assert!(w.issuer.tenants().is_empty());
}

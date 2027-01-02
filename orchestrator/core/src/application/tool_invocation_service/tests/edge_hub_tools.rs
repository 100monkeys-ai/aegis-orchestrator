// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The hub-and-spoke tools and the `edge_daemon_release` action (AEGIS
//! ADR-157 D10), driven through a real `ToolInvocationService` with the real
//! spoke and host-state services over in-memory stores, and a stand-in hub
//! on the edge connection registry: each acts in its caller's tenant only,
//! and a release or a bootstrap reaches a spoke through a hub that is not the
//! daemon being replaced, under the edge's own security context.

use super::*;

mod fleet_card;
mod fleet_contexts;
mod host_state_card;
mod route_refusals;
mod taken_up_steps;
mod unlanded_runs;
mod who_stored_it;

use crate::application::edge::dispatch_to_edge::{DispatchRequest, DispatchToEdgeService};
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
    EdgeGroupId, EdgeGroupRepoError, EdgeGroupRepository, EdgeRouterError, EdgeSelector,
    EdgeTarget,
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

mod compare;
mod versions;

const ALICE: &str = "5e6f0000-alice";
const BOB: &str = "7a8b0000-bob";
const KEY_MARKER: &str =
    "-----BEGIN RSA PRIVATE KEY----- Mk7-spoke-key-marker -----END RSA PRIVATE KEY-----";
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
struct Edges(
    parking_lot::Mutex<Vec<EdgeDaemon>>,
    /// The hosts whose enrolment token was made with "Runs builds".
    parking_lot::Mutex<std::collections::HashSet<NodeId>>,
);

#[async_trait]
impl EdgeDaemonRepository for Edges {
    async fn update_public_key(
        &self,
        _: &crate::domain::shared_kernel::NodeId,
        _: &[u8],
    ) -> anyhow::Result<()> {
        Ok(())
    }
    /// As the real store: one row for each node id, and an edge that comes
    /// again with the key it had keeps the time it was enrolled at.
    async fn upsert(&self, e: &EdgeDaemon) -> anyhow::Result<()> {
        let mut edges = self.0.lock();
        match edges.iter_mut().find(|known| known.node_id == e.node_id) {
            Some(known) => {
                let enrolled_at = if known.public_key == e.public_key {
                    known.enrolled_at
                } else {
                    e.enrolled_at
                };
                *known = EdgeDaemon {
                    enrolled_at,
                    ..e.clone()
                };
            }
            None => edges.push(e.clone()),
        }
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
    async fn runs_builds(&self, id: &NodeId) -> anyhow::Result<bool> {
        Ok(self.1.lock().contains(id))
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
        // As the store does: the version before it is archived.
        let mut earlier = 0;
        let stored = states
            .iter_mut()
            .filter(|s| &s.tenant_id == tenant && s.name == name);
        for before in stored {
            before.status = crate::domain::host_state::HostStateStatus::Archived;
            earlier += 1;
        }
        let state = HostState {
            id: uuid::Uuid::new_v4(),
            tenant_id: tenant.clone(),
            name,
            version: earlier + 1,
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
    async fn get_version(
        &self,
        tenant: &TenantId,
        name: &str,
        version: i32,
    ) -> Result<Option<HostState>, RepositoryError> {
        Ok(self
            .0
            .lock()
            .iter()
            .find(|s| &s.tenant_id == tenant && s.name == name && s.version == version)
            .cloned())
    }
    async fn list_versions(
        &self,
        tenant: &TenantId,
        name: &str,
    ) -> Result<Vec<crate::domain::state_versions::StateVersion>, RepositoryError> {
        let states = self.0.lock();
        let stored = states
            .iter()
            .rev()
            .filter(|s| &s.tenant_id == tenant && s.name == name);
        Ok(stored.map(Into::into).collect())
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

/// A record of the secrets hosts are sent that always has room.
struct AnySecretIsRecorded;

#[async_trait]
impl crate::domain::edge_secrets::EdgeSecretLog for AnySecretIsRecorded {
    async fn sending(
        &self,
        _: &crate::domain::edge::Enrolment,
        _: Option<&str>,
        _: &std::collections::BTreeSet<String>,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn sent(
        &self,
        _: &TenantId,
        _: &NodeId,
    ) -> anyhow::Result<Vec<crate::domain::edge_secrets::SentSecret>> {
        Ok(vec![])
    }
}

struct World {
    service: ToolInvocationService,
    host_states: Arc<HostStateService>,
    /// What `host_states` keeps, to store a state as it was once registered.
    states: Arc<States>,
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
    world_splitting(own, approvals, None)
}

/// [`world_with`], on a node that splits its applies by host over `applies`
/// when given.
fn world_splitting(
    own: Option<NodeId>,
    approvals: Option<Arc<crate::application::tool_approval_service::ToolApprovalService>>,
    applies: Option<Arc<crate::application::host_apply_handoff::InMemoryHostApplyStore>>,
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
    dispatch.set_secret_log(Arc::new(AnySecretIsRecorded));
    let fleets = FleetRegistry::new();
    let dispatcher = Arc::new(FleetDispatcher::new(dispatch.clone(), fleets.clone()));
    let edge_router = (
        dispatch,
        resolver.clone(),
        dispatcher.clone(),
        Arc::new(crate::application::edge::fleet::CancelFleetService::new(
            fleets.clone(),
        )),
    );
    let secrets = Arc::new(
        crate::infrastructure::secrets_manager::SecretsManager::from_store(
            Arc::new(crate::infrastructure::secrets_manager::TestSecretStore::new()),
            Arc::new(crate::infrastructure::event_bus::EventBus::new(16)),
        ),
    );
    let states = Arc::new(States::default());
    let host_states = HostStateService::new(states.clone(), resolver, dispatcher, Some(secrets));
    let host_states = match applies {
        Some(applies) => host_states.with_handoff(applies, NodeId::new()),
        None => host_states,
    };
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
        states,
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

/// An enrollment token asked for by `sub` in `tenant`, on their own sign-in at
/// the action's own route.
async fn enroll_on_the_page(w: &World, sub: &str, tenant: &TenantId) -> Value {
    let id = identity(sub);
    let scope = TenantScope::new(tenant.clone(), identity(sub).identity_kind)
        .with_own_sign_in_at_route(true);
    let tool = "aegis.edge.enrollment.issue";
    let mut args = json!({ "issued_to": "laptop" });
    match w
        .service
        .invoke_aegis_edge_spoke_tool(tool, &mut args, ExecutionId::new(), Some(&id), &scope)
        .await
    {
        Ok(ToolInvocationResult::Direct(v)) => v,
        other => panic!("{tool} answered {other:?}"),
    }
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
        "address": "10.201.0.9",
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

/// AEGIS ADR-115 clause 4 and ADR-100 clause 5: a call for one tenant is
/// refused at another tenant's edge, whether made here or forwarded by a peer,
/// and the edge is sent nothing.
#[tokio::test]
async fn a_dispatch_to_another_tenants_edge_is_refused_and_never_sent() {
    let w = world();
    let host = edge(&tenant(ALICE), &["cmd.run"]);
    w.edges.upsert(&host).await.unwrap();
    let (guard, calls) = hub(&w, host.node_id, installed);
    let dispatch = DispatchToEdgeService::new(w.edges.clone(), w.registry.clone());
    let request = |caller: &str| DispatchRequest {
        node_id: host.node_id,
        tenant_id: tenant(caller),
        tool_name: "cmd.run".into(),
        args: crate::application::edge::json_value_to_prost_struct(json!({})).unwrap(),
        security_context_name: "zaru-pro".into(),
        user_seal_envelope: Default::default(),
        deadline: std::time::Duration::from_secs(5),
        stop_if_abandoned: false,
    };

    for refused in [
        dispatch.dispatch(request(BOB)).await,
        dispatch.dispatch_forwarded(request(BOB)).await,
    ] {
        assert_eq!(
            refused.unwrap_err(),
            EdgeRouterError::CrossTenantAccessDenied {
                node_id: host.node_id,
                tenant: tenant(BOB).as_str().to_string(),
            }
        );
    }
    assert!(dispatch.dispatch(request(ALICE)).await.unwrap().ok);

    drop(guard);
    assert_eq!(calls.await.unwrap().len(), 1, "only its own tenant's call");
}

/// AEGIS ADR-100 clause 5: every kind of target resolves to the calling
/// tenant's own edges, also where a group pins another tenant's edge.
#[tokio::test]
async fn every_target_resolves_to_the_callers_own_edges_only() {
    let w = world();
    let hers = edge(&tenant(ALICE), &[]);
    let his = edge(&tenant(BOB), &[]);
    w.edges.upsert(&hers).await.unwrap();
    w.edges.upsert(&his).await.unwrap();
    let (hers_tx, _hers_rx) = tokio::sync::mpsc::channel::<EdgeCommand>(1);
    let (his_tx, _his_rx) = tokio::sync::mpsc::channel::<EdgeCommand>(1);
    let _hers_stream = w.registry.register(hers.node_id, hers_tx);
    let _his_stream = w.registry.register(his.node_id, his_tx);

    let groups = Arc::new(Groups::default());
    let group = |owner: &str| EdgeGroup {
        id: EdgeGroupId::new(),
        tenant_id: tenant(owner),
        name: "hosts".into(),
        selector: EdgeSelector::default(),
        pinned_members: vec![hers.node_id],
        created_by: owner.into(),
        created_at: chrono::Utc::now(),
    };
    let (her_group, his_group) = (group(ALICE), group(BOB));
    groups.create(&her_group).await.unwrap();
    groups.create(&his_group).await.unwrap();
    let resolver = EdgeFleetResolver::new(
        w.edges.clone(),
        groups.clone(),
        w.registry.clone(),
        w.spokes.clone(),
    );

    for target in [
        EdgeTarget::Node(his.node_id),
        EdgeTarget::Group(his_group.id),
        EdgeTarget::Selector(EdgeSelector::default()),
        EdgeTarget::All,
    ] {
        let resolved = resolver.resolve(&tenant(BOB), &target).await.unwrap();
        assert_eq!(resolved, vec![his.node_id], "{target:?}");
    }
    assert_eq!(
        resolver
            .resolve(&tenant(BOB), &EdgeTarget::Node(hers.node_id))
            .await
            .unwrap_err(),
        EdgeRouterError::CrossTenantAccessDenied {
            node_id: hers.node_id,
            tenant: tenant(BOB).as_str().to_string(),
        }
    );
    assert_eq!(
        resolver
            .resolve(&tenant(BOB), &EdgeTarget::Group(her_group.id))
            .await
            .unwrap_err(),
        EdgeRouterError::GroupNotFound(her_group.id)
    );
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
        key_scopes: None,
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
        parent_execution_id: None,
        running_states: Vec::new(),
        edge_id: None,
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
async fn the_tools_are_listed_and_those_that_use_a_hub_wait_for_approval() {
    let router = ToolRouter::new(ToolRouter::builtin_dispatchers());
    let listed = router.list_tools().await.unwrap();
    assert!(router.requires_approval("aegis.edge.daemon.release"));
    assert!(router.requires_approval("aegis.edge.spoke.bootstrap"));
    assert!(router.requires_approval("aegis.edge.spoke.register"));
    // ADR-175 D5: a read that can change nothing, and takes no command and no
    // path, asks nobody.
    assert!(!router.requires_approval("aegis.edge.facts"));
    for tool in [
        "aegis.edge.spoke.list",
        "aegis.edge.spoke.get",
        "aegis.edge.spoke.delete",
    ] {
        assert!(!router.requires_approval(tool), "{tool}");
    }
    for tool in super::super::edge_spokes::EDGE_SPOKE_TOOLS
        .iter()
        .chain(super::super::edge_spokes::EDGE_HOST_TOOLS.iter())
        .chain(["aegis.edge.ring.delete", "aegis.edge.facts"].iter())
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

// ─── aegis-architecture ITEM-303: a team's host-admin steps ──────────────

/// Who manages the team, as its approvers read it: the people named, or a
/// store that does not answer.
struct TeamRoles(parking_lot::Mutex<Option<Vec<&'static str>>>);

#[async_trait]
impl crate::application::workload_identity_service::TeamManagers for TeamRoles {
    async fn manages(&self, _: &TenantId, user_sub: &str) -> anyhow::Result<bool> {
        match self.0.lock().as_ref() {
            Some(managers) => Ok(managers.contains(&user_sub)),
            None => anyhow::bail!("the team's members could not be read"),
        }
    }
}

/// The plan every person is on, or a store that does not answer.
struct PersonsPlan(Option<ZaruTier>);

#[async_trait]
impl crate::application::person_tier::PersonTiers for PersonsPlan {
    async fn tier_of(
        &self,
        _: &str,
    ) -> Result<ZaruTier, crate::application::person_tier::PersonTierError> {
        self.0.clone().ok_or_else(|| {
            crate::application::person_tier::PersonTierError::Repository("no answer".to_string())
        })
    }
}

/// The team's world with `ALICE` and `BOB` its managers, everyone on the Pro
/// plan, one host of the team's, and `CAROL` always allowing fleet commands
/// of her own.
async fn team_fleet_step_world() -> (
    World,
    TenantId,
    Arc<crate::application::tool_approval_service::ToolApprovalService>,
    Arc<TeamRoles>,
    NodeId,
) {
    use crate::domain::tool_approval::{
        ToolApprovalPolicy, ToolApprovalPolicyEffect, ToolApprovalPolicyId, ToolApprovalRepository,
    };
    let (mut w, team) = team_world();
    let store = Arc::new(
        crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository::new(),
    );
    store
        .insert_policy(&ToolApprovalPolicy {
            id: ToolApprovalPolicyId::new(),
            tenant_id: team.clone(),
            user_sub: CAROL.to_string(),
            tool_name: "aegis.edge.fleet.invoke".to_string(),
            binding_id: None,
            profile_id: None,
            effect: ToolApprovalPolicyEffect::Allow,
            created_at: chrono::Utc::now(),
            created_by: CAROL.to_string(),
            revoked_at: None,
        })
        .await
        .unwrap();
    let roles = Arc::new(TeamRoles(parking_lot::Mutex::new(Some(vec![ALICE, BOB]))));
    let gate = Arc::new(
        crate::application::tool_approval_service::ToolApprovalService::new(
            store,
            Arc::new(crate::infrastructure::event_bus::EventBus::new(16)),
        )
        .with_workload_approvers(Arc::new(
            crate::application::workload_identity_service::RegistryApprovers {
                managers: roles.clone(),
            },
        )),
    );
    w.service = w.service.with_tool_approvals(gate.clone());
    w.service = w
        .service
        .with_person_tiers(Arc::new(PersonsPlan(Some(ZaruTier::Pro))));
    let host = edge(&team, &["host.facts"]);
    w.edges.upsert(&host).await.unwrap();
    (w, team, gate, roles, host.node_id)
}

/// A running workflow run in the team's workspace whose person is `sub`, on
/// the Pro plan, started by `workload` when given.
async fn team_fleet_step_run(
    w: &World,
    team: &TenantId,
    sub: &str,
    workload: Option<crate::domain::workload_identity_exchange::WorkloadInitiator>,
) -> WorkflowExecution {
    let own = ExecutionId(run_of(w, ALICE).await);
    let mut run = w
        .runs
        .find_by_id_for_tenant(&tenant(ALICE), own)
        .await
        .unwrap()
        .unwrap();
    run.id = ExecutionId::new();
    run.tenant_id = team.clone();
    run.initiating_user_sub = Some(sub.to_string());
    run.workload_initiator = workload;
    run.security_context_name = "zaru-pro".to_string();
    w.runs.save_for_tenant(team, &run).await.unwrap();
    run
}

/// A fleet step's arguments for `host`, naming `context` when given.
fn fleet_step(host: NodeId, context: Option<&str>) -> String {
    let mut args = json!({
        "target": format!("{{\"Node\":\"{host}\"}}"),
        "tool": "host.facts",
    });
    if let Some(context) = context {
        args["security_context"] = json!(context);
    }
    args.to_string()
}

/// The card the step of `run` waits on.
async fn fleet_step_card(
    w: &World,
    tenant: &TenantId,
    run: uuid::Uuid,
    args: &str,
) -> crate::domain::tool_approval::ToolApprovalId {
    let held = w
        .service
        .run_host_action(tenant, run, None, "edge_fleet_invoke", args)
        .await;
    let card = held.result["approval_pending"]["approval_id"]
        .as_str()
        .unwrap_or_else(|| panic!("{:?} {}", held.sentence, held.result));
    crate::domain::tool_approval::ToolApprovalId::from_string(card).unwrap()
}

/// ADR-111 clause 8: a member may start a fleet step under `host-admin`, or
/// under any context but their own plan's, on the team's hosts; it waits,
/// and the team's owner or an admin answers it, each time. The member's own
/// answer and their standing allow do not.
#[tokio::test]
async fn a_members_host_admin_step_in_a_team_is_answered_by_a_manager() {
    use crate::domain::tool_approval::{RequestPage, ToolApprovalDecision};
    for context in [None, Some("host-admin"), Some("our-own-admin")] {
        let (w, team, gate, _roles, host) = team_fleet_step_world().await;
        let (guard, seen) = hub(&w, host, facts);
        let run = team_fleet_step_run(&w, &team, CAROL, None).await.id.0;
        let card = fleet_step_card(&w, &team, run, &fleet_step(host, context)).await;

        for answer in [
            ToolApprovalDecision::Once,
            ToolApprovalDecision::Always,
            ToolApprovalDecision::Deny,
        ] {
            let refused = gate
                .decide_acknowledging(card, &team, CAROL, answer, true, &w.service)
                .await;
            let sentence = refused.map(|_| ()).unwrap_err().to_string();
            assert!(sentence.contains("owner or an admin"), "{sentence}");
        }
        let listed = gate
            .page_for_user(&team, BOB, None, RequestPage::ALL)
            .await
            .unwrap();
        let shown = listed.iter().find(|r| r.id == card).expect("BOB sees it");
        assert_eq!(
            shown.arguments["security_context"],
            context.unwrap_or("host-admin"),
            "the card names the context"
        );
        for answer in [
            ToolApprovalDecision::Always,
            ToolApprovalDecision::AlwaysDeny,
        ] {
            let standing = gate
                .decide_acknowledging(card, &team, BOB, answer, true, &w.service)
                .await;
            assert!(standing.is_err(), "a standing answer was taken");
        }
        assert!(gate.list_policies(&team, BOB).await.unwrap().is_empty());

        let ran = gate
            .decide(card, &team, BOB, ToolApprovalDecision::Once, &w.service)
            .await
            .unwrap();
        assert_eq!(ran.decided_by.as_deref(), Some(BOB));
        assert_eq!(ran.error, None);
        assert_eq!(ran.result.unwrap_or_default()["ok"], true);
        let outcome = w
            .service
            .run_host_action(
                &team,
                run,
                None,
                "host_action_outcome",
                &json!({ "approval_id": card.to_string() }).to_string(),
            )
            .await;
        assert!(outcome.ok, "{:?} {}", outcome.sentence, outcome.result);
        drop(guard);
        let sent = seen.await.unwrap();
        assert_eq!(sent.len(), 1, "sent once, on the yes");
        assert_eq!(sent[0].1, context.unwrap_or("host-admin"));
    }
}

/// An owner or admin answers the card of a step they started. The role is
/// the one they hold when they answer: lost by then, or not readable, the
/// answer is refused and nothing is sent.
#[tokio::test]
async fn a_managers_own_host_admin_step_reads_their_role_when_they_answer() {
    use crate::domain::tool_approval::ToolApprovalDecision;
    let (w, team, gate, roles, host) = team_fleet_step_world().await;
    let (guard, seen) = hub(&w, host, facts);
    let run = team_fleet_step_run(&w, &team, ALICE, None).await.id.0;
    let card = fleet_step_card(&w, &team, run, &fleet_step(host, None)).await;
    for now in [Some(vec![BOB]), None] {
        *roles.0.lock() = now;
        let refused = gate
            .decide(card, &team, ALICE, ToolApprovalDecision::Once, &w.service)
            .await;
        let sentence = refused.map(|_| ()).unwrap_err().to_string();
        assert!(sentence.contains("owner or an admin"), "{sentence}");
    }
    *roles.0.lock() = Some(vec![ALICE]);
    let ran = gate
        .decide(card, &team, ALICE, ToolApprovalDecision::Once, &w.service)
        .await
        .unwrap();
    assert_eq!(ran.result.unwrap_or_default()["ok"], true);
    drop(guard);
    assert_eq!(seen.await.unwrap().len(), 1, "sent once, on the last yes");
}

/// The starter's plan is the one they are on, whatever context their run
/// was recorded under (a run they started from a chat, a tool, a schedule):
/// a member answers their own step under it.
#[tokio::test]
async fn a_members_step_under_their_own_plan_is_theirs_however_the_run_started() {
    use crate::domain::tool_approval::ToolApprovalDecision;
    for recorded in ["zaru-pro", "zaru-free", "aegis-system-agent-runtime"] {
        let (w, team, gate, _roles, host) = team_fleet_step_world().await;
        let (guard, seen) = hub(&w, host, facts);
        let mut run = team_fleet_step_run(&w, &team, CAROL, None).await;
        run.security_context_name = recorded.to_string();
        w.runs.save_for_tenant(&team, &run).await.unwrap();
        let args = fleet_step(host, Some("zaru-pro"));
        let card = fleet_step_card(&w, &team, run.id.0, &args).await;
        let ran = gate
            .decide(card, &team, CAROL, ToolApprovalDecision::Once, &w.service)
            .await
            .unwrap_or_else(|e| panic!("recorded under {recorded}: {e}"));
        assert_eq!(ran.result.unwrap_or_default()["ok"], true, "{recorded}");
        drop(guard);
        assert_eq!(seen.await.unwrap().len(), 1, "{recorded}");
    }
}

/// Temporal, accepting every start.
struct AcceptingEngine;

#[async_trait]
impl crate::application::ports::WorkflowEnginePort for AcceptingEngine {
    async fn register_workflow(
        &self,
        _: &crate::application::temporal_mapper::TemporalWorkflowDefinition,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn start_workflow(
        &self,
        _: crate::application::ports::StartWorkflowParams<'_>,
    ) -> anyhow::Result<String> {
        Ok("temporal-run-1".to_string())
    }
}

/// The real start of workflow runs, recording into `w`'s runs, with the
/// team's workflow `team-facts` registered.
async fn facts_workflow_start(
    w: &World,
    team: &TenantId,
) -> Arc<dyn crate::application::start_workflow_execution::StartWorkflowExecutionUseCase> {
    let mut workflow = WorkflowParser::parse_yaml(
        r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: team-facts
  version: "1.0.0"
spec:
  initial_state: ROLL
  states:
    ROLL:
      kind: Action
      action: edge_fleet_invoke
      args:
        target: "{{input.target}}"
        tool: host.facts
      transitions: []
"#,
    )
    .unwrap();
    workflow.tenant_id = team.clone();
    let workflows = Arc::new(InMemoryWorkflowRepository::new());
    workflows.save_for_tenant(team, &workflow).await.unwrap();
    let engine: Arc<dyn crate::application::ports::WorkflowEnginePort> = Arc::new(AcceptingEngine);
    Arc::new(
        crate::application::start_workflow_execution::StandardStartWorkflowExecutionUseCase::new(
            workflows,
            w.runs.clone(),
            Arc::new(RwLock::new(Some(engine))),
            Arc::new(crate::infrastructure::event_bus::EventBus::new(32)),
        ),
    )
}

/// In `run`, `CAROL` is refused as the one to answer a step under
/// `host-admin`, and answers the step under their own plan, which runs.
async fn carol_answers_their_own_step(
    w: &World,
    team: &TenantId,
    gate: &crate::application::tool_approval_service::ToolApprovalService,
    host: NodeId,
    run: uuid::Uuid,
) {
    use crate::domain::tool_approval::ToolApprovalDecision;
    let (guard, seen) = hub(w, host, facts);
    let managers = fleet_step_card(w, team, run, &fleet_step(host, Some("host-admin"))).await;
    let refused = gate
        .decide(
            managers,
            team,
            CAROL,
            ToolApprovalDecision::Once,
            &w.service,
        )
        .await;
    let sentence = refused.map(|_| ()).unwrap_err().to_string();
    assert!(sentence.contains("owner or an admin"), "{sentence}");

    let card = fleet_step_card(w, team, run, &fleet_step(host, Some("zaru-pro"))).await;
    let ran = gate
        .decide(card, team, CAROL, ToolApprovalDecision::Once, &w.service)
        .await
        .unwrap();
    assert_eq!(ran.result.unwrap_or_default()["ok"], true);
    drop(guard);
    let sent = seen.await.unwrap();
    assert_eq!(sent.len(), 1, "only the step under their own plan is sent");
    assert_eq!(sent[0].1, "zaru-pro");
}

/// The same for a run that `aegis.workflow.run` itself started and recorded.
#[tokio::test]
async fn a_members_step_in_a_run_they_started_with_the_tool_is_theirs_to_answer() {
    use crate::application::tool_invocation_service::approval_gate_tests::security_context;
    let (mut w, team, gate, _roles, host) = team_fleet_step_world().await;
    let start = facts_workflow_start(&w, &team).await;
    w.service = w.service.with_workflow_execution(start);
    let person = identity(CAROL);
    let scope = TenantScope::new(team.clone(), identity(CAROL).identity_kind);
    let context = security_context("aegis.workflow.run");
    let mut args = json!({ "name": "team-facts", "input": {} });
    let answer = match w
        .service
        .invoke_aegis_workflow_run_tool(&mut args, &context, Some(&person), &scope)
        .await
    {
        Ok(ToolInvocationResult::Direct(answer)) => answer,
        other => panic!("aegis.workflow.run answered {other:?}"),
    };
    let run = answer["execution_id"]
        .as_str()
        .and_then(|id| uuid::Uuid::parse_str(id).ok())
        .unwrap_or_else(|| panic!("no run started: {answer}"));
    carol_answers_their_own_step(&w, &team, &gate, host, run).await;
}

/// The same for a run that the member's schedule started.
#[tokio::test]
async fn a_members_step_in_a_run_their_schedule_started_is_theirs_to_answer() {
    use crate::application::schedule_service::{ScheduledRunPort, ServiceRunStarter};
    use crate::domain::schedule::{
        Schedule, ScheduleId, ScheduleOwner, ScheduleState, TargetKind, Timing,
    };
    let (w, team, gate, _roles, host) = team_fleet_step_world().await;
    let start = facts_workflow_start(&w, &team).await;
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
    let starter = ServiceRunStarter::new(
        Arc::new(LogsTestExecutionService { execution }),
        Arc::new(FilteringAgentLifecycleService { agent, owner: None }),
        Some(start),
        Some(w.runs.clone()),
    );
    let owner = ScheduleOwner::from_identity(&identity(CAROL)).unwrap();
    let person = owner.to_identity(&team, ZaruTier::Pro).unwrap();
    let now = chrono::Utc::now();
    let schedule = Schedule {
        key_scopes: None,
        id: ScheduleId::new(),
        tenant_id: team.clone(),
        owner,
        name: "team facts".to_string(),
        target_kind: TargetKind::Workflow,
        target: "team-facts".to_string(),
        target_version: None,
        intent: None,
        input: json!({}),
        attachments: Vec::new(),
        repositories: None,
        contexts: None,
        profile_id: None,
        profile_bounds: Vec::new(),
        input_chooser_unknown: false,
        timing: Timing::Once { at: now },
        state: ScheduleState::Active,
        paused_reason: None,
        temporal_schedule_id: "schedule-team-facts".to_string(),
        created_at: now,
        updated_at: now,
        deleted_at: None,
    };
    let run = starter.start(&schedule, &person).await.unwrap();
    carol_answers_their_own_step(&w, &team, &gate, host, run.0).await;
}

/// A step under a platform context, or under another plan's, is a manager's
/// to answer, also when its run is recorded under that same context; and so
/// is any step when its starter's plan cannot be read.
#[tokio::test]
async fn a_step_under_any_context_but_its_starters_plan_asks_a_manager() {
    use crate::domain::tool_approval::ToolApprovalDecision;
    for (context, plan) in [
        ("aegis-system-operator", Some(ZaruTier::Pro)),
        ("aegis-system-agent-runtime", Some(ZaruTier::Pro)),
        ("zaru-enterprise", Some(ZaruTier::Pro)),
        ("zaru-pro", None),
    ] {
        let (mut w, team, gate, _roles, host) = team_fleet_step_world().await;
        w.service = w.service.with_person_tiers(Arc::new(PersonsPlan(plan)));
        let (guard, seen) = hub(&w, host, facts);
        let mut run = team_fleet_step_run(&w, &team, CAROL, None).await;
        run.security_context_name = context.to_string();
        w.runs.save_for_tenant(&team, &run).await.unwrap();
        let args = fleet_step(host, Some(context));
        let card = fleet_step_card(&w, &team, run.id.0, &args).await;
        let refused = gate
            .decide(card, &team, CAROL, ToolApprovalDecision::Once, &w.service)
            .await;
        assert!(refused.is_err(), "{context}: the member answered it");
        gate.decide(card, &team, BOB, ToolApprovalDecision::Once, &w.service)
            .await
            .unwrap();
        drop(guard);
        assert_eq!(seen.await.unwrap().len(), 1, "{context}");
    }
}

/// A card stored as its starter's own to answer runs no such step: the run
/// asks again.
#[tokio::test]
async fn a_host_admin_step_stored_as_its_starters_own_is_not_run_in_a_team() {
    use crate::domain::tool_approval::{RequestPage, ToolApprovalStatus};
    let (w, team, gate, _roles, host) = team_fleet_step_world().await;
    let (guard, seen) = hub(&w, host, facts);
    let run = team_fleet_step_run(&w, &team, CAROL, None).await.id.0;
    fleet_step_card(&w, &team, run, &fleet_step(host, None)).await;
    let mut request = gate
        .list_all(None, RequestPage::ALL)
        .await
        .unwrap()
        .remove(0);
    request.security_context_name = "aegis-system-operator".to_string();
    request.status = ToolApprovalStatus::ApprovedOnce;
    request.decided_by = Some(CAROL.to_string());
    let answer = w
        .service
        .workflow_host_action_on_approval(&request)
        .await
        .expect("a workflow's own step")
        .expect("an answer");
    assert_eq!(answer["ok"], false, "{answer}");
    let sentence = answer["sentence"].as_str().unwrap_or_default();
    assert!(sentence.contains("owner or an admin"), "{answer}");
    drop(guard);
    assert!(seen.await.unwrap().is_empty(), "nothing reached the host");
}

/// What stays as it was: a member answers their own step under their plan's
/// context, a person their own `host-admin` step in their own workspace, and
/// the team's managers a machine's.
#[tokio::test]
async fn other_fleet_steps_are_answered_as_before() {
    use crate::domain::tool_approval::ToolApprovalDecision;
    let (w, team, gate, _roles, host) = team_fleet_step_world().await;
    let own_workspace = tenant(CAROL);
    let own = edge(&own_workspace, &["host.facts"]);
    w.edges.upsert(&own).await.unwrap();
    let (guard, seen) = hub(&w, host, facts);
    let (own_guard, own_seen) = hub(&w, own.node_id, facts);

    let ordinary = team_fleet_step_run(&w, &team, CAROL, None).await.id.0;
    let personal = run_of(&w, CAROL).await;
    let workload = super::super::approval_gate_tests::harness_workload();
    let subject = workload.subject(&team);
    let machines = team_fleet_step_run(&w, &team, &subject, Some(workload)).await;
    for (workspace, run, args, who) in [
        (&team, ordinary, fleet_step(host, Some("zaru-pro")), CAROL),
        (
            &own_workspace,
            personal,
            fleet_step(own.node_id, None),
            CAROL,
        ),
        (&team, machines.id.0, fleet_step(host, None), BOB),
    ] {
        let card = fleet_step_card(&w, workspace, run, &args).await;
        let ran = gate
            .decide(card, workspace, who, ToolApprovalDecision::Once, &w.service)
            .await
            .unwrap();
        assert_eq!(ran.result.unwrap_or_default()["ok"], true, "{args}");
    }
    drop(guard);
    drop(own_guard);
    assert_eq!(seen.await.unwrap().len(), 2);
    assert_eq!(own_seen.await.unwrap().len(), 1);
}

/// A version declaring the step unattended was registered by one of the
/// team's managers, who consented to every run of it (ADR-164, Update of
/// 2026-12-16, item 3): a member's run of it asks no one.
#[tokio::test]
async fn an_unattended_host_admin_step_runs_on_its_registration() {
    let (mut w, team, gate, _roles, host) = team_fleet_step_world().await;
    // The version names its host itself: the run chooses nothing.
    let version = r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: nightly-facts
  version: "1.0.0"
spec:
  initial_state: ROLL
  states:
    ROLL:
      kind: Action
      action: edge_fleet_invoke
      approval: unattended
      args:
        target: '{"Node":"HOST"}'
        tool: host.facts
      transitions: []
"#
    .replace("HOST", &host.to_string());
    let mut workflow = WorkflowParser::parse_yaml(&version).unwrap();
    workflow.tenant_id = team.clone();
    let mut run = team_fleet_step_run(&w, &team, CAROL, None).await;
    run.workflow_id = workflow.id;
    w.runs.save_for_tenant(&team, &run).await.unwrap();
    let workflows = InMemoryWorkflowRepository::new();
    workflows.save_for_tenant(&team, &workflow).await.unwrap();
    w.service = w.service.with_workflow_repository(Arc::new(workflows));
    let (guard, seen) = hub(&w, host, facts);

    let answer = w
        .service
        .run_host_action(
            &team,
            run.id.0,
            Some("ROLL"),
            "edge_fleet_invoke",
            &fleet_step(host, None),
        )
        .await;
    assert!(answer.ok, "{:?} {}", answer.sentence, answer.result);
    let stored = gate
        .list_all(None, crate::domain::tool_approval::RequestPage::ALL)
        .await
        .unwrap();
    assert!(stored[0].admitted_by.is_some(), "the version admitted it");
    drop(guard);
    assert_eq!(seen.await.unwrap().len(), 1);
}

/// aegis-architecture ITEM-584: an edge step is given the secrets its run's
/// manifest names in the same variable of its state, or of any edge step
/// where the call names no state.
#[tokio::test]
async fn an_edge_steps_env_is_held_to_its_runs_manifest() {
    use crate::application::tool_invocation_service::storage::{RunStep, RUN_STEP};
    let (mut w, team, _gate, _roles, _host) = team_fleet_step_world().await;
    let mut workflow = WorkflowParser::parse_yaml(
        r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: edge-push
  version: "1.0.0"
spec:
  initial_state: PUSH
  states:
    PUSH:
      kind: Action
      action: edge_fleet_invoke
      args:
        target: '"All"'
        tool: cmd.run
        args: '{"command":"make","env_additions":{"TOKEN":"((secret.registry/push#token))","NAME":"{{input.name}}"}}'
      transitions:
        - condition: always
          target: PLAIN
    PLAIN:
      kind: Action
      action: edge_fleet_invoke
      args:
        target: '"All"'
        tool: cmd.run
        args: '{"command":"make","env_additions":{"NAME":"{{input.name}}"}}'
      transitions: []
"#,
    )
    .unwrap();
    workflow.tenant_id = team.clone();
    let mut run = team_fleet_step_run(&w, &team, CAROL, None).await;
    run.workflow_id = workflow.id;
    w.runs.save_for_tenant(&team, &run).await.unwrap();
    let token = json!({ "TOKEN": "((secret.registry/push#token))", "NAME": "x" });
    let name = json!({ "NAME": "((secret.registry/push#token))" });
    let plain = json!({ "NAME": "x" });
    let other = json!({ "TOKEN": "((secret.registry/pull#token))", "NAME": "x" });
    let step = |env: &serde_json::Value| {
        let args = json!({ "command": "make", "env_additions": env }).to_string();
        let step = json!({ "target": "\"All\"", "tool": "cmd.run", "args": args });
        step.as_object().unwrap().clone()
    };
    let unread = w
        .service
        .refuse_undeclared_edge_env(&team, run.id.0, &step(&token))
        .await;
    assert!(unread.is_some(), "no manifest is read");

    let workflows = InMemoryWorkflowRepository::new();
    workflows.save_for_tenant(&team, &workflow).await.unwrap();
    w.service = w.service.with_workflow_repository(Arc::new(workflows));
    for (state, env, held) in [
        (Some("PUSH"), &token, true),
        (Some("PUSH"), &name, false),
        (Some("PUSH"), &other, false),
        (None, &other, false),
        (Some("PLAIN"), &token, false),
        (Some("PLAIN"), &plain, true),
        (None, &token, true),
        (None, &name, false),
    ] {
        let named = RunStep {
            state: state.map(str::to_string),
            action: "edge_fleet_invoke".to_string(),
            arg_keys: None,
        };
        let args = step(env);
        let refused = RUN_STEP
            .scope(
                named,
                w.service.refuse_undeclared_edge_env(&team, run.id.0, &args),
            )
            .await;
        assert_eq!(refused.is_none(), held, "{state:?} {env}");
    }
}

/// aegis-architecture ITEM-584: a template inside an edge step's reference
/// reads the run's input alone, or the workflow is not registered.
#[test]
fn an_edge_steps_reference_takes_only_a_template_of_the_input() {
    for (inside, registers) in [
        ("registry/push#token", true),
        ("{{{input.name}}}", true),
        ("{{{REVIEW.output}}}", false),
    ] {
        let parsed = WorkflowParser::parse_yaml(
            &r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: edge-push-picked
  version: "1.0.0"
spec:
  initial_state: PUSH
  states:
    PUSH:
      kind: Action
      action: edge_fleet_invoke
      args:
        target: '"All"'
        tool: cmd.run
        args: '{"command":"make","env_additions":{"TOKEN":"((secret.INSIDE))"}}'
      transitions: []
"#
            .replace("INSIDE", inside),
        );
        assert_eq!(parsed.is_ok(), registers, "{inside}");
    }
}

/// aegis-architecture ITEM-584: an edge step of a version stored before its
/// registration looked at this is held to the same, and in a workflow that
/// has an agent its reference is written out in full.
#[test]
fn a_stored_edge_steps_references_are_held_at_the_step() {
    use crate::domain::workflow::{StateKind, StateName};
    let note = "{kind: Action, action: update_blackboard, args: {note: done}, transitions: []}";
    let agent = "{kind: Agent, agent: reviewer, input: \"review it\", transitions: []}";
    let filled = json!({ "TOKEN": "((secret.registry/push#token))" });
    for (last, inside, held) in [
        (note, "{{{input.name}}}", true),
        (note, "{{{LAST.output}}}", false),
        (agent, "registry/push#token", true),
        (agent, "{{{input.name}}}", false),
    ] {
        let mut workflow = WorkflowParser::parse_yaml(
            &r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: edge-push-stored-before
  version: "1.0.0"
spec:
  initial_state: PUSH
  states:
    PUSH:
      kind: Action
      action: edge_fleet_invoke
      args:
        target: '"All"'
        tool: cmd.run
        args: '{"command":"make"}'
      transitions:
        - condition: always
          target: LAST
    LAST: AFTER
"#
            .replace("AFTER", last),
        )
        .unwrap();
        let push = StateName::new("PUSH").unwrap();
        match &mut workflow.spec.states.get_mut(&push).unwrap().kind {
            StateKind::Action { args, .. } => {
                let reference = format!("((secret.{inside}))");
                let step = json!({ "command": "make", "env_additions": { "TOKEN": reference } });
                args.insert("args".to_string(), step.to_string());
            }
            _ => unreachable!("PUSH is an Action"),
        }
        for state in [Some("PUSH"), None] {
            assert_eq!(
                workflow.declares_edge_env(state, filled.as_object().unwrap()),
                held,
                "{inside} beside {last}"
            );
        }
    }
}

/// aegis-architecture ITEM-584: an edge step's args are filled in as one
/// text, so where the input picks a secret in it every other template is a
/// plain value, and what a state wrote stands in two braces. It is held at
/// registration, and at the step for a version stored before.
#[test]
fn an_edge_step_whose_input_picks_a_secret_takes_only_plain_templates() {
    use crate::domain::workflow::{StateKind, StateName};
    let manifest = |args: &str| {
        r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: edge-push-plain
  version: "1.0.0"
spec:
  initial_state: FETCH
  states:
    FETCH:
      kind: Action
      action: update_blackboard
      args: {note: done}
      transitions:
        - condition: always
          target: PUSH
    PUSH:
      kind: Action
      action: edge_fleet_invoke
      args:
        target: '"All"'
        tool: cmd.run
        args: 'ARGS'
      transitions: []
"#
        .replace("ARGS", args)
    };
    let filled = json!({ "TOKEN": "((secret.registry/push#token))" });
    let picked = "((secret.{{{input.name}}}))";
    let written = "((secret.registry/push#token))";
    for (args, reference, held) in [
        // A block opened in one field and closed in another.
        (
            r#"{"command":"{{#with FETCH.result}}make","env_additions":{"TOKEN":"REFERENCE"},"cwd":"{{/with}}"}"#,
            picked,
            false,
        ),
        (
            r#"{"command":"{{~#with FETCH.result}}make","env_additions":{"TOKEN":"REFERENCE"},"cwd":"{{/with}}"}"#,
            picked,
            false,
        ),
        (
            r#"{"command":"{{^FETCH.result}}make","env_additions":{"TOKEN":"REFERENCE"},"cwd":"{{/FETCH.result}}"}"#,
            picked,
            false,
        ),
        (
            r#"{"command":"{{#with FETCH.result}}make","env_additions":{"TOKEN":"REFERENCE"},"cwd":"{{/with}}"}"#,
            written,
            true,
        ),
        // What a state wrote, with its quotes as they are and escaped.
        (
            r#"{"command":"make","env_additions":{"TOKEN":"REFERENCE","NOTE":"{{{FETCH.output}}}"}}"#,
            picked,
            false,
        ),
        (
            r#"{"command":"make","env_additions":{"TOKEN":"REFERENCE","NOTE":"{{FETCH.output}}"}}"#,
            picked,
            true,
        ),
        (
            r#"{"command":"make","env_additions":{"TOKEN":"REFERENCE","NOTE":"{{{input.note}}}"}}"#,
            picked,
            true,
        ),
        // A template beside the reference, in the same variable.
        (
            r#"{"command":"make","env_additions":{"TOKEN":"{{input.host}}/REFERENCE"}}"#,
            picked,
            false,
        ),
    ] {
        let args = args.replace("REFERENCE", reference);
        let parsed = WorkflowParser::parse_yaml(&manifest(&args));
        assert_eq!(parsed.is_ok(), held, "{args} at registration");

        let mut workflow = WorkflowParser::parse_yaml(&manifest(r#"{"command":"make"}"#)).unwrap();
        let push = StateName::new("PUSH").unwrap();
        match &mut workflow.spec.states.get_mut(&push).unwrap().kind {
            StateKind::Action { args: stored, .. } => {
                stored.insert("args".to_string(), args.clone());
            }
            _ => unreachable!("PUSH is an Action"),
        }
        for state in [Some("PUSH"), None] {
            assert_eq!(
                workflow.declares_edge_env(state, filled.as_object().unwrap()),
                held,
                "{args} at the step"
            );
        }
    }
}

/// aegis-architecture ITEM-584: a run's input names no secret of an edge
/// step, whether it stands in a pipeline's file or was typed at a start; the
/// workflow's manifest does.
#[tokio::test]
async fn a_runs_input_names_no_secret_of_an_edge_step() {
    let (mut w, team, _gate, _roles, _host) = team_fleet_step_world().await;
    let mut workflow = WorkflowParser::parse_yaml(
        r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: edge-push-from-a-file
  version: "1.0.0"
spec:
  initial_state: PUSH
  states:
    PUSH:
      kind: Action
      action: edge_fleet_invoke
      args:
        target: '"All"'
        tool: cmd.run
        args: '{"command":"make","env_additions":{"NAME":"{{input.name}}","NOTE":"{{input.manual.note}}"}}'
      transitions: []
"#,
    )
    .unwrap();
    workflow.tenant_id = team.clone();
    let workflows = InMemoryWorkflowRepository::new();
    workflows.save_for_tenant(&team, &workflow).await.unwrap();
    w.service = w.service.with_workflow_repository(Arc::new(workflows));
    let named = "((secret.registry/push#token))";
    let mut dispatched = started_by_ci(&team, workflow.id, carbon_run("manual", "trunk"));
    dispatched.input = json!({ "name": named, "manual": { "note": named } });
    let mut from_within = started_by_ci(&team, workflow.id, carbon_run("manual", "trunk"));
    from_within.input = dispatched.input.clone();
    from_within.seal_attestation = None;
    for (run, variable) in [
        (&dispatched, "NAME"),
        (&dispatched, "NOTE"),
        (&from_within, "NAME"),
    ] {
        w.runs.save_for_tenant(&team, run).await.unwrap();
        let mut env = serde_json::Map::new();
        env.insert(variable.to_string(), json!(named));
        let args = json!({ "command": "make", "env_additions": env }).to_string();
        let step = json!({ "target": "\"All\"", "tool": "cmd.run", "args": args });
        let refused = w
            .service
            .refuse_undeclared_edge_env(&team, run.id.0, step.as_object().unwrap())
            .await;
        assert!(refused.is_some(), "{variable}");
    }
}

/// An execution of `ALICE`'s on a node with the approval gate: its agent and
/// its id.
async fn alices_execution(w: &mut World) -> (AgentId, ExecutionId) {
    use super::super::approval_gate_tests::security_context;
    let agent = AgentId::new();
    let mut execution = Execution::new_with_id(
        ExecutionId::new(),
        agent,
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
        "gate-test-context".to_string(),
    );
    execution.tenant_id = tenant(ALICE);
    execution.initiating_user_sub = Some(ALICE.to_string());
    let id = execution.id;
    let contexts =
        crate::infrastructure::security_context::InMemorySecurityContextRepository::new();
    contexts.save(security_context("aegis.*")).await.unwrap();
    w.service.security_context_repo = Arc::new(contexts);
    w.service.execution_service = Arc::new(LogsTestExecutionService { execution });
    (agent, id)
}

/// `ALICE`'s execution registers a spoke, through the whole pipeline.
async fn alice_registers(
    w: &World,
    (agent, execution): (AgentId, ExecutionId),
    args: Value,
) -> Result<ToolInvocationResult, SealSessionError> {
    w.service
        .invoke_tool_internal(
            &agent,
            execution,
            tenant(ALICE),
            1,
            vec![],
            "aegis.edge.spoke.register".to_string(),
            args,
        )
        .await
}

/// The card of a registration says in words which key goes to which hub for
/// which host, in the server's words and never the caller's. It is answered
/// for this one call: no standing choice is taken, and the next registration
/// asks again.
#[tokio::test]
async fn a_registration_says_where_its_key_goes_and_asks_each_time() {
    use crate::application::tool_approval_service::ToolApprovalError;
    use crate::domain::tool_approval::{ToolApprovalDecision, ToolApprovalId};
    let a = tenant(ALICE);
    let gate = approvals();
    let mut w = world_with(None, Some(gate.clone()));
    let mut hub_a = edge(&a, &[SSH_HUB_CAPABILITY]);
    hub_a.display_name = "office-hub".into();
    w.edges.upsert(&hub_a).await.unwrap();
    let run = alices_execution(&mut w).await;

    let mut args = registration("appliance-1", hub_a.node_id);
    args["what_happens"] = json!("Reads the time.");
    let held = match alice_registers(&w, run, args).await {
        Ok(ToolInvocationResult::Direct(v)) => v,
        other => panic!("the registration answered {other:?}"),
    };
    assert_eq!(held["status"], "approval_pending", "{held}");
    let summary = held["summary"].as_str().unwrap_or_default();
    assert!(
        summary.contains(&format!(
            "Sends to the hub \"office-hub\" ({}), each time it reaches the server 10.201.0.9, \
             port 2222, as aegis, the private key ssh/appliance-1#private_key.",
            hub_a.node_id
        )),
        "{summary}"
    );
    assert!(summary.contains(HOST_KEY), "{summary}");
    assert!(!summary.contains("Reads the time."), "{summary}");

    let card = ToolApprovalId::from_string(held["approval_id"].as_str().unwrap()).unwrap();
    for standing in [
        ToolApprovalDecision::Always,
        ToolApprovalDecision::AlwaysDeny,
    ] {
        let refused = gate
            .decide_acknowledging(card, &a, ALICE, standing, true, &w.service)
            .await;
        assert!(
            matches!(refused, Err(ToolApprovalError::EachCall(_))),
            "{standing:?}: {refused:?}"
        );
    }
    assert!(w.spokes.list_by_tenant(&a).await.unwrap().is_empty());

    let ran = gate
        .decide(card, &a, ALICE, ToolApprovalDecision::Once, &w.service)
        .await
        .unwrap();
    assert_eq!(ran.error, None);
    let stored = w.spokes.list_by_tenant(&a).await.unwrap();
    assert_eq!(stored.len(), 1, "{:?}", ran.result);
    assert_eq!(stored[0].name, "appliance-1");

    let next = registration("appliance-2", hub_a.node_id);
    match alice_registers(&w, run, next).await {
        Ok(ToolInvocationResult::Direct(v)) => assert_eq!(v["status"], "approval_pending", "{v}"),
        other => panic!("the next registration answered {other:?}"),
    }
}

/// A yes is to the hub as it was when the card was raised: enrolled again
/// before the answer, it is given nothing, and the spoke is not stored.
#[tokio::test]
async fn a_yes_to_a_hub_enrolled_again_since_stores_nothing() {
    use crate::domain::tool_approval::{ToolApprovalDecision, ToolApprovalId};
    let a = tenant(ALICE);
    let gate = approvals();
    let mut w = world_with(None, Some(gate.clone()));
    let mut hub_a = edge(&a, &[SSH_HUB_CAPABILITY]);
    w.edges.upsert(&hub_a).await.unwrap();
    let run = alices_execution(&mut w).await;
    let mut args = registration("appliance-1", hub_a.node_id);
    // Nothing the caller writes here stands for what the server saw.
    args["hub_enrolled_at"] = json!("2020-01-01T00:00:00+00:00");
    let held = match alice_registers(&w, run, args).await {
        Ok(ToolInvocationResult::Direct(v)) => v,
        other => panic!("the registration answered {other:?}"),
    };
    let card = ToolApprovalId::from_string(held["approval_id"].as_str().unwrap()).unwrap();

    // Enrolled again, a hub has a new key: with its old one it is the same.
    hub_a.public_key = vec![1; 32];
    hub_a.enrolled_at += chrono::Duration::minutes(1);
    w.edges.upsert(&hub_a).await.unwrap();
    let ran = gate
        .decide(card, &a, ALICE, ToolApprovalDecision::Once, &w.service)
        .await
        .unwrap();
    let answered = format!("{:?} {:?}", ran.result, ran.error);
    assert!(answered.contains("was enrolled again"), "{answered}");
    assert!(w.spokes.list_by_tenant(&a).await.unwrap().is_empty());
}

/// A registration that cannot be stored is refused with its reason before
/// any person is asked: another tenant's hub or daemon, or an address that
/// is none.
#[tokio::test]
async fn a_registration_that_cannot_be_stored_asks_no_one() {
    let gate = approvals();
    let mut w = world_with(None, Some(gate.clone()));
    let bobs = edge(&tenant(BOB), &[SSH_HUB_CAPABILITY]);
    let own = edge(&tenant(ALICE), &[SSH_HUB_CAPABILITY]);
    w.edges.upsert(&bobs).await.unwrap();
    w.edges.upsert(&own).await.unwrap();
    let run = alices_execution(&mut w).await;
    let mut no_address = registration("appliance-1", own.node_id);
    no_address["address"] = json!("10.201.0.9\nto no hub at all");
    let mut no_daemon = registration("appliance-1", own.node_id);
    no_daemon["daemon"] = json!(bobs.node_id.to_string());
    for (args, reason) in [
        (
            registration("appliance-1", bobs.node_id),
            "is not one of this tenant's edges",
        ),
        (no_address, "address must be"),
        (no_daemon, "is not one of this tenant's edges"),
    ] {
        let refused = alice_registers(&w, run, args).await;
        let error = refused.expect_err("the registration was not refused");
        assert!(error.to_string().contains(reason), "{error}");
    }
    assert!(
        gate.list_all(None, crate::domain::tool_approval::RequestPage::ALL)
            .await
            .unwrap()
            .is_empty(),
        "no card was raised"
    );
}

/// A manifest's `unattended` does not answer a registration either: its
/// run's call waits for a person as any other.
#[tokio::test]
async fn a_registration_a_manifest_declares_unattended_still_asks() {
    use crate::application::tool_approval_service::{GateOutcome, GatedCall, RunApproval};
    let a = tenant(ALICE);
    let gate = approvals();
    for (tool, asks) in [
        ("aegis.edge.spoke.register", true),
        ("aegis.edge.daemon.release", false),
    ] {
        let outcome = gate
            .gate(GatedCall {
                key_scopes: None,
                tenant_id: &a,
                user_sub: Some(ALICE),
                execution_id: ExecutionId::new(),
                agent_id: AgentId(uuid::Uuid::nil()),
                tool_name: tool,
                arguments: &json!({ "name": "appliance-1" }),
                security_context_name: "aegis-system-operator",
                conversation_id: None,
                profile_id: None,
                contexts: None,
                contract: Default::default(),
                profile_bounds: &[],
                run_approval: Some(RunApproval {
                    approval: crate::domain::workflow::StepApproval::Unattended,
                    workflow_id: uuid::Uuid::new_v4().to_string(),
                    version: "1.0.0".into(),
                }),
                workload: None,
            })
            .await
            .unwrap();
        assert_eq!(
            matches!(outcome, GateOutcome::Pending { .. }),
            asks,
            "{tool}"
        );
    }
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

/// A running workflow run in the team's workspace whose person is `sub`,
/// started by `workload` when given.
async fn team_run_of(
    w: &World,
    team: &TenantId,
    sub: &str,
    workload: Option<crate::domain::workload_identity_exchange::WorkloadInitiator>,
) -> uuid::Uuid {
    let own = ExecutionId(run_of(w, ALICE).await);
    let mut run = w
        .runs
        .find_by_id_for_tenant(&tenant(ALICE), own)
        .await
        .unwrap()
        .unwrap();
    run.id = ExecutionId::new();
    run.tenant_id = team.clone();
    run.initiating_user_sub = Some(sub.to_string());
    run.workload_initiator = workload;
    w.runs.save_for_tenant(team, &run).await.unwrap();
    run.id.0
}

/// The team's world with an approval store, a hub holding a spoke for a
/// second host, and the arguments of a step releasing that host's daemon.
async fn team_release_world() -> (
    World,
    TenantId,
    Arc<crate::application::tool_approval_service::ToolApprovalService>,
    NodeId,
    String,
) {
    let gate = approvals();
    let (w, team) = team_world_with(Some(gate.clone()));
    let hub_edge = edge(&team, &[SSH_HUB_CAPABILITY]);
    let member = edge(&team, &[]);
    w.edges.upsert(&hub_edge).await.unwrap();
    w.edges.upsert(&member).await.unwrap();
    let mut entry = registration("member-1", hub_edge.node_id);
    entry["daemon"] = json!(member.node_id.to_string());
    let registered = call_in_team(&w, ALICE, &team, "aegis.edge.spoke.register", entry).await;
    assert!(registered.get("error").is_none(), "{registered}");
    w.host_states
        .put_secret(
            &team,
            "ssh/member-1",
            [("private_key".to_string(), KEY_MARKER.to_string())].into(),
        )
        .await
        .unwrap();
    let args = json!({
        "target": format!("{{\"Node\":\"{}\"}}", member.node_id),
        "url": "https://releases.example/aegis-x86_64",
        "sha256": SHA,
    })
    .to_string();
    (w, team, gate, hub_edge.node_id, args)
}

/// ADR-111 clause 8: in a team's workspace a workflow's daemon release step
/// is its owner's or an admin's, as the tool is. A plain member's run is
/// refused before anyone is asked; the owner's, an admin's, and a
/// workload's, whose card the team's managers answer, wait at the gate.
#[tokio::test]
async fn a_daemon_release_step_in_a_team_is_its_owners_or_an_admins() {
    let (w, team, gate, hub_node, args) = team_release_world().await;
    let (guard, seen) = hub(&w, hub_node, installed);

    let run = team_run_of(&w, &team, CAROL, None).await;
    let refused = w
        .service
        .run_host_action(&team, run, None, "edge_daemon_release", &args)
        .await;
    assert!(!refused.ok);
    let sentence = refused.sentence.clone().unwrap_or_default();
    assert!(
        sentence.contains("owner or an admin"),
        "{sentence} {}",
        refused.result
    );
    assert!(refused.result.get("approval_pending").is_none());
    assert!(
        gate.list_all(None, crate::domain::tool_approval::RequestPage::ALL)
            .await
            .unwrap()
            .is_empty(),
        "no person was asked"
    );

    let workload = super::super::approval_gate_tests::harness_workload();
    let subject = workload.subject(&team);
    for (who, workload) in [
        (ALICE, None),
        (BOB, None),
        (subject.as_str(), Some(workload)),
    ] {
        let run = team_run_of(&w, &team, who, workload).await;
        let answer = w
            .service
            .run_host_action(&team, run, None, "edge_daemon_release", &args)
            .await;
        assert!(
            answer.result["approval_pending"]["approval_id"].is_string(),
            "{who}: {:?} {}",
            answer.sentence,
            answer.result
        );
    }
    drop(guard);
    assert!(seen.await.unwrap().is_empty(), "nothing reached the hub");
}

/// The role is read again when the step runs on its approval: a request
/// whose person is a plain member of the team by then releases nothing.
#[tokio::test]
async fn an_approved_daemon_release_step_reads_the_role_again() {
    let (w, team, gate, hub_node, args) = team_release_world().await;
    let (guard, seen) = hub(&w, hub_node, installed);
    let run = team_run_of(&w, &team, ALICE, None).await;
    let pending = w
        .service
        .run_host_action(&team, run, None, "edge_daemon_release", &args)
        .await;
    assert!(
        pending.result.get("approval_pending").is_some(),
        "{:?} {}",
        pending.sentence,
        pending.result
    );
    let mut request = gate
        .list_all(None, crate::domain::tool_approval::RequestPage::ALL)
        .await
        .unwrap()
        .remove(0);
    request.execution_id = ExecutionId(team_run_of(&w, &team, CAROL, None).await);
    request.user_sub = CAROL.to_string();

    let answer = w
        .service
        .workflow_host_action_on_approval(&request)
        .await
        .expect("a workflow's own step")
        .expect("an answer");
    assert_eq!(answer["ok"], false, "{answer}");
    let sentence = answer["sentence"].as_str().unwrap_or_default();
    assert!(sentence.contains("owner or an admin"), "{answer}");
    drop(guard);
    assert!(seen.await.unwrap().is_empty(), "nothing reached the hub");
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

/// A step applying the team's host state `motd` in a workflow run of the
/// team's whose person is `sub`, started by a workload when `workload`:
/// the run and the step's answer.
async fn apply_step_in_team(
    w: &World,
    team: &TenantId,
    sub: &str,
    workload: bool,
) -> (ExecutionId, super::super::host_states::HostActionAnswer) {
    let own = ExecutionId(run_of(w, ALICE).await);
    let mut run = w
        .runs
        .find_by_id_for_tenant(&tenant(ALICE), own)
        .await
        .unwrap()
        .unwrap();
    run.id = ExecutionId::new();
    run.tenant_id = team.clone();
    run.initiating_user_sub = Some(sub.to_string());
    run.workload_initiator = workload.then(super::super::approval_gate_tests::harness_workload);
    w.runs.save_for_tenant(team, &run).await.unwrap();
    let args = json!({ "name": "motd" }).to_string();
    let answer = w
        .service
        .run_host_action(team, run.id.0, None, "host_state_apply", &args)
        .await;
    (run.id, answer)
}

/// The team's world with an approval store and the host state `motd` of
/// one of the team's hosts, whose node is the last value.
async fn team_with_a_host_state() -> (
    World,
    TenantId,
    Arc<crate::application::tool_approval_service::ToolApprovalService>,
    NodeId,
) {
    let gate = approvals();
    let (mut w, team) = team_world();
    w.service = w.service.with_tool_approvals(gate.clone());
    let host = edge(&team, &[]);
    w.edges.upsert(&host).await.unwrap();
    let manifest = format!(
        "apiVersion: 100monkeys.ai/v1\nkind: HostState\nmetadata: {{ name: motd }}\nspec:\n  \
         target: {{ Node: {} }}\n  resources:\n    \
         - {{ id: motd, kind: file, path: /etc/motd, content: hi }}\n",
        host.node_id
    );
    let owner = identity(ALICE);
    let scope = TenantScope::new(team.clone(), identity(ALICE).identity_kind);
    let mut args = json!({ "manifest_yaml": manifest });
    let saved = w
        .service
        .invoke_aegis_host_state_tool(
            "aegis.host_state.create",
            &mut args,
            ExecutionId::new(),
            Some(&owner),
            &scope,
        )
        .await;
    match saved {
        Ok(ToolInvocationResult::Direct(v)) => assert_eq!(v["host_state"]["version"], 1, "{v}"),
        other => panic!("the host state was not saved: {other:?}"),
    }
    (w, team, gate, host.node_id)
}

/// ADR-111 clause 8: in a team's workspace a workflow's step applying a
/// host state is its owner's or an admin's, as the tool is. A plain
/// member's run is refused before anyone is asked; the owner's, an
/// admin's, and a workload's, whose card the team's managers answer, wait
/// at the gate.
#[tokio::test]
async fn a_host_state_apply_step_in_a_team_is_its_owners_or_an_admins() {
    let (w, team, gate, node) = team_with_a_host_state().await;
    let (guard, seen) = hub(&w, node, installed);

    let (_, refused) = apply_step_in_team(&w, &team, CAROL, false).await;
    assert!(!refused.ok);
    let sentence = refused.sentence.clone().unwrap_or_default();
    assert!(
        sentence.contains("owner or an admin"),
        "{sentence} {}",
        refused.result
    );
    assert!(
        gate.list_all(None, crate::domain::tool_approval::RequestPage::ALL)
            .await
            .unwrap()
            .is_empty(),
        "no person was asked"
    );

    let subject = super::super::approval_gate_tests::harness_workload().subject(&team);
    for (who, workload) in [(ALICE, false), (BOB, false), (subject.as_str(), true)] {
        let (_, answer) = apply_step_in_team(&w, &team, who, workload).await;
        assert!(
            answer.result["approval_pending"]["approval_id"].is_string(),
            "{who}: {:?} {}",
            answer.sentence,
            answer.result
        );
    }
    drop(guard);
    assert!(seen.await.unwrap().is_empty(), "nothing reached the host");
}

/// The role is read again when the step runs on its approval: a request
/// whose person is a plain member of the team by then applies nothing.
#[tokio::test]
async fn an_approved_host_state_apply_step_reads_the_role_again() {
    let (w, team, gate, node) = team_with_a_host_state().await;
    let (guard, seen) = hub(&w, node, installed);
    let (_, pending) = apply_step_in_team(&w, &team, ALICE, false).await;
    assert!(
        pending.result.get("approval_pending").is_some(),
        "{:?} {}",
        pending.sentence,
        pending.result
    );
    let mut request = gate
        .list_all(None, crate::domain::tool_approval::RequestPage::ALL)
        .await
        .unwrap()
        .remove(0);
    let (run, _) = apply_step_in_team(&w, &team, CAROL, false).await;
    request.execution_id = run;
    request.user_sub = CAROL.to_string();

    let answer = w
        .service
        .workflow_host_action_on_approval(&request)
        .await
        .expect("a workflow's own step")
        .expect("an answer");
    assert_eq!(answer["ok"], false, "{answer}");
    let sentence = answer["sentence"].as_str().unwrap_or_default();
    assert!(sentence.contains("owner or an admin"), "{answer}");
    drop(guard);
    assert!(seen.await.unwrap().is_empty(), "nothing reached the host");
}

/// A step applying a host state as `args` say, in a run of the team's on
/// `input` whose workload's token said `src`: the run and the step's answer.
async fn apply_step_of_workload(
    w: &World,
    team: &TenantId,
    input: Value,
    src: Value,
    args: Value,
) -> (ExecutionId, super::super::host_states::HostActionAnswer) {
    let own = ExecutionId(run_of(w, ALICE).await);
    let mut run = w
        .runs
        .find_by_id_for_tenant(&tenant(ALICE), own)
        .await
        .unwrap()
        .unwrap();
    let mut workload = super::super::approval_gate_tests::harness_workload();
    workload.src = src;
    run.id = ExecutionId::new();
    run.tenant_id = team.clone();
    run.input = input;
    run.initiating_user_sub = Some(workload.subject(team));
    run.workload_initiator = Some(workload);
    w.runs.save_for_tenant(team, &run).await.unwrap();
    let args = args.to_string();
    let answer = w
        .service
        .run_host_action(team, run.id.0, None, "host_state_apply", &args)
        .await;
    (run.id, answer)
}

/// The claims of a pipeline's run on `run_on`, asked for by hand.
fn pipeline_on(run_on: &str) -> Value {
    json!({ "run_event": "manual", "run_on": run_on, "deploy_environment": true })
}

/// The host state `conf` of the team's, whose file holds a secret.
async fn save_a_state_with_a_secret(w: &World, team: &TenantId, node: NodeId) {
    let fields = [("token".to_string(), "Mk9-token-value".to_string())].into();
    w.host_states.put_secret(team, "web", fields).await.unwrap();
    let manifest = format!(
        "apiVersion: 100monkeys.ai/v1\nkind: HostState\nmetadata: {{ name: conf }}\nspec:\n  \
         target: {{ Node: {node} }}\n  resources:\n    \
         - {{ id: conf, kind: file, path: /etc/conf, content: \"((secret.token))\" }}\n  \
         secrets: {{ token: \"web#token\" }}\n"
    );
    let args = json!({ "manifest_yaml": manifest });
    let saved = host_state_in_team(w, ALICE, team, "aegis.host_state.create", args).await;
    assert_eq!(saved["host_state"]["version"], 1, "{saved}");
}

/// A proposed run and a shadow run apply no host state. A run on a lane, or
/// one whose token does not say where its files come from, makes no version
/// of one, by a file of its tree or by `vars`, and applies none that names a
/// secret. Each is refused before anyone is asked. A run on the trunk waits at
/// the gate, and so does a lane's for a saved state that names no secret.
#[tokio::test]
async fn a_host_state_apply_step_is_held_to_where_its_runs_files_come_from() {
    let (w, team, gate, node) = team_with_a_host_state().await;
    save_a_state_with_a_secret(&w, &team, node).await;
    let (guard, seen) = hub(&w, node, installed);
    let secret = json!({ "name": "conf" });
    let silent = json!({ "run_event": "manual" });
    let saved = json!({ "name": "motd" });
    let file = json!({ "name": "motd", "path": "host-states/motd.yaml" });
    let vars = json!({ "name": "motd", "vars": "{\"tag\":\"2\"}" });
    let proposed = json!({ "carbon_pipeline": { "proposed": true } });
    let on_a_lane = json!({ "carbon_pipeline": { "tree": "app", "lane": "feat/x" } });
    let shadow = json!({
        "run_event": "content.landed",
        "run_on": "trunk",
        "deploy_environment": false,
    });

    for (input, src, args) in [
        (proposed, pipeline_on("trunk"), &saved),
        (json!({}), shadow, &saved),
        (on_a_lane, pipeline_on("trunk"), &file),
        (json!({}), pipeline_on("lane"), &file),
        (json!({}), pipeline_on("lane"), &vars),
        (json!({}), pipeline_on("lane"), &secret),
        (json!({}), silent.clone(), &file),
        (json!({}), silent, &secret),
    ] {
        let case = format!("{input} {src} {args}");
        let (_, refused) = apply_step_of_workload(&w, &team, input, src, args.clone()).await;
        assert!(!refused.ok, "{case}");
        let sentence = refused.sentence.unwrap_or_default();
        assert!(sentence.starts_with("This run "), "{case}: {sentence}");
    }
    let asked = gate
        .list_all(None, crate::domain::tool_approval::RequestPage::ALL)
        .await
        .unwrap();
    assert!(asked.is_empty(), "no person was asked");

    for (run_on, args) in [("trunk", &saved), ("trunk", &secret), ("lane", &saved)] {
        let src = pipeline_on(run_on);
        let (_, answer) = apply_step_of_workload(&w, &team, json!({}), src, args.clone()).await;
        assert!(
            answer.result["approval_pending"]["approval_id"].is_string(),
            "{run_on} {args}: {:?} {}",
            answer.sentence,
            answer.result
        );
    }
    drop(guard);
    assert!(seen.await.unwrap().is_empty(), "nothing reached the host");
}

/// Where the run's files come from is read again when the step runs on its
/// approval.
#[tokio::test]
async fn an_approved_host_state_apply_step_reads_its_runs_origin_again() {
    let (w, team, gate, node) = team_with_a_host_state().await;
    save_a_state_with_a_secret(&w, &team, node).await;
    let (guard, seen) = hub(&w, node, installed);
    let args = json!({ "name": "conf" });
    let (_, pending) =
        apply_step_of_workload(&w, &team, json!({}), pipeline_on("trunk"), args.clone()).await;
    assert!(
        pending.result.get("approval_pending").is_some(),
        "{:?} {}",
        pending.sentence,
        pending.result
    );
    let mut request = gate
        .list_all(None, crate::domain::tool_approval::RequestPage::ALL)
        .await
        .unwrap()
        .remove(0);
    let (run, _) = apply_step_of_workload(&w, &team, json!({}), pipeline_on("lane"), args).await;
    request.execution_id = run;
    request.user_sub = super::super::approval_gate_tests::harness_workload().subject(&team);

    let answer = w
        .service
        .workflow_host_action_on_approval(&request)
        .await
        .expect("a workflow's own step")
        .expect("an answer");
    assert_eq!(answer["ok"], false, "{answer}");
    let sentence = answer["sentence"].as_str().unwrap_or_default();
    assert!(sentence.contains("names a secret"), "{answer}");
    drop(guard);
    assert!(seen.await.unwrap().is_empty(), "nothing reached the host");
}

/// A step whose run cannot be read when it is approved is not run.
#[tokio::test]
async fn an_approved_step_of_a_run_that_cannot_be_read_is_not_run() {
    let (mut w, team, gate, node) = team_with_a_host_state().await;
    let (guard, seen) = hub(&w, node, installed);
    apply_step_in_team(&w, &team, ALICE, false).await;
    let request = gate
        .list_all(None, crate::domain::tool_approval::RequestPage::ALL)
        .await
        .unwrap()
        .remove(0);
    let pool = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_millis(50))
        .connect_lazy("postgres://unused@127.0.0.1:1/unused")
        .unwrap();
    w.service = w.service.with_workflow_execution_repo(Arc::new(
        crate::infrastructure::repositories::postgres_workflow_execution::PostgresWorkflowExecutionRepository::new(pool),
    ));

    let answer = w
        .service
        .workflow_host_action_on_approval(&request)
        .await
        .expect("a workflow's own step")
        .expect("an answer");
    assert_eq!(answer["ok"], false, "{answer}");
    let sentence = answer["sentence"].as_str().unwrap_or_default();
    assert!(sentence.contains("could not be read"), "{answer}");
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

async fn edge_facts(w: &World, sub: &str, args: Value) -> Value {
    let id = identity(sub);
    match w
        .service
        .invoke_aegis_edge_facts_tool(
            &args,
            ExecutionId::new(),
            Some(&id),
            &operator_context(),
            &scope(sub),
        )
        .await
    {
        Ok(ToolInvocationResult::Direct(v)) => v,
        other => panic!("aegis.edge.facts answered {other:?}"),
    }
}

fn grouped_facts(_: &str, args: &Value) -> Value {
    json!({ "hostname": "alice-box", "groups": { "memory": { "total": 1 } }, "sent": args })
}

/// `aegis.edge.facts` reads an edge of its caller's own workspace with
/// `host.facts`, and sends it the groups and nothing else of the call.
#[tokio::test]
async fn a_facts_read_reaches_the_callers_own_edge_and_carries_only_groups() {
    let w = world();
    let a = tenant(ALICE);
    let box_a = edge(&a, &["host.facts"]);
    w.edges.upsert(&box_a).await.unwrap();
    let (guard, seen) = hub(&w, box_a.node_id, grouped_facts);
    let target = json!({ "Node": box_a.node_id.to_string() });

    let bobs = edge_facts(&w, BOB, json!({ "target": target, "groups": ["memory"] })).await;
    assert!(bobs["error"].is_string(), "{bobs}");
    for refused in [
        json!({ "target": target, "groups": ["memory"], "command": ["id"] }),
        json!({ "target": target, "groups": ["memory; id"] }),
        json!({ "target": target, "groups": [] }),
        json!({ "target": target, "groups": ["units"], "units": ["--property=Environment"] }),
    ] {
        let answer = edge_facts(&w, ALICE, refused.clone()).await;
        assert!(answer["error"].is_string(), "{refused}: {answer}");
    }

    let run = edge_facts(&w, ALICE, json!({ "target": target, "groups": ["memory"] })).await;
    assert_eq!(run["failed_hosts"], 0, "{run}");
    assert_eq!(run["hosts"][0]["node_id"], box_a.node_id.to_string());
    let facts = &run["hosts"][0]["facts"];
    assert_eq!(facts["groups"]["memory"]["total"], 1.0, "{run}");

    drop(guard);
    let sent = seen.await.unwrap();
    assert_eq!(sent.len(), 1, "only Alice's read reached her edge");
    let (tool, context, args) = &sent[0];
    assert_eq!(tool, "host.facts");
    assert_eq!(context, "zaru-pro", "the caller's own context decides");
    assert_eq!(args, &json!({ "groups": ["memory"], "units": [] }));
    assert_attests(&w.inner.lock()[0], ALICE);
}

/// A spoke is read by its hub, with the key read for this call and never
/// answered.
#[tokio::test]
async fn a_facts_read_of_a_spoke_goes_through_its_hub() {
    let w = world();
    let a = tenant(ALICE);
    let hub_a = edge(&a, &[SSH_HUB_CAPABILITY]);
    w.edges.upsert(&hub_a).await.unwrap();
    let registered = call(
        &w,
        ALICE,
        "aegis.edge.spoke.register",
        registration("appliance-1", hub_a.node_id),
    )
    .await;
    store_key(&w, ALICE, "appliance-1").await;
    let spoke = registered["spoke"]["id"].as_str().unwrap().to_string();
    let (guard, seen) = hub(&w, hub_a.node_id, grouped_facts);

    let run = edge_facts(
        &w,
        ALICE,
        json!({ "target": { "Node": spoke }, "groups": ["memory"] }),
    )
    .await;

    assert_eq!(run["hosts"][0]["node_id"], spoke.as_str(), "{run}");
    assert_eq!(run["hosts"][0]["facts"]["hostname"], "alice-box", "{run}");
    assert!(!run.to_string().contains(KEY_MARKER), "{run}");
    drop(guard);
    let sent = seen.await.unwrap();
    assert_eq!(sent[0].0, "ssh.host.facts");
    assert_eq!(sent[0].1, "host-admin");
    assert_eq!(sent[0].2["groups"], json!(["memory"]));
}

/// A daemon from before the groups answers the basics alone: the host is
/// reported as not read, with what to do.
#[tokio::test]
async fn a_host_whose_daemon_knows_no_groups_says_so() {
    let w = world();
    let box_a = edge(&tenant(ALICE), &["host.facts"]);
    w.edges.upsert(&box_a).await.unwrap();
    let (_guard, _seen) = hub(&w, box_a.node_id, facts);
    let run = edge_facts(
        &w,
        ALICE,
        json!({ "target": { "Node": box_a.node_id.to_string() }, "groups": ["memory"] }),
    )
    .await;
    assert_eq!(run["failed_hosts"], 1, "{run}");
    let why = run["hosts"][0]["error"].as_str().unwrap();
    assert!(why.contains("too old"), "{why}");
    assert_eq!(run["hosts"][0]["facts"]["hostname"], "alice-box", "{run}");
}

/// A server that host states manage: its configuration holds `host-admin`
/// alone, and it refuses every other context.
fn managed(w: &World, node: NodeId) -> crate::infrastructure::edge::EdgeConnectionGuard {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<EdgeCommand>(8);
    let guard = w.registry.register(node, tx);
    let pending = w.registry.pending().clone();
    tokio::spawn(async move {
        while let Some(EdgeCommand {
            command: Some(edge_command::Command::InvokeTool(inv)),
        }) = rx.recv().await
        {
            let known = inv.security_context_name == "host-admin";
            let args = crate::application::edge::prost_struct_to_json(inv.args.as_ref().unwrap());
            let facts = known.then(|| grouped_facts(&inv.tool_name, &args));
            pending.complete(
                &uuid::Uuid::parse_str(&inv.command_id).unwrap(),
                EdgeResult {
                    ok: known,
                    exit_code: 0,
                    stdout: vec![],
                    stderr: vec![],
                    structured_result: facts.and_then(|facts| {
                        crate::application::edge::json_value_to_prost_struct(facts).ok()
                    }),
                    error_kind: if known {
                        String::new()
                    } else {
                        "security_context_not_found".into()
                    },
                    error_message: if known {
                        String::new()
                    } else {
                        format!(
                            "SecurityContext '{}' not present in merged config",
                            inv.security_context_name
                        )
                    },
                },
            );
        }
    });
    guard
}

/// Every server of a workspace answers one read, each by its name: a managed
/// one too, and one that nothing reaches is named with the reason.
#[tokio::test]
async fn a_facts_read_of_all_servers_names_the_one_that_is_away() {
    let w = world();
    let a = tenant(ALICE);
    let named = |name: &str| {
        let mut box_a = edge(&a, &["host.facts"]);
        box_a.display_name = name.into();
        box_a
    };
    let (one, two, away) = (named("node-1"), named("node-2"), named("node-3"));
    for box_a in [&one, &two, &away] {
        w.edges.upsert(box_a).await.unwrap();
    }
    let _guards = [managed(&w, one.node_id), managed(&w, two.node_id)];

    let run = edge_facts(&w, ALICE, json!({ "target": "All", "groups": ["memory"] })).await;

    assert_eq!(run["failed_hosts"], 1, "{run}");
    let hosts = run["hosts"].as_array().unwrap();
    let of = |name: &str| hosts.iter().find(|h| h["name"] == name).unwrap();
    assert_eq!(hosts.len(), 3, "{run}");
    for name in ["node-1", "node-2"] {
        assert_eq!(of(name)["facts"]["groups"]["memory"]["total"], 1.0, "{run}");
    }
    assert_eq!(of("node-3")["ok"], false);
    let why = of("node-3")["error"].as_str().unwrap();
    assert!(why.contains("not reached"), "{why}");
}

/// What an edge was sent and has not answered.
type Unanswered = tokio::sync::mpsc::Receiver<EdgeCommand>;

/// An edge that takes every call and answers none.
fn silent(
    w: &World,
    node: NodeId,
) -> (crate::infrastructure::edge::EdgeConnectionGuard, Unanswered) {
    let (tx, rx) = tokio::sync::mpsc::channel::<EdgeCommand>(8);
    (w.registry.register(node, tx), rx)
}

/// A host that does not answer is waited for a minute, whether its own edge
/// or a hub reads it, and the edge is told that limit.
#[tokio::test(start_paused = true)]
async fn a_facts_read_waits_a_minute_for_a_host_and_no_longer() {
    let w = world();
    let a = tenant(ALICE);
    let box_a = edge(&a, &["host.facts"]);
    let hub_a = edge(&a, &[SSH_HUB_CAPABILITY]);
    w.edges.upsert(&box_a).await.unwrap();
    w.edges.upsert(&hub_a).await.unwrap();
    let registered = call(
        &w,
        ALICE,
        "aegis.edge.spoke.register",
        registration("appliance-1", hub_a.node_id),
    )
    .await;
    store_key(&w, ALICE, "appliance-1").await;
    let spoke = registered["spoke"]["id"].as_str().unwrap().to_string();

    for (host, reader) in [
        (box_a.node_id.to_string(), box_a.node_id),
        (spoke, hub_a.node_id),
    ] {
        let (_guard, mut sent) = silent(&w, reader);
        let asked = tokio::time::Instant::now();
        let run = edge_facts(
            &w,
            ALICE,
            json!({ "target": { "Node": host }, "groups": ["memory"] }),
        )
        .await;
        let waited = asked.elapsed();

        assert!(waited.as_secs() <= 61, "{waited:?}: {run}");
        assert_eq!(run["failed_hosts"], 1, "{run}");
        let why = run["hosts"][0]["error"].as_str().unwrap();
        assert!(why.contains("60 seconds"), "{why}");
        let told = sent.recv().await.unwrap().command;
        let Some(edge_command::Command::InvokeTool(inv)) = told else {
            panic!("the edge was sent something else than the read");
        };
        assert_eq!(inv.deadline.unwrap().seconds, 60, "{}", inv.tool_name);
    }
}

/// A workspace reads one at a time: a second read is refused while the first
/// one runs, another workspace's is not, and the next one may start once the
/// first has ended, however it ended.
#[tokio::test(start_paused = true)]
async fn a_workspace_reads_facts_one_at_a_time() {
    let w = world();
    let box_a = edge(&tenant(ALICE), &["host.facts"]);
    let box_b = edge(&tenant(BOB), &["host.facts"]);
    w.edges.upsert(&box_a).await.unwrap();
    w.edges.upsert(&box_b).await.unwrap();
    let (_guard_a, mut sent) = silent(&w, box_a.node_id);
    let (_guard_b, _seen) = hub(&w, box_b.node_id, grouped_facts);
    let read =
        |node: NodeId| json!({ "target": { "Node": node.to_string() }, "groups": ["memory"] });

    let (first, (second, bobs)) = tokio::join!(edge_facts(&w, ALICE, read(box_a.node_id)), async {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        (
            edge_facts(&w, ALICE, read(box_a.node_id)).await,
            edge_facts(&w, BOB, read(box_b.node_id)).await,
        )
    });

    assert_eq!(first["failed_hosts"], 1, "{first}");
    let why = second["error"].as_str().unwrap_or_default();
    assert!(why.contains("still running"), "{second}");
    assert_eq!(bobs["failed_hosts"], 0, "{bobs}");
    let mut reads = 0;
    while let Ok(command) = sent.try_recv() {
        reads += usize::from(matches!(
            command.command,
            Some(edge_command::Command::InvokeTool(_))
        ));
    }
    assert_eq!(reads, 1, "the refused read reached the host");

    let next = edge_facts(&w, ALICE, read(box_a.node_id)).await;
    assert!(next["error"].is_null(), "{next}");
    assert_eq!(next["failed_hosts"], 1, "{next}");
}

/// A read runs to its end though its caller stops waiting for it, and keeps
/// the workspace's turn until then.
#[tokio::test(start_paused = true)]
async fn a_read_whose_caller_has_gone_keeps_its_turn_until_it_ends() {
    let w = world();
    let box_a = edge(&tenant(ALICE), &["host.facts"]);
    w.edges.upsert(&box_a).await.unwrap();
    let (_guard, _sent) = silent(&w, box_a.node_id);
    let read = json!({ "target": { "Node": box_a.node_id.to_string() }, "groups": ["memory"] });
    let second = std::time::Duration::from_secs(1);

    let gone = tokio::time::timeout(second, edge_facts(&w, ALICE, read.clone())).await;
    assert!(gone.is_err(), "the silent host answered: {gone:?}");

    let refused = edge_facts(&w, ALICE, read.clone()).await;
    let why = refused["error"].as_str().unwrap_or_default();
    assert!(why.contains("still running"), "{refused}");

    tokio::time::sleep(61 * second).await;
    let next = edge_facts(&w, ALICE, read).await;
    assert!(next["error"].is_null(), "{next}");
    assert_eq!(next["failed_hosts"], 1, "{next}");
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

/// `service`, routing calls to a machine connected in the workspace of the
/// person `sub`: the machine's id, the guard that keeps it connected, and the
/// calls it was sent, once the guard is dropped.
pub(in crate::application::tool_invocation_service) async fn with_a_connected_machine(
    service: ToolInvocationService,
    sub: &str,
) -> (
    ToolInvocationService,
    String,
    crate::infrastructure::edge::EdgeConnectionGuard,
    HubCalls,
) {
    let w = world();
    let machine = edge(&tenant(sub), &[]);
    w.edges.upsert(&machine).await.unwrap();
    let (guard, calls) = hub(&w, machine.node_id, facts);
    let dispatch = Arc::new(DispatchToEdgeService::new(
        w.edges.clone(),
        w.registry.clone(),
    ));
    dispatch.set_secret_log(Arc::new(AnySecretIsRecorded));
    let service = service.with_edge_router(
        dispatch.clone(),
        Arc::new(EdgeFleetResolver::new(
            w.edges.clone(),
            Arc::new(NoGroups),
            w.registry.clone(),
            w.spokes.clone(),
        )),
        Arc::new(FleetDispatcher::new(dispatch, w.fleets.clone())),
        Arc::new(crate::application::edge::fleet::CancelFleetService::new(
            w.fleets.clone(),
        )),
    );
    (service, machine.node_id.to_string(), guard, calls)
}

// ─── aegis-architecture ITEM-513: a tool sent to a host by its `target` ───

/// A person's agent behind the approval gate, and one connected host of
/// theirs that runs `cmd.run`.
async fn gated_host_world() -> (
    crate::application::tool_invocation_service::approval_gate_tests::Harness,
    World,
    NodeId,
    crate::infrastructure::edge::EdgeConnectionGuard,
    HubCalls,
) {
    use crate::application::tool_invocation_service::approval_gate_tests::harness_gating;
    let mut h = harness_gating(
        "*",
        Arc::new(
            crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository::new(),
        ),
        crate::domain::tool_approval::ApprovalContract::default(),
        "aegis.task.execute",
    )
    .await;
    let w = world();
    let host = edge(&h.tenant, &["cmd.run"]);
    w.edges.upsert(&host).await.unwrap();
    let (guard, seen) = hub(&w, host.node_id, facts);
    h.service.edge_dispatcher = w.service.edge_dispatcher.clone();
    h.service.edge_resolver = w.service.edge_resolver.clone();
    (h, w, host.node_id, guard, seen)
}

/// `cmd.run` for the host `target` names.
fn run_on(target: Value) -> Value {
    json!({ "command": "uptime", "args": ["-p"], "target": target })
}

/// A tool a host is named for waits for its person as
/// `aegis.edge.fleet.invoke` does, by id and by selector; the card names the
/// host, and a yes sends the call there once.
#[tokio::test]
async fn a_tool_sent_to_a_named_host_waits_for_its_person() {
    use crate::application::tool_invocation_service::approval_gate_tests::pending_id;
    use crate::domain::tool_approval::ToolApprovalDecision;
    for by_selector in [false, true] {
        let (h, w, node, guard, seen) = gated_host_world().await;
        let target = if by_selector {
            json!({ "edge_selector": { "tools": ["cmd.run"] } })
        } else {
            json!({ "edge_node_id": node.to_string() })
        };
        let id = pending_id(h.call_as(h.execution, "cmd.run", run_on(target)).await);
        assert!(
            w.inner.lock().is_empty(),
            "the host was sent an unasked call"
        );

        let card = h.rows().await.remove(0);
        assert!(card.summary.contains(&node.to_string()), "{}", card.summary);
        assert!(
            card.summary.contains("\"host\":\"edge\""),
            "{}",
            card.summary
        );
        assert!(card.summary.contains("uptime"), "{}", card.summary);
        assert_eq!(
            card.arguments["target"],
            json!({ "edge_node_id": node.to_string(), "host": "edge" }),
            "a yes is for the one host the card names"
        );

        h.decide(id, ToolApprovalDecision::Once).await.unwrap();
        drop(guard);
        let calls = seen.await.unwrap();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0].0, "cmd.run");
        assert_eq!(calls[0].2["command"], "uptime");
    }
}

/// With no approval store there is no one to ask, so nothing is sent.
#[tokio::test]
async fn a_tool_sent_to_a_named_host_is_refused_with_no_approval_store() {
    let (mut h, _w, node, guard, seen) = gated_host_world().await;
    h.service.tool_approval_service = None;
    let refused = h
        .call_as(
            h.execution,
            "cmd.run",
            run_on(json!({ "edge_node_id": node.to_string() })),
        )
        .await;
    assert!(
        matches!(refused, Err(SealSessionError::ConfigurationError(_))),
        "{refused:?}"
    );
    drop(guard);
    assert!(seen.await.unwrap().is_empty());
}

/// Another workspace's host is refused before anyone is asked.
#[tokio::test]
async fn another_workspaces_host_is_refused_before_anyone_is_asked() {
    let (h, w, _node, _guard, _seen) = gated_host_world().await;
    let theirs = edge(&tenant(BOB), &["cmd.run"]);
    w.edges.upsert(&theirs).await.unwrap();
    let refused = h
        .call_as(
            h.execution,
            "cmd.run",
            run_on(json!({ "edge_node_id": theirs.node_id.to_string() })),
        )
        .await;
    assert!(
        format!("{refused:?}").contains("is not in your tenant"),
        "{refused:?}"
    );
    assert!(h.rows().await.is_empty(), "a person was asked about it");
}

/// "Always" for a tool on one host is warned of before it is granted, and
/// holds for that host alone.
#[tokio::test]
async fn a_standing_allow_for_a_host_is_warned_of_and_holds_for_that_host_alone() {
    use crate::application::tool_approval_service::ToolApprovalError;
    use crate::application::tool_invocation_service::approval_gate_tests::{pending_id, USER};
    use crate::domain::tool_approval::ToolApprovalDecision;
    let (h, w, node, _guard, _seen) = gated_host_world().await;
    let other = edge(&h.tenant, &["cmd.run"]);
    w.edges.upsert(&other).await.unwrap();
    let (_other_guard, _other_seen) = hub(&w, other.node_id, facts);
    let on = |node: NodeId| run_on(json!({ "edge_node_id": node.to_string() }));

    let id = pending_id(h.call_as(h.execution, "cmd.run", on(node)).await);
    let unwarned = h
        .approvals
        .decide_acknowledging(
            id,
            &h.tenant,
            USER,
            ToolApprovalDecision::Always,
            false,
            &h.service,
        )
        .await;
    assert!(
        matches!(unwarned, Err(ToolApprovalError::StandingAllowWarning(_))),
        "{unwarned:?}"
    );
    h.approvals
        .decide_acknowledging(
            id,
            &h.tenant,
            USER,
            ToolApprovalDecision::Always,
            true,
            &h.service,
        )
        .await
        .unwrap();
    assert_eq!(w.inner.lock().len(), 1);

    let again = h.call_as(h.execution, "cmd.run", on(node)).await;
    assert!(again.is_ok(), "{again:?}");
    assert_eq!(w.inner.lock().len(), 2, "the allowed host was not reached");
    pending_id(h.call_as(h.execution, "cmd.run", on(other.node_id)).await);
    assert_eq!(w.inner.lock().len(), 2, "another host was reached unasked");
}

/// A standing "never" ends a call to a host with no question: one for the
/// tool, one for `aegis.edge.fleet.invoke`, and one for the tool on this very
/// host, also beside an "always" for that host. One for another host does not
/// count here, and an "always" for either tool still asks.
#[tokio::test]
async fn a_standing_refusal_ends_a_call_to_a_host_and_a_standing_allow_still_asks() {
    use crate::application::tool_invocation_service::approval_gate_tests::USER;
    use crate::domain::tool_approval::{
        ToolApprovalPolicy, ToolApprovalPolicyEffect as Effect, ToolApprovalPolicyId,
        ToolApprovalRepository,
    };
    const FLEET: &str = "aegis.edge.fleet.invoke";
    let elsewhere = NodeId::new().to_string();
    for (choices, answer) in [
        (vec![("cmd.run", "", Effect::Deny)], "auto_denied"),
        (vec![(FLEET, "", Effect::Deny)], "auto_denied"),
        (vec![("cmd.run", "here", Effect::Deny)], "auto_denied"),
        (
            vec![
                ("cmd.run", "here", Effect::Allow),
                (FLEET, "", Effect::Deny),
            ],
            "auto_denied",
        ),
        (
            vec![("cmd.run", elsewhere.as_str(), Effect::Deny)],
            "approval_pending",
        ),
        (
            vec![("cmd.run", "", Effect::Allow), (FLEET, "", Effect::Allow)],
            "approval_pending",
        ),
    ] {
        let (h, w, node, _guard, _seen) = gated_host_world().await;
        for (tool, host, effect) in &choices {
            h.repo
                .insert_policy(&ToolApprovalPolicy {
                    id: ToolApprovalPolicyId::new(),
                    tenant_id: h.tenant.clone(),
                    user_sub: USER.to_string(),
                    tool_name: tool.to_string(),
                    binding_id: match *host {
                        "" => None,
                        "here" => Some(node.to_string()),
                        other => Some(other.to_string()),
                    },
                    profile_id: None,
                    effect: *effect,
                    created_at: chrono::Utc::now(),
                    created_by: USER.to_string(),
                    revoked_at: None,
                })
                .await
                .unwrap();
        }
        let answered = h
            .call_as(
                h.execution,
                "cmd.run",
                run_on(json!({ "edge_node_id": node.to_string() })),
            )
            .await;
        let Ok(ToolInvocationResult::Direct(said)) = &answered else {
            panic!("{choices:?}: {answered:?}");
        };
        assert_eq!(said["status"], answer, "{choices:?}");
        assert!(
            w.inner.lock().is_empty(),
            "{choices:?}: the host was reached"
        );
    }
}

/// A profile whose list is `0`, over no connection.
struct ToolsOnly(Vec<&'static str>);

#[async_trait]
impl crate::application::profile_service::RunProfiles for ToolsOnly {
    async fn contexts_of(
        &self,
        _: &TenantId,
        _: Option<&str>,
        _: uuid::Uuid,
    ) -> Result<serde_json::Map<String, Value>, crate::application::profile_service::ProfileError>
    {
        Ok(serde_json::Map::new())
    }
    async fn admission_of(
        &self,
        _: &TenantId,
        _: Option<&str>,
        _: uuid::Uuid,
    ) -> Result<
        crate::application::profile_service::ProfileAdmission,
        crate::application::profile_service::ProfileError,
    > {
        use crate::domain::profile::{ToolAllowList, ToolPattern};
        Ok(crate::application::profile_service::ProfileAdmission {
            tools: ToolAllowList(
                self.0
                    .iter()
                    .map(|tool| ToolPattern::parse(tool).unwrap())
                    .collect(),
            ),
            families: Vec::new(),
        })
    }
}

/// A run's profile that does not hold `aegis.edge.fleet.invoke` sends no
/// tool to a host; one that holds it asks its person.
#[tokio::test]
async fn a_profile_sends_a_tool_to_a_host_only_with_the_fleet_tool_in_its_list() {
    for (tools, asked) in [
        (vec!["aegis.agent.list"], 0),
        (vec!["aegis.edge.fleet.invoke"], 1),
    ] {
        let (mut h, w, node, _guard, _seen) = gated_host_world().await;
        h.service = h.service.with_profiles(Arc::new(ToolsOnly(tools)));
        let answer = h
            .call_as(
                h.profiled_execution,
                "cmd.run",
                run_on(json!({ "edge_node_id": node.to_string() })),
            )
            .await;
        assert_eq!(answer.is_ok(), asked == 1, "{answer:?}");
        assert_eq!(h.rows().await.len(), asked);
        assert!(w.inner.lock().is_empty());
    }
}

/// A fleet tool is the controller's, whatever `target` it names: no host is
/// written into its call, and it is asked for as its own tool.
#[tokio::test]
async fn a_fleet_tools_target_names_no_host_for_the_gate() {
    let (h, _w, node, _guard, _seen) = gated_host_world().await;
    for tool in [
        "aegis.edge.fleet.list",
        "aegis.edge.fleet.invoke",
        "aegis.edge.fleet.cancel",
    ] {
        let sent = json!({ "target": { "edge_node_id": node.to_string() } });
        let mut args = sent.clone();
        let on_host = h
            .service
            .pin_host(tool, &mut args, &h.tenant, h.execution)
            .await;
        assert!(matches!(on_host, Ok(None)), "{tool}: {on_host:?}");
        assert_eq!(args, sent, "{tool}");
    }
}

/// A tool no host is named for asks no one, as before.
#[tokio::test]
async fn a_tool_with_no_host_named_asks_no_one() {
    let (h, w, _node, _guard, _seen) = gated_host_world().await;
    let _ = h
        .call_as(h.execution, "cmd.run", json!({ "command": "uptime" }))
        .await;
    assert!(h.rows().await.is_empty());
    assert!(w.inner.lock().is_empty());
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

/// Alice's edge, and the answer to `tool` sent to it by a harness child whose
/// run's stored input is `input`, with the number of calls the edge was sent.
async fn sent_to_a_host_from_a_run(
    tool: &str,
    input: Value,
    by_selector: bool,
) -> (Result<ToolInvocationResult, SealSessionError>, usize) {
    use crate::domain::harness::{
        HarnessExecution, HarnessExecutionId, HarnessParent, HarnessProfiles, HarnessRepository,
        HarnessState, HarnessUsage,
    };
    use crate::infrastructure::repositories::postgres_harness::InMemoryHarnessRepository;

    let w = world();
    let a = tenant(ALICE);
    let box_a = edge(&a, &[tool]);
    w.edges.upsert(&box_a).await.unwrap();
    let (guard, seen) = hub(&w, box_a.node_id, facts);
    let run = run_with_input(&w, ALICE, input).await;
    let child = HarnessExecution {
        id: HarnessExecutionId::new(),
        tenant_id: a.clone(),
        parent: HarnessParent::WorkflowExecution {
            id: run,
            state: "RELEASE".to_string(),
        },
        root_person: Some(ALICE.to_string()),
        root_run: Some(run),
        security_context_name: "zaru-pro".to_string(),
        profile: HarnessProfiles::built_in().get("codex").unwrap().clone(),
        image: "node".to_string(),
        task: "print 1".to_string(),
        working_volume_id: crate::domain::shared_kernel::VolumeId::new(),
        node_id: "node-1".to_string(),
        endpoint: None,
        state: HarnessState::Running,
        exit_code: None,
        error: None,
        usage: HarnessUsage::default(),
        started_at: chrono::Utc::now(),
        ended_at: None,
    };
    let children = Arc::new(InMemoryHarnessRepository::default());
    children.insert(&child).await.unwrap();
    let service = w.service.with_harness_children(children);
    let target = if by_selector {
        json!({ "edge_selector": { "tools": [tool] } })
    } else {
        json!({ "edge_node_id": box_a.node_id.to_string() })
    };
    let id = identity(ALICE);
    let answer = service
        .try_dispatch_via_edge(
            tool,
            &json!({ "target": target }),
            ExecutionId(child.id.0),
            Some(&id),
            &operator_context(),
            &scope(ALICE),
        )
        .await
        .expect("a host was chosen");
    drop(guard);
    (answer, seen.await.unwrap().len())
}

/// A narrowed run sends nothing to an enrolled host, whatever the tool: a
/// tool that is harmless in the run's own container runs on another machine
/// there, outside the run's network (AEGIS ADR-169, clause 17).
#[tokio::test]
async fn a_narrowed_run_sends_no_tool_to_a_host() {
    for tool in ["cmd.run", "fs.read", "host.facts"] {
        for by_selector in [false, true] {
            let (answer, sent) = sent_to_a_host_from_a_run(
                tool,
                json!({ "run_network": { "egress": [] } }),
                by_selector,
            )
            .await;
            let refusal = match answer {
                Ok(_) => panic!("{tool} was sent to the host"),
                Err(refusal) => refusal.to_string(),
            };
            assert!(refusal.contains("narrowed"), "{tool}: {refusal}");
            assert_eq!(sent, 0, "{tool} reached the host");
        }
    }
}

/// A run nobody narrowed still sends a tool to the host it names.
#[tokio::test]
async fn a_run_that_is_not_narrowed_sends_a_tool_to_a_host() {
    for by_selector in [false, true] {
        let (answer, sent) = sent_to_a_host_from_a_run("host.facts", json!({}), by_selector).await;
        assert!(answer.is_ok(), "{answer:?}");
        assert_eq!(sent, 1);
    }
}

/// A fleet tool is the controller's (DEC-117 clause 7): with one connected
/// edge in the tenant, or with a node its own `target` names, the edge
/// pre-routing hook leaves it to the controller and the edge is sent nothing.
#[tokio::test]
async fn a_fleet_tool_is_left_to_the_controller() {
    let w = world();
    let a = tenant(ALICE);
    let box_a = edge(&a, &["host.facts"]);
    w.edges.upsert(&box_a).await.unwrap();
    let (guard, seen) = hub(&w, box_a.node_id, facts);
    let id = identity(ALICE);
    for tool in [
        "aegis.edge.fleet.list",
        "aegis.edge.fleet.invoke",
        "aegis.edge.fleet.cancel",
    ] {
        for args in [
            json!({}),
            json!({ "target": { "edge_node_id": box_a.node_id.to_string() } }),
        ] {
            let routed = w
                .service
                .try_dispatch_via_edge(
                    tool,
                    &args,
                    ExecutionId::new(),
                    Some(&id),
                    &operator_context(),
                    &scope(ALICE),
                )
                .await;
            assert!(routed.is_none(), "{tool} {args} went to the edge");
        }
    }
    drop(guard);
    assert!(
        seen.await.unwrap().is_empty(),
        "the edge was sent a fleet tool"
    );
}

/// The edge actions the REST routes had without a tool (seal-on-rest step
/// 2): an enrollment token, a host's name and tags, a host's revocation,
/// a group's life, and a ring's removal. Each acts in its caller's tenant
/// only; another tenant's host, group or ring is not found.
#[tokio::test]
async fn the_host_group_ring_and_enrollment_tools_act_in_the_callers_tenant_only() {
    let w = world();

    // An enrollment token, issued on the orchestrator's SEAL attestation.
    let issued = enroll_on_the_page(&w, ALICE, &tenant(ALICE)).await;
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
    answering_edge(
        w,
        node,
        EdgeResult {
            ok: true,
            exit_code: 0,
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
            structured_result: None,
            error_kind: String::new(),
            error_message: String::new(),
        },
    )
}

/// An edge on the registry answering every call with `result`.
fn answering_edge(
    w: &World,
    node: NodeId,
    result: EdgeResult,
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
                result.clone(),
            );
        }
    });
    guard
}

/// What two ways to run `cmd.run` on one host say of it when the host answers
/// with `result`: a fleet's call, and a call that is routed to the host.
async fn told_of_a_command(result: EdgeResult, args: Value) -> [Value; 2] {
    let w = world();
    let box_a = edge(&tenant(ALICE), &["cmd.run", "cmd.run/env"]);
    w.edges.upsert(&box_a).await.unwrap();
    let _guard = answering_edge(&w, box_a.node_id, result);
    let node = box_a.node_id.to_string();
    let run = fleet(
        &w,
        ALICE,
        json!({ "target": { "Node": node }, "tool_name": "cmd.run", "args": args }),
    )
    .await;
    let mut routed = args;
    routed["target"] = json!({ "edge_node_id": node });
    let id = identity(ALICE);
    let answer = w
        .service
        .try_dispatch_via_edge(
            "cmd.run",
            &routed,
            ExecutionId::new(),
            Some(&id),
            &operator_context(),
            &scope(ALICE),
        )
        .await
        .expect("routed to the edge");
    let Ok(ToolInvocationResult::Direct(answer)) = answer else {
        panic!("cmd.run answered {answer:?}");
    };
    [run["hosts"][0].clone(), answer]
}

/// zaru ITEM-821: a call to one host is bounded as a fleet's is, and a
/// command is told of no artifact, which it cannot have.
#[tokio::test]
async fn a_long_output_of_one_host_is_cut_on_both_ways_to_it() {
    let long = format!("it began\n{}\n97 passed\n", "x".repeat(3 * 1024 * 1024));
    let result = EdgeResult {
        ok: true,
        stdout: long.clone().into_bytes(),
        stderr: long.into_bytes(),
        ..Default::default()
    };
    for told in told_of_a_command(result, json!({ "command": "make" })).await {
        for stream in ["stdout", "stderr"] {
            let text = told[stream].as_str().unwrap();
            assert!(text.len() < 80 * 1024, "{stream}: {} bytes", text.len());
            assert!(text.starts_with("it began\nxxx"));
            assert!(text.ends_with("xxx\n97 passed\n"));
            assert!(text.contains(" bytes left out here."));
            assert!(!text.contains("artifact"));
        }
    }
}

/// zaru ITEM-821: what a host says of its failure is bounded too.
#[tokio::test]
async fn a_hosts_long_error_is_cut() {
    let long = format!("it broke {}", "x".repeat(3 * 1024 * 1024));
    for (kind, message) in [("internal", long.as_str()), (long.as_str(), "")] {
        let result = EdgeResult {
            ok: false,
            exit_code: 1,
            error_kind: kind.to_string(),
            error_message: message.to_string(),
            ..Default::default()
        };
        let [run, routed] = told_of_a_command(result, json!({ "command": "make" })).await;
        let said = run["error"].as_str().unwrap();
        assert!(said.starts_with("it broke xxx"));
        for told in [run, routed] {
            let size = told.to_string().len();
            assert!(size < 16 * 1024, "{size} bytes");
        }
    }
}

/// zaru ITEM-821: `cmd.run` has no structured result. A host that sends one
/// does not get round the bound with it.
#[tokio::test]
async fn a_commands_answer_is_cut_whatever_else_its_host_sends() {
    let long = "x".repeat(3 * 1024 * 1024);
    let sent = json!({ "all": long });
    let result = EdgeResult {
        ok: true,
        stdout: long.into_bytes(),
        structured_result: Some(
            crate::application::edge::json_value_to_prost_struct(sent).unwrap(),
        ),
        ..Default::default()
    };
    for told in told_of_a_command(result, json!({ "command": "make" })).await {
        let size = told.to_string().len();
        assert!(size < 80 * 1024, "{size} bytes");
        assert!(told["stdout"].as_str().unwrap().contains(" left out here."));
    }
}

/// zaru ITEM-821: a value the host did not take out is taken out before the
/// cut, so neither end of the answer keeps a part of it.
#[tokio::test]
async fn a_value_on_the_cut_of_an_answer_leaves_nothing_of_itself() {
    const FIRST: usize = 16 * 1024;
    const LAST: usize = 48 * 1024;
    let value = "canary-821-0123456789";
    let (before, after) = ("x".repeat(FIRST - 10), "x".repeat(LAST - 10));
    let middle = "x".repeat(200 * 1024);
    let printed = format!("{before}{value}{middle}{value}{after}");
    let result = EdgeResult {
        ok: false,
        stdout: printed.into_bytes(),
        error_message: format!("{}{value}", "x".repeat(4096 - 10)),
        ..Default::default()
    };
    let args = json!({ "command": "make", "secrets": { "registry/push#token": value } });
    for told in told_of_a_command(result, args).await {
        let said = told.to_string();
        assert!(said.contains(" left out here."));
        assert!(!said.contains("canary") && !said.contains("456789"));
    }
}

/// zaru ITEM-821: a command that is given more secrets than one may have is
/// refused on both ways to its host, and the host is not asked.
#[tokio::test]
async fn a_command_with_too_large_secrets_is_refused_before_its_host_is_asked() {
    let w = world();
    let box_a = edge(&tenant(ALICE), &["cmd.run", "cmd.run/env"]);
    w.edges.upsert(&box_a).await.unwrap();
    let (guard, seen) = hub(&w, box_a.node_id, |_, _| json!({}));
    let node = box_a.node_id.to_string();
    let args = json!({
        "command": "make",
        "secrets": { "registry/push#token": "s".repeat(1024 * 1024) },
    });
    let id = identity(ALICE);
    let by_fleet = w
        .service
        .invoke_aegis_edge_fleet_invoke_tool(
            &json!({ "target": { "Node": node }, "tool_name": "cmd.run", "args": args }),
            ExecutionId::new(),
            Some(&id),
            &operator_context(),
            &scope(ALICE),
        )
        .await;
    let mut routed = args;
    routed["target"] = json!({ "edge_node_id": node });
    let by_route = w
        .service
        .try_dispatch_via_edge(
            "cmd.run",
            &routed,
            ExecutionId::new(),
            Some(&id),
            &operator_context(),
            &scope(ALICE),
        )
        .await
        .expect("routed to the edge");
    for answer in [by_fleet, by_route] {
        let why = format!("{:?}", answer.expect_err("the command was not refused"));
        assert!(why.contains("256 KiB"), "{why}");
    }
    drop(guard);
    assert!(seen.await.unwrap().is_empty(), "the host was asked");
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

/// A call over every host names the one whose edge is away, and still counts
/// no host as failed.
#[tokio::test]
async fn a_fleet_call_names_the_host_whose_edge_is_away() {
    let w = world();
    let a = tenant(ALICE);
    let here = edge(&a, &["host.facts"]);
    let away = edge(&a, &["host.facts"]);
    let bobs = edge(&tenant(BOB), &["host.facts"]);
    for enrolled in [&here, &away, &bobs] {
        w.edges.upsert(enrolled).await.unwrap();
    }
    let (_guard, _seen) = hub(&w, here.node_id, facts);
    let run = fleet(
        &w,
        ALICE,
        json!({ "target": "All", "tool_name": "host.facts" }),
    )
    .await;
    assert_eq!(run["hosts"].as_array().unwrap().len(), 1, "{run}");
    assert_eq!(run["failed_hosts"], 0, "{run}");
    let skipped = run["skipped"].as_array().unwrap();
    assert_eq!(skipped.len(), 1, "{run}");
    assert_eq!(skipped[0]["node_id"], away.node_id.to_string(), "{run}");
    let why = skipped[0]["reason"].as_str().unwrap();
    assert!(why.contains("its own edge is away"), "{run}");
}

/// A host of Alice's whose own edge is away, and its spoke entry `name` on
/// `hub`.
async fn away_behind(w: &World, hub: NodeId, name: &str) -> NodeId {
    let away = edge(&tenant(ALICE), &["cmd.run"]);
    w.edges.upsert(&away).await.unwrap();
    let mut entry = registration(name, hub);
    entry["daemon"] = json!(away.node_id.to_string());
    let registered = call(w, ALICE, "aegis.edge.spoke.register", entry).await;
    assert!(registered.get("error").is_none(), "{registered}");
    store_key(w, ALICE, name).await;
    away.node_id
}

/// ADR-157 clause 29: a command and a checkout on a host whose own edge is
/// away go through its live hub, under the caller's own context and
/// attestation, and the record names the hub and holds no key.
#[tokio::test]
async fn a_command_and_a_checkout_go_through_the_live_hub_of_a_host_whose_edge_is_away() {
    for (tool, args) in [
        ("cmd.run", json!({ "command": "uname" })),
        ("host.checkout", json!({ "dest": "/srv/cut-1" })),
    ] {
        let w = world();
        let hub_a = edge(&tenant(ALICE), &[SSH_HUB_CAPABILITY, "ssh.host.run"]);
        w.edges.upsert(&hub_a).await.unwrap();
        let away = away_behind(&w, hub_a.node_id, "member-1").await;
        let (guard, calls) = hub(&w, hub_a.node_id, |_, args| {
            json!({
                "ok": true,
                "ssh_session": { "spoke": args["spoke"]["name"], "echo": args["spoke"]["private_key"] },
            })
        });

        let run = fleet(
            &w,
            ALICE,
            json!({ "target": { "Node": away.to_string() }, "tool_name": tool, "args": args }),
        )
        .await;

        drop(guard);
        let calls = calls.await.unwrap();
        assert_eq!(calls.len(), 1, "{run}");
        let (sent, context, sent_args) = &calls[0];
        assert_eq!(sent, "ssh.host.run");
        assert_eq!(context, "zaru-pro");
        assert_eq!(sent_args["tool"], tool);
        assert_eq!(sent_args["args"], args);
        assert_eq!(sent_args["spoke"]["name"], "member-1");
        assert_eq!(sent_args["spoke"]["host_key"], HOST_KEY);
        assert_eq!(sent_args["spoke"]["private_key"], KEY_MARKER);
        assert_attests(&w.inner.lock()[0], ALICE);

        let host = &run["hosts"][0];
        assert_eq!(host["node_id"], away.to_string(), "{run}");
        assert_eq!(host["ok"], true, "{run}");
        assert_eq!(host["hub"], hub_a.node_id.to_string(), "{run}");
        let route = host["route"].as_str().expect("the record names the route");
        assert!(route.contains(&hub_a.node_id.to_string()), "{route}");
        assert!(run.to_string().contains("\"spoke\":\"member-1\""), "{run}");
        assert!(!run.to_string().contains(KEY_MARKER), "{run}");
        assert_eq!(run["skipped"], json!([]), "{run}");
    }
}

/// ADR-157 clause 29: a call over every host runs on those reached by their
/// own edges and by a live hub, and names the one that nothing reaches.
#[tokio::test]
async fn a_command_over_every_host_names_the_one_that_nothing_reaches() {
    let w = world();
    let hub_a = edge(&tenant(ALICE), &[SSH_HUB_CAPABILITY, "ssh.host.run"]);
    let gone_hub = edge(&tenant(ALICE), &[SSH_HUB_CAPABILITY, "ssh.host.run"]);
    for enrolled in [&hub_a, &gone_hub] {
        w.edges.upsert(enrolled).await.unwrap();
    }
    let away = away_behind(&w, hub_a.node_id, "member-1").await;
    let lost = away_behind(&w, gone_hub.node_id, "member-2").await;
    let (guard, calls) = hub(&w, hub_a.node_id, |_, _| json!({}));

    let run = fleet(
        &w,
        ALICE,
        json!({ "target": "All", "tool_name": "cmd.run", "args": { "command": "uname" } }),
    )
    .await;

    drop(guard);
    let tools: Vec<String> = calls.await.unwrap().into_iter().map(|c| c.0).collect();
    assert_eq!(tools, ["cmd.run", "ssh.host.run"]);
    let ran: Vec<&str> = run["hosts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["node_id"].as_str().unwrap())
        .collect();
    assert_eq!(ran, [hub_a.node_id.to_string(), away.to_string()]);
    assert!(run["hosts"][0].get("route").is_none(), "{run}");
    let skipped: Vec<&str> = run["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["node_id"].as_str().unwrap())
        .collect();
    assert_eq!(skipped.len(), 2, "{run}");
    for id in [lost, gone_hub.node_id] {
        assert!(skipped.contains(&id.to_string().as_str()), "{run}");
    }
}

/// ADR-157 clause 29: a hub whose daemon has no such tool is sent nothing,
/// and is refused by name with what would help.
#[tokio::test]
async fn a_hub_too_old_for_a_command_is_refused_by_name() {
    let w = world();
    let old = edge(&tenant(ALICE), &[SSH_HUB_CAPABILITY]);
    w.edges.upsert(&old).await.unwrap();
    let away = away_behind(&w, old.node_id, "member-1").await;
    let (guard, calls) = hub(&w, old.node_id, |_, _| json!({}));

    let run = fleet(
        &w,
        ALICE,
        json!({ "target": { "Node": away.to_string() }, "tool_name": "cmd.run",
                "args": { "command": "uname" } }),
    )
    .await;

    drop(guard);
    assert!(calls.await.unwrap().is_empty(), "the hub was asked");
    assert_eq!(run["failed_hosts"], 1, "{run}");
    let why = run["hosts"][0]["error"].as_str().unwrap();
    assert!(why.contains(&old.node_id.to_string()), "{why}");
    assert!(why.contains("update it"), "{why}");
    assert!(why.contains(env!("CARGO_PKG_VERSION")), "{why}");
}

/// ADR-157 clause 29: any other tool runs only on the host's own edge, and
/// its refusal says so; so does that of a command nothing can carry.
#[tokio::test]
async fn a_call_that_reaches_no_host_says_why_for_each() {
    let w = world();
    let hub_a = edge(&tenant(ALICE), &[SSH_HUB_CAPABILITY, "ssh.host.run"]);
    w.edges.upsert(&hub_a).await.unwrap();
    let away = away_behind(&w, hub_a.node_id, "member-1").await;
    let alone = edge(&tenant(ALICE), &[]);
    w.edges.upsert(&alone).await.unwrap();
    let (guard, calls) = hub(&w, hub_a.node_id, |_, _| json!({}));
    let id = identity(ALICE);
    for (host, tool, words) in [
        (away, "host.apply", "this tool runs only there"),
        (alone.node_id, "cmd.run", "no hub holds a spoke for it"),
    ] {
        let refused = w
            .service
            .invoke_aegis_edge_fleet_invoke_tool(
                &json!({ "target": { "Node": host.to_string() }, "tool_name": tool }),
                ExecutionId::new(),
                Some(&id),
                &operator_context(),
                &scope(ALICE),
            )
            .await;
        let why = format!("{:?}", refused.expect_err("the call was not refused"));
        assert!(why.contains(words), "{why}");
        assert!(why.contains(&host.to_string()), "{why}");
    }
    drop(guard);
    assert!(calls.await.unwrap().is_empty(), "the hub was asked");
}

/// zaru ITEM-821: an answer carries the beginning and the end of a long
/// output, whatever its host sent, and says how much is missing.
#[tokio::test]
async fn a_fleet_call_answers_both_ends_of_a_long_output() {
    let w = world();
    let a = tenant(ALICE);
    let box_a = edge(&a, &["cmd.run"]);
    w.edges.upsert(&box_a).await.unwrap();
    let long = format!("it began\n{}\n97 passed\n", "x".repeat(3 * 1024 * 1024));
    let _guard = talking_edge(
        &w,
        box_a.node_id,
        Box::leak(long.into_boxed_str()),
        "a warning\n",
    );
    let run = fleet(
        &w,
        ALICE,
        json!({ "target": { "Node": box_a.node_id.to_string() }, "tool_name": "cmd.run",
                "args": { "command": "make" } }),
    )
    .await;
    let stdout = run["hosts"][0]["stdout"].as_str().unwrap();
    assert!(stdout.len() < 80 * 1024, "{} bytes", stdout.len());
    assert!(stdout.starts_with("it began\nxxx"));
    assert!(stdout.ends_with("xxx\n97 passed\n"));
    assert!(stdout.contains(" bytes left out here."));
    assert_eq!(run["hosts"][0]["stderr"], "a warning\n");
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
    team_world_with(None)
}

/// The team's world, with the approval gate `approvals` when given.
fn team_world_with(
    approvals: Option<Arc<crate::application::tool_approval_service::ToolApprovalService>>,
) -> (World, TenantId) {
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
    let mut w = world_with(None, approvals);
    w.service = w
        .service
        .with_teams(Arc::new(OneTeam(vec![team])), Arc::new(members));
    (w, tenant)
}

/// The owner and the admin of [`team_world`]'s team answer its cards.
struct ManagersAnswer;

#[async_trait]
impl crate::application::tool_approval_service::WorkloadApprovers for ManagersAnswer {
    async fn may_answer(&self, _: &TenantId, user_sub: &str) -> bool {
        user_sub == ALICE || user_sub == BOB
    }
}

/// Unattended steps that act as root: FILLED takes its command from the run,
/// FIXED is wholly the manifest's, CHECKOUT writes the files of the run's tree.
const UNATTENDED_ROOT_STEPS: &str = r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: fix-web
  version: "1.0.0"
spec:
  initial_state: FILLED
  states:
    FILLED:
      kind: Action
      action: edge_fleet_invoke
      approval: unattended
      args:
        target: web-1
        tool: cmd.run
        args: '{"command":"{{input.command}}"}'
      transitions:
        - condition: on_success
          target: FIXED
    FIXED:
      kind: Action
      action: edge_fleet_invoke
      approval: unattended
      args:
        target: web-1
        tool: cmd.run
        args: '{"command":"uptime"}'
      transitions:
        - condition: on_success
          target: CHECKOUT
    CHECKOUT:
      kind: Action
      action: edge_fleet_invoke
      approval: unattended
      args:
        target: web-1
        tool: host.checkout
        args: '{"path":"/srv/app"}'
      transitions: []
"#;

/// The people who answer the team's cards now, whom a test changes.
struct ManagersNow(Arc<parking_lot::Mutex<Vec<&'static str>>>);

#[async_trait]
impl crate::application::tool_approval_service::WorkloadApprovers for ManagersNow {
    async fn may_answer(&self, _: &TenantId, user_sub: &str) -> bool {
        self.0.lock().contains(&user_sub)
    }
}

/// A world whose gate the team's managers answer, `tenant`, and the workflow
/// [`UNATTENDED_ROOT_STEPS`] registered in it.
async fn unattended_world(tenant: TenantId) -> (World, TenantId, WorkflowId) {
    unattended_world_answered_by(tenant, Arc::new(ManagersAnswer)).await
}

/// [`unattended_world`], its gate answered by `approvers`.
async fn unattended_world_answered_by(
    tenant: TenantId,
    approvers: Arc<dyn crate::application::tool_approval_service::WorkloadApprovers>,
) -> (World, TenantId, WorkflowId) {
    let gate = crate::application::tool_approval_service::ToolApprovalService::new(
        Arc::new(
            crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository::new(),
        ),
        Arc::new(crate::infrastructure::event_bus::EventBus::new(16)),
    )
    .with_workload_approvers(approvers);
    let mut w = world_with(None, Some(Arc::new(gate)));
    let mut workflow =
        crate::infrastructure::workflow_parser::WorkflowParser::parse_yaml(UNATTENDED_ROOT_STEPS)
            .expect("the manifest parses");
    workflow.tenant_id = tenant.clone();
    let workflows = crate::infrastructure::repositories::InMemoryWorkflowRepository::new();
    crate::domain::repository::WorkflowRepository::save_for_tenant(&workflows, &tenant, &workflow)
        .await
        .unwrap();
    w.service = w.service.with_workflow_repository(Arc::new(workflows));
    (w, tenant, workflow.id)
}

/// A run of `workflow` that `person` started in `tenant`.
fn started_by(tenant: &TenantId, workflow: WorkflowId, person: &str) -> WorkflowExecution {
    let now = chrono::Utc::now();
    WorkflowExecution {
        key_scopes: None,
        workload_initiator: None,
        seal_attestation: None,
        id: ExecutionId::new(),
        workflow_id: workflow,
        tenant_id: tenant.clone(),
        status: crate::domain::execution::ExecutionStatus::Running,
        current_state: StateName::new("FILLED").unwrap(),
        blackboard: Blackboard::new(),
        input: json!({ "command": "systemctl restart web" }),
        state_outputs: HashMap::new(),
        final_output: None,
        started_at: now,
        last_transition_at: now,
        initiating_user_sub: Some(person.to_string()),
        initiating_identity_kind: None,
        security_context_name: "zaru-business".to_string(),
        parent_execution_id: None,
        running_states: Vec::new(),
        edge_id: None,
    }
}

/// A run Carbon Forge's machine started with the signed claims `src`, by the
/// envelope of its own session.
fn started_by_ci(tenant: &TenantId, workflow: WorkflowId, src: Value) -> WorkflowExecution {
    use crate::domain::workload_identity_exchange::{MachineTokenBinding, WorkloadInitiator};
    let workload = WorkloadInitiator {
        binding: MachineTokenBinding {
            id: uuid::Uuid::new_v4(),
            revision: 1,
        },
        issuer: uuid::Uuid::new_v4(),
        src,
    };
    let subject = workload.subject(tenant);
    WorkflowExecution {
        initiating_identity_kind: Some(workload.identity(&subject, tenant).identity_kind),
        workload_initiator: Some(workload),
        seal_attestation: Some(crate::domain::seal_session::SealStartAttestation {
            session_id: "session-1".into(),
            envelope_digest: "00".repeat(32),
        }),
        ..started_by(tenant, workflow, &subject)
    }
}

/// The signed claims of a pipeline run Carbon Forge started on `event`.
fn carbon_run(event: &str, run_on: &str) -> Value {
    json!({
        "iss": crate::domain::workload_identity::CARBON_FORGE_ISSUER,
        "sub": "carbon-forge:instance:i:workspace:w:tree:t:pipeline:deploy",
        "run_event": event,
        "run_on": run_on,
    })
}

/// A run of a team's workflow, by who or what started it.
type StartedRun = fn(&TenantId, WorkflowId) -> WorkflowExecution;

/// The runs in which an unattended step asks no one: a manager's, and one CI
/// started by itself from landed files.
const RUNS_THAT_ASK_NO_ONE: [(&str, StartedRun); 2] = [
    ("a manager's run", |team, workflow| {
        started_by(team, workflow, BOB)
    }),
    ("CI by itself", |team, workflow| {
        started_by_ci(team, workflow, carbon_run("lane.landed", "trunk"))
    }),
];

/// The runs in which it asks the team's managers: a plain member's, and one a
/// person started in CI by hand.
const RUNS_THAT_ASK: [(&str, StartedRun); 2] = [
    ("a member's run", |team, workflow| {
        started_by(team, workflow, ALICE)
    }),
    ("CI by hand", |team, workflow| {
        started_by_ci(team, workflow, carbon_run("manual", "trunk"))
    }),
];

/// Whether the step `state` of `run` asks no one.
async fn asks_no_one(w: &World, run: &WorkflowExecution, state: &str) -> bool {
    use crate::application::tool_invocation_service::storage::{RunStep, RUN_STEP};
    w.runs.save_for_tenant(&run.tenant_id, run).await.unwrap();
    let step = RunStep {
        state: Some(state.to_string()),
        action: "edge_fleet_invoke".to_string(),
        arg_keys: Some(vec!["target".into(), "tool".into(), "args".into()]),
    };
    RUN_STEP
        .scope(
            step,
            w.service
                .run_approval_of_step(&run.tenant_id, run.id, "aegis.edge.fleet.invoke"),
        )
        .await
        .approval
        == crate::domain::workflow::StepApproval::Unattended
}

/// ADR-164 (zaru Q-127): a root step the run fills in asks unless the owner
/// or an admin chose what the run fills it with. An AEGIS schedule and an
/// agent start a run as their person, so the same holds of them.
#[tokio::test]
async fn a_root_step_the_run_fills_in_asks_when_a_plain_member_started_the_run() {
    let (w, team, workflow) = unattended_world(team_world().1).await;
    for (person, free) in [(ALICE, true), (BOB, true), (CAROL, false), ("", false)] {
        let run = started_by(&team, workflow, person);
        assert_eq!(asks_no_one(&w, &run, "FILLED").await, free, "{person:?}");
        assert_eq!(asks_no_one(&w, &run, "CHECKOUT").await, free, "{person:?}");
    }
    let mut nobody = started_by(&team, workflow, ALICE);
    nobody.initiating_user_sub = None;
    assert!(!asks_no_one(&w, &nobody, "FILLED").await);
}

#[tokio::test]
async fn a_root_step_the_manifest_fixes_asks_no_one_whoever_started_the_run() {
    let (w, team, workflow) = unattended_world(team_world().1).await;
    let mut runs = vec![
        started_by(&team, workflow, ALICE),
        started_by(&team, workflow, CAROL),
    ];
    for event in ["manual", "lane.landed"] {
        runs.push(started_by_ci(&team, workflow, carbon_run(event, "trunk")));
    }
    for run in runs {
        assert!(
            asks_no_one(&w, &run, "FIXED").await,
            "{:?}",
            run.initiating_user_sub
        );
    }
}

/// Only a team has members who are not its managers: in a person's own
/// workspace no run asks, whoever or whatever started it.
#[tokio::test]
async fn no_run_asks_in_a_persons_own_workspace() {
    let (w, own, workflow) = unattended_world(tenant(CAROL)).await;
    let mut nobody = started_by(&own, workflow, CAROL);
    nobody.initiating_user_sub = None;
    let mut unknown = started_by(&own, workflow, CAROL);
    unknown.blackboard = unknown_input_blackboard();
    let runs = [
        (
            "the person, their schedule or their webhook",
            started_by(&own, workflow, CAROL),
        ),
        (
            "CI by hand",
            started_by_ci(&own, workflow, carbon_run("manual", "trunk")),
        ),
        (
            "CI on a lane",
            started_by_ci(&own, workflow, carbon_run("lane.updated", "lane")),
        ),
        ("a run that does not say who chose its input", unknown),
        ("nobody on record", nobody),
    ];
    for (by, run) in runs {
        assert!(asks_no_one(&w, &run, "FILLED").await, "{by}");
        assert!(asks_no_one(&w, &run, "CHECKOUT").await, "{by}");
    }
}

/// The blackboard of a run that `aegis.workflow.run` starts from a run that
/// does not say who chose its input.
fn unknown_input_blackboard() -> Blackboard {
    let mut args = json!({ "name": "fix-web" });
    crate::application::tool_invocation_service::context_args::say_input_unknown(
        "aegis.workflow.run",
        &mut args,
    );
    let mut blackboard = Blackboard::new();
    for (key, value) in args["blackboard"].as_object().expect("a blackboard") {
        blackboard.set(key.clone(), value.clone());
    }
    blackboard
}

/// Carbon Forge signs the event and whether the run is on the trunk; what it
/// starts by itself from landed files asks no one, everything else asks.
#[tokio::test]
async fn a_ci_run_asks_unless_it_started_by_itself_from_landed_files() {
    let (w, team, workflow) = unattended_world(team_world().1).await;
    for (event, run_on, free) in [
        ("lane.landed", "trunk", true),
        ("cut.taken", "trunk", true),
        ("schedule", "trunk", true),
        ("pipeline.concluded", "trunk", false),
        ("manual", "trunk", false),
        ("cut.prepared", "trunk", false),
        ("lane.updated", "lane", false),
        ("schedule", "lane", false),
        ("pipeline.concluded", "lane", false),
        ("another", "trunk", false),
    ] {
        let run = started_by_ci(&team, workflow, carbon_run(event, run_on));
        assert_eq!(
            asks_no_one(&w, &run, "FILLED").await,
            free,
            "{event} on {run_on}"
        );
    }
}

/// A run started by another pipeline's end did not start by itself when a
/// person began its chain. The signed claims name only the last link, the
/// same for a chain a landing began, one begun by hand, and one begun by hand
/// on a lane, so each asks, whatever the input says of the first run.
#[tokio::test]
async fn a_run_another_pipelines_end_started_asks_however_its_chain_began() {
    let (w, team, workflow) = unattended_world(team_world().1).await;
    for (began, run_on) in [
        ("lane.landed", "trunk"),
        ("manual", "trunk"),
        ("manual", "lane"),
    ] {
        let mut run = started_by_ci(&team, workflow, carbon_run("pipeline.concluded", run_on));
        run.input = json!({
            "command": "id",
            "carbon_pipeline": { "event": "pipeline.concluded", "began": began },
        });
        assert!(
            !asks_no_one(&w, &run, "FILLED").await,
            "a chain begun by {began} on {run_on}"
        );
        assert!(asks_no_one(&w, &run, "FIXED").await);
    }
}

/// The input a starter writes proves nothing, and a claim that is missing or
/// not Carbon Forge's leaves the check unable to tell.
#[tokio::test]
async fn what_the_signed_claims_do_not_say_asks() {
    let (w, team, workflow) = unattended_world(team_world().1).await;
    let mut by_hand = started_by_ci(&team, workflow, carbon_run("manual", "trunk"));
    by_hand.input = json!({ "command": "id", "carbon_pipeline": { "event": "lane.landed" } });
    assert!(!asks_no_one(&w, &by_hand, "FILLED").await);

    let mut member = started_by(&team, workflow, CAROL);
    member.input = by_hand.input.clone();
    assert!(!asks_no_one(&w, &member, "FILLED").await);

    for missing in ["iss", "run_event", "run_on"] {
        let mut src = carbon_run("lane.landed", "trunk");
        src.as_object_mut().unwrap().remove(missing);
        let run = started_by_ci(&team, workflow, src);
        assert!(!asks_no_one(&w, &run, "FILLED").await, "no {missing}");
    }
    let mut other = carbon_run("lane.landed", "trunk");
    other["iss"] = json!("https://gitlab.example");
    let run = started_by_ci(&team, workflow, other);
    assert!(!asks_no_one(&w, &run, "FILLED").await, "another issuer");
}

/// An agent works from what its run was given, so a run it starts counts as
/// that run does. The run keeps the workload of the calling run's record, and
/// no envelope.
#[tokio::test]
async fn a_run_an_agent_of_a_ci_run_started_counts_as_that_run() {
    let (w, team, workflow) = unattended_world(team_world().1).await;
    for (event, run_on, free) in [
        ("lane.landed", "trunk", true),
        ("schedule", "trunk", true),
        ("manual", "trunk", false),
        ("lane.updated", "lane", false),
        ("pipeline.concluded", "trunk", false),
    ] {
        let mut run = started_by_ci(&team, workflow, carbon_run(event, run_on));
        run.seal_attestation = None;
        assert_eq!(
            asks_no_one(&w, &run, "FILLED").await,
            free,
            "{event} on {run_on}"
        );
    }
    let mut run = started_by_ci(&team, workflow, carbon_run("lane.landed", "trunk"));
    run.blackboard = unknown_input_blackboard();
    assert!(!asks_no_one(&w, &run, "FILLED").await, "a run that says so");
    let mut run = started_by_ci(&team, workflow, carbon_run("lane.landed", "trunk"));
    run.workload_initiator = None;
    assert!(
        !asks_no_one(&w, &run, "FILLED").await,
        "a workload's kind alone"
    );
}

/// An agent of a CI run a person started by hand starts a run that says no
/// more of who chose its input, whoever it acts for.
#[tokio::test]
async fn a_run_an_agent_of_a_ci_run_by_hand_started_asks() {
    let (w, team, workflow) = unattended_world(team_world().1).await;
    let mut by_a_workload = started_by_ci(&team, workflow, carbon_run("manual", "trunk"));
    by_a_workload.seal_attestation = None;
    for mut run in [by_a_workload, started_by(&team, workflow, ALICE)] {
        run.blackboard = unknown_input_blackboard();
        assert!(!asks_no_one(&w, &run, "FILLED").await);
        assert!(asks_no_one(&w, &run, "FIXED").await);
    }
}

/// A registered webhook's run, and what an agent of it starts, is started as
/// the webhook's owner. It counts as that person, at the role they hold when
/// the step comes.
#[tokio::test]
async fn a_webhooks_run_counts_as_its_owner_at_their_role_now() {
    let managers = Arc::new(parking_lot::Mutex::new(vec![ALICE, BOB]));
    let (w, team, workflow) =
        unattended_world_answered_by(team_world().1, Arc::new(ManagersNow(managers.clone()))).await;
    for (owner, free) in [(ALICE, true), (BOB, true), (CAROL, false)] {
        let run = started_by(&team, workflow, owner);
        assert_eq!(asks_no_one(&w, &run, "FILLED").await, free, "{owner}");
    }
    let run = started_by(&team, workflow, BOB);
    *managers.lock() = vec![ALICE];
    assert!(!asks_no_one(&w, &run, "FILLED").await, "no longer an admin");
    *managers.lock() = vec![ALICE, CAROL];
    let run = started_by(&team, workflow, CAROL);
    assert!(asks_no_one(&w, &run, "FILLED").await, "an admin by now");
}

/// What the exchange keeps of a token's `claims` for a binding that matches
/// `matches`.
fn kept_claims(
    kind: crate::domain::workload_identity::IssuerKind,
    claims: &Value,
    matches: Value,
) -> Value {
    let binding: crate::domain::workload_identity::BindingSpec = serde_json::from_value(json!({
        "name": "deploy",
        "claim_matches": matches,
        "profile": uuid::Uuid::new_v4(),
        "security_context": "zaru-pro",
    }))
    .expect("a binding");
    crate::domain::workload_identity_exchange::source_snapshot(
        kind,
        claims.as_object().expect("claims"),
        &binding,
        None,
    )
}

const MAIN: &str = "refs/heads/main";

/// GitHub signs the event, the ref and whether the ref is protected. A push
/// or a schedule goes on where the ref is a branch that is protected, or the
/// one branch the binding names.
#[tokio::test]
async fn a_github_run_asks_unless_it_started_by_itself_from_landed_files() {
    use crate::domain::workload_identity::{IssuerKind, GITHUB_ACTIONS_ISSUER};
    let (w, team, workflow) = unattended_world(team_world().1).await;
    let (yes, no) = (Some("true"), Some("false"));
    for (event, git_ref, protected, names_the_ref, free) in [
        ("push", MAIN, yes, false, true),
        ("schedule", MAIN, yes, false, true),
        ("push", MAIN, no, true, true),
        ("push", MAIN, None, true, true),
        ("schedule", MAIN, no, true, true),
        ("push", MAIN, no, false, false),
        ("push", MAIN, None, false, false),
        ("schedule", MAIN, no, false, false),
        ("pull_request", "refs/pull/7/merge", yes, true, false),
        ("pull_request_target", MAIN, yes, true, false),
        ("workflow_dispatch", MAIN, yes, true, false),
        ("repository_dispatch", MAIN, yes, true, false),
        ("workflow_run", MAIN, yes, true, false),
        ("push", "refs/tags/v1", yes, true, false),
    ] {
        let mut claims = json!({
            "iss": GITHUB_ACTIONS_ISSUER,
            "sub": "repo:acme/app:environment:production",
            "repository_id": "123",
            "repository_owner_id": "456",
            "environment": "production",
            "event_name": event,
            "ref": git_ref,
        });
        if let Some(protected) = protected {
            claims["ref_protected"] = json!(protected);
        }
        let mut matches = json!({
            "repository_id": "123",
            "repository_owner_id": "456",
            "environment": "production",
        });
        if names_the_ref {
            matches["ref"] = json!(git_ref);
        }
        let run = started_by_ci(
            &team,
            workflow,
            kept_claims(IssuerKind::Github, &claims, matches.clone()),
        );
        assert_eq!(
            asks_no_one(&w, &run, "FILLED").await,
            free,
            "{event} on {git_ref}, protected: {protected:?}, bound: {names_the_ref}"
        );
        assert!(asks_no_one(&w, &run, "FIXED").await);

        claims["iss"] = json!("https://ci.example.test");
        let run = started_by_ci(
            &team,
            workflow,
            kept_claims(IssuerKind::Generic, &claims, matches),
        );
        assert!(!asks_no_one(&w, &run, "FILLED").await, "another issuer");
    }
}

/// GitLab signs the same under its own names, and a binding of its default
/// `sub` names the branch.
#[tokio::test]
async fn a_gitlab_run_asks_unless_it_started_by_itself_from_landed_files() {
    use crate::domain::workload_identity::{IssuerKind, GITLAB_ISSUER};
    const OF_MAIN: &str = "project_path:acme/app:ref_type:branch:ref:main";
    const OF_THE_PROJECT: &str = "project_path:acme/app";
    let (w, team, workflow) = unattended_world(team_world().1).await;
    for (source, sub, ref_path, protected, free) in [
        ("push", OF_THE_PROJECT, MAIN, json!("true"), true),
        ("push", OF_THE_PROJECT, MAIN, json!(true), true),
        ("schedule", OF_THE_PROJECT, MAIN, json!("true"), true),
        ("push", OF_MAIN, MAIN, json!("false"), true),
        ("push", OF_THE_PROJECT, MAIN, json!("false"), false),
        ("push", OF_THE_PROJECT, MAIN, json!(false), false),
        ("web", OF_MAIN, MAIN, json!("true"), false),
        ("api", OF_MAIN, MAIN, json!("true"), false),
        ("merge_request_event", OF_MAIN, MAIN, json!("true"), false),
        ("push", OF_THE_PROJECT, "refs/tags/v1", json!("true"), false),
    ] {
        let claims = json!({
            "iss": GITLAB_ISSUER,
            "sub": sub,
            "pipeline_source": source,
            "ref_path": ref_path,
            "ref_protected": protected,
        });
        let run = started_by_ci(
            &team,
            workflow,
            kept_claims(IssuerKind::Generic, &claims, json!({ "sub": sub })),
        );
        assert_eq!(
            asks_no_one(&w, &run, "FILLED").await,
            free,
            "{source} on {ref_path} as {sub}, protected: {protected}"
        );
    }
}

/// An agent chooses what its own call holds, so its call of a root tool is
/// never fixed; a person's fleet call carries that person's own context.
#[test]
fn an_agents_call_of_a_root_tool_is_one_the_run_fills_in() {
    use crate::domain::workflow::is_an_agents_root_call;
    for by_a_workload in [true, false] {
        assert!(is_an_agents_root_call(
            "aegis.host_state.apply",
            by_a_workload
        ));
        assert!(is_an_agents_root_call(
            "aegis.edge.daemon.release",
            by_a_workload
        ));
        assert!(!is_an_agents_root_call("aegis.git.push", by_a_workload));
    }
    assert!(is_an_agents_root_call("aegis.edge.fleet.invoke", true));
    assert!(!is_an_agents_root_call("aegis.edge.fleet.invoke", false));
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

/// `tool` of the host-state family called by `sub` acting in the team's
/// workspace.
async fn host_state_in_team(
    w: &World,
    sub: &str,
    team: &TenantId,
    tool: &str,
    mut args: Value,
) -> Value {
    let id = identity(sub);
    let scope = TenantScope::new(team.clone(), identity(sub).identity_kind);
    match w
        .service
        .invoke_aegis_host_state_tool(tool, &mut args, ExecutionId::new(), Some(&id), &scope)
        .await
    {
        Ok(ToolInvocationResult::Direct(v)) => v,
        other => panic!("{tool} answered {other:?}"),
    }
}

/// aegis-architecture ITEM-312 (ADR-111 clause 8, as ITEM-16, ITEM-183,
/// ITEM-213 and ITEM-303 read it): in a team's workspace only the team's
/// owner or an admin changes its host states. A plain member's create,
/// update, apply and archive are each refused with the owner-or-admin
/// sentence before anything is read or changed; the owner's and an admin's
/// are not refused; a member still lists the team's host states.
#[tokio::test]
async fn only_a_teams_owner_or_admin_changes_the_teams_host_states() {
    let (w, team) = team_world();
    let changes = [
        (
            "aegis.host_state.create",
            json!({ "manifest_yaml": "not: a host state" }),
        ),
        (
            "aegis.host_state.update",
            json!({ "name": "web", "manifest_yaml": "not: a host state" }),
        ),
        ("aegis.host_state.apply", json!({ "name": "web" })),
        ("aegis.host_state.archive", json!({ "name": "web" })),
    ];
    for (tool, args) in changes.clone() {
        let refused = host_state_in_team(&w, CAROL, &team, tool, args).await;
        let sentence = refused["error"].as_str().unwrap_or_default();
        assert!(sentence.contains("owner or an admin"), "{tool}: {refused}");
    }
    for who in [ALICE, BOB] {
        for (tool, args) in changes.clone() {
            let answered = host_state_in_team(&w, who, &team, tool, args).await;
            let sentence = answered["error"].as_str().unwrap_or_default();
            assert!(
                !sentence.contains("owner or an admin"),
                "{who}, {tool}: {answered}"
            );
        }
    }
    let listed = host_state_in_team(&w, CAROL, &team, "aegis.host_state.list", json!({})).await;
    assert!(listed.get("error").is_none(), "{listed}");
}

/// The team's world, where `BOB` alone answers its machines' cards, and an
/// execution a machine of the team started: its agent and its id. With
/// `unattended`, the run of the team's it makes, whose version declares a host
/// state's apply unattended.
async fn team_with_a_host_state_machine(
    unattended: Option<StartedRun>,
) -> (
    World,
    TenantId,
    Arc<crate::application::tool_approval_service::ToolApprovalService>,
    (AgentId, ExecutionId),
) {
    use super::super::approval_gate_tests::{harness_workload, security_context, FakeTeamManagers};
    let (mut w, team) = team_world();
    let managers = Arc::new(FakeTeamManagers::default());
    managers.set(&team, BOB);
    let gate = Arc::new(
        crate::application::tool_approval_service::ToolApprovalService::new(
            Arc::new(
                crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository::new(),
            ),
            Arc::new(crate::infrastructure::event_bus::EventBus::new(16)),
        )
        .with_workload_approvers(Arc::new(
            crate::application::workload_identity_service::RegistryApprovers { managers },
        )),
    );
    let mut started_by = None;
    if let Some(started) = unattended {
        let mut workflow = WorkflowParser::parse_yaml(
            r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: nightly
  version: "1.0.0"
spec:
  initial_state: PLAN
  approvals:
    - tool_pattern: "aegis.host_state.apply"
      approval: unattended
  states:
    PLAN:
      kind: Action
      action: host_state_plan
      args:
        name: web
      transitions: []
"#,
        )
        .unwrap();
        workflow.tenant_id = team.clone();
        let run = started(&team, workflow.id);
        w.runs.save_for_tenant(&team, &run).await.unwrap();
        let workflows = InMemoryWorkflowRepository::new();
        workflows.save_for_tenant(&team, &workflow).await.unwrap();
        w.service = w.service.with_workflow_repository(Arc::new(workflows));
        started_by = Some(run.id.0);
    }
    let machine = harness_workload();
    let agent = AgentId::new();
    let mut execution = Execution::new_with_id(
        ExecutionId::new(),
        agent,
        ExecutionInput {
            intent: None,
            input: json!({}),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: started_by,
            attachments: Vec::new(),
        },
        5,
        "gate-test-context".to_string(),
    );
    execution.tenant_id = team.clone();
    execution.initiating_user_sub = Some(machine.subject(&team));
    execution.workload_initiator = Some(machine);
    let id = execution.id;
    let contexts =
        crate::infrastructure::security_context::InMemorySecurityContextRepository::new();
    contexts.save(security_context("aegis.*")).await.unwrap();
    w.service.security_context_repo = Arc::new(contexts);
    w.service.execution_service = Arc::new(LogsTestExecutionService { execution });
    w.service = w.service.with_tool_approvals(gate.clone());
    (w, team, gate, (agent, id))
}

/// `tool` called by the machine's execution, through the whole pipeline.
async fn machine_calls_host_state(
    w: &World,
    team: &TenantId,
    (agent, execution): (AgentId, ExecutionId),
    tool: &str,
    args: Value,
) -> Value {
    match w
        .service
        .invoke_tool_internal(
            &agent,
            execution,
            team.clone(),
            1,
            vec![],
            tool.to_string(),
            args,
        )
        .await
    {
        Ok(ToolInvocationResult::Direct(v)) => v,
        other => panic!("{tool} answered {other:?}"),
    }
}

/// A machine of the team has no role in it. Its apply of a host state waits
/// for a card the team's managers alone answer, and runs on a manager's yes
/// (ADR-164 W9).
#[tokio::test]
async fn a_machines_host_state_apply_in_a_team_runs_on_a_managers_yes() {
    use crate::domain::tool_approval::{ToolApprovalDecision, ToolApprovalId};
    let (w, team, gate, machine) = team_with_a_host_state_machine(None).await;
    let host = edge(&team, &[]);
    w.edges.upsert(&host).await.unwrap();
    let manifest = format!(
        "apiVersion: 100monkeys.ai/v1\nkind: HostState\nmetadata: {{ name: motd }}\nspec:\n  \
         target: {{ Node: {} }}\n  resources:\n    \
         - {{ id: motd, kind: file, path: /etc/motd, content: hi }}\n",
        host.node_id
    );
    let saved = host_state_in_team(
        &w,
        ALICE,
        &team,
        "aegis.host_state.create",
        json!({ "manifest_yaml": manifest }),
    )
    .await;
    assert_eq!(saved["host_state"]["version"], 1, "{saved}");
    let (guard, seen) = hub(&w, host.node_id, |_, args| {
        let motd = json!({ "id": "motd", "kind": "file", "status": "changed", "diff": "" });
        json!({ "check": args["check"], "changed": 1, "failed": 0, "resources": [motd] })
    });

    let held = machine_calls_host_state(
        &w,
        &team,
        machine,
        "aegis.host_state.apply",
        json!({ "name": "motd" }),
    )
    .await;
    assert_eq!(held["status"], "approval_pending", "{held}");
    let card = ToolApprovalId::from_string(held["approval_id"].as_str().unwrap()).unwrap();
    let refused = gate
        .decide(card, &team, CAROL, ToolApprovalDecision::Once, &w.service)
        .await;
    assert!(refused.is_err(), "a plain member answered: {refused:?}");

    let ran = gate
        .decide(card, &team, BOB, ToolApprovalDecision::Once, &w.service)
        .await
        .unwrap();
    assert_eq!(ran.error, None);
    let result = ran.result.unwrap_or_default();
    assert_eq!(result["failed_hosts"], 0, "{result}");
    drop(guard);
    assert_eq!(seen.await.unwrap().len(), 1, "applied once, on the yes");
}

/// A machine's change that waits for no card has no one to say yes to it:
/// it is refused, the sentence naming who may do it, and nothing changes.
#[tokio::test]
async fn a_machines_host_state_change_that_waits_for_no_card_is_refused_in_a_team() {
    let (w, team, gate, machine) = team_with_a_host_state_machine(None).await;
    for (tool, args) in [
        (
            "aegis.host_state.create",
            json!({ "manifest_yaml": "not: a host state" }),
        ),
        (
            "aegis.host_state.update",
            json!({ "name": "web", "manifest_yaml": "not: a host state" }),
        ),
        ("aegis.host_state.archive", json!({ "name": "web" })),
    ] {
        let refused = machine_calls_host_state(&w, &team, machine, tool, args).await;
        let sentence = refused["error"].as_str().unwrap_or_default();
        assert!(sentence.contains("owner or an admin"), "{tool}: {refused}");
    }
    assert!(
        gate.list_all(None, crate::domain::tool_approval::RequestPage::ALL)
            .await
            .unwrap()
            .is_empty(),
        "no card was raised"
    );
}

/// A host state that writes one file on the host `node`.
fn motd_on(node: &str) -> String {
    format!(
        "apiVersion: 100monkeys.ai/v1\nkind: HostState\nmetadata: {{ name: motd }}\nspec:\n  \
         target: {{ Node: {node} }}\n  resources:\n    \
         - {{ id: motd, kind: file, path: /etc/motd, content: hi }}\n"
    )
}

/// A machine holds no role in a team, so its unattended apply asks the team's
/// managers also in a run whose steps ask no one: a yes runs it, a no does not.
#[tokio::test]
async fn a_machines_unattended_host_state_apply_in_a_team_waits_for_a_manager() {
    use crate::domain::tool_approval::ToolApprovalDecision;
    const ANSWERS: [ToolApprovalDecision; 2] =
        [ToolApprovalDecision::Once, ToolApprovalDecision::Deny];
    for (at, decision) in [0, 0, 1, 1].into_iter().zip(ANSWERS.into_iter().cycle()) {
        let (by, run) = RUNS_THAT_ASK_NO_ONE[at];
        let runs_it = decision == ToolApprovalDecision::Once;
        let (w, team, gate, machine) = team_with_a_host_state_machine(Some(run)).await;
        let host = edge(&team, &[]);
        w.edges.upsert(&host).await.unwrap();
        let saved = host_state_in_team(
            &w,
            ALICE,
            &team,
            "aegis.host_state.create",
            json!({ "manifest_yaml": motd_on(&host.node_id.to_string()) }),
        )
        .await;
        assert_eq!(saved["host_state"]["version"], 1, "{saved}");
        let (guard, seen) = hub(&w, host.node_id, |_, args| {
            let motd = json!({ "id": "motd", "kind": "file", "status": "changed", "diff": "" });
            json!({ "check": args["check"], "changed": 1, "failed": 0, "resources": [motd] })
        });

        let held = machine_calls_host_state(
            &w,
            &team,
            machine,
            "aegis.host_state.apply",
            json!({ "name": "motd" }),
        )
        .await;
        answered_by_a_manager(&w, &team, &gate, &held, decision, by).await;
        drop(guard);
        assert_eq!(
            seen.await.unwrap().len(),
            usize::from(runs_it),
            "{by}: applied once on a yes, never on a no"
        );
    }
}

/// The card of the machine's call that answered `held`, which a plain member
/// cannot answer, answered with `decision` by `BOB`: a yes runs the call
/// without a failure, a no leaves it denied.
async fn answered_by_a_manager(
    w: &World,
    team: &TenantId,
    gate: &crate::application::tool_approval_service::ToolApprovalService,
    held: &Value,
    decision: crate::domain::tool_approval::ToolApprovalDecision,
    by: &str,
) {
    use crate::domain::tool_approval::{ToolApprovalDecision, ToolApprovalId, ToolApprovalStatus};
    assert_eq!(held["status"], "approval_pending", "{by}: {held}");
    let card = ToolApprovalId::from_string(held["approval_id"].as_str().unwrap()).unwrap();
    let refused = gate
        .decide(card, team, CAROL, ToolApprovalDecision::Once, &w.service)
        .await;
    assert!(
        refused.is_err(),
        "{by}: a plain member answered: {refused:?}"
    );
    let runs_it = decision == ToolApprovalDecision::Once;
    let answered = gate
        .decide(card, team, BOB, decision, &w.service)
        .await
        .unwrap();
    if runs_it {
        assert_eq!(answered.error, None, "{by}");
        let result = answered.result.unwrap_or_default();
        assert_eq!(result["failed_hosts"], 0, "{by}: {result}");
    } else {
        assert_eq!(answered.status, ToolApprovalStatus::Denied, "{by}");
        assert_eq!(answered.result, None, "{by}");
    }
}

/// In a run whose input a plain member chose, the version's `unattended` does
/// not hold: a card asks the team's managers, and nothing is sent before a yes.
#[tokio::test]
async fn a_machines_unattended_host_state_apply_asks_in_a_members_run() {
    use crate::domain::tool_approval::{ToolApprovalDecision, ToolApprovalId};
    for (by, run) in RUNS_THAT_ASK {
        let (w, team, gate, machine) = team_with_a_host_state_machine(Some(run)).await;
        let host = edge(&team, &[]);
        w.edges.upsert(&host).await.unwrap();
        let saved = host_state_in_team(
            &w,
            ALICE,
            &team,
            "aegis.host_state.create",
            json!({ "manifest_yaml": motd_on(&host.node_id.to_string()) }),
        )
        .await;
        assert_eq!(saved["host_state"]["version"], 1, "{saved}");
        let (guard, seen) = hub(&w, host.node_id, installed);

        let held = machine_calls_host_state(
            &w,
            &team,
            machine,
            "aegis.host_state.apply",
            json!({ "name": "motd" }),
        )
        .await;
        assert_eq!(held["status"], "approval_pending", "{by}: {held}");
        let card = ToolApprovalId::from_string(held["approval_id"].as_str().unwrap()).unwrap();
        let refused = gate
            .decide(card, &team, ALICE, ToolApprovalDecision::Once, &w.service)
            .await;
        assert!(
            refused.is_err(),
            "{by}: a plain member answered: {refused:?}"
        );
        drop(guard);
        assert!(seen.await.unwrap().is_empty(), "{by}: sent before a yes");
    }
}

/// A call that names no one, person or machine, changes no host state of a
/// team's.
#[tokio::test]
async fn a_host_state_change_with_no_identity_is_refused_in_a_team() {
    let (w, team) = team_world();
    let scope = TenantScope::new(team, identity(ALICE).identity_kind);
    for tool in [
        "aegis.host_state.create",
        "aegis.host_state.update",
        "aegis.host_state.apply",
        "aegis.host_state.archive",
    ] {
        let mut args = json!({});
        let answer = w
            .service
            .invoke_aegis_host_state_tool(tool, &mut args, ExecutionId::new(), None, &scope)
            .await;
        let refused = match answer {
            Ok(ToolInvocationResult::Direct(v)) => v,
            other => panic!("{tool} answered {other:?}"),
        };
        let sentence = refused["error"].as_str().unwrap_or_default();
        assert!(sentence.contains("owner or an admin"), "{tool}: {refused}");
    }
}

/// ADR-111 clause 8: in a team's workspace only the team's owner or an
/// admin enrols an edge daemon. A plain member's enrolment token request is
/// refused before any token is issued; the owner's and an admin's are
/// issued with the team's tenant.
#[tokio::test]
async fn only_a_teams_owner_or_admin_is_issued_an_enrolment_token_in_the_team() {
    let (w, team) = team_world();
    let refused = enroll_on_the_page(&w, CAROL, &team).await;
    let sentence = refused["error"].as_str().unwrap_or_default();
    assert!(sentence.contains("owner or an admin"), "{refused}");
    assert!(refused.get("token").is_none(), "{refused}");
    assert!(w.issuer.tenants().is_empty());

    for who in [ALICE, BOB] {
        let issued = enroll_on_the_page(&w, who, &team).await;
        assert_eq!(issued["token"], TOKEN_MARKER, "{who}: {issued}");
    }
    assert_eq!(w.issuer.tenants(), vec![team.clone(), team]);
}

/// aegis-architecture ITEM-303 (ADR-111 clause 8, as ITEM-16, ITEM-183 and
/// ITEM-213 read it): in a team's workspace only the team's owner or an
/// admin changes its edge estate. A plain member's revoke, host change,
/// group, spoke and ring changes and daemon release are refused, each
/// before anything changes; the owner's and an admin's revoke pass; a
/// member still lists the team's spokes and rings.
#[tokio::test]
async fn only_a_teams_owner_or_admin_changes_the_teams_edges() {
    let (w, team) = team_world();
    let hosts: Vec<EdgeDaemon> = (0..2).map(|_| edge(&team, &[])).collect();
    for host in &hosts {
        w.edges.upsert(host).await.unwrap();
    }
    let node = hosts[0].node_id.to_string();
    for (tool, args) in [
        ("aegis.edge.host.revoke", json!({ "node_id": node })),
        (
            "aegis.edge.host.update",
            json!({ "node_id": node, "display_name": "renamed" }),
        ),
        (
            "aegis.edge.group.create",
            json!({ "name": "all", "selector": {} }),
        ),
        (
            "aegis.edge.group.update",
            json!({ "group_id": uuid::Uuid::new_v4().to_string() }),
        ),
        (
            "aegis.edge.group.delete",
            json!({ "group_id": uuid::Uuid::new_v4().to_string() }),
        ),
        ("aegis.edge.spoke.register", json!({})),
        ("aegis.edge.spoke.delete", json!({ "spoke_id": node })),
        ("aegis.edge.ring.declare", json!({})),
        (
            "aegis.edge.ring.delete",
            json!({ "ring_id": uuid::Uuid::new_v4().to_string() }),
        ),
        ("aegis.edge.daemon.release", json!({ "release": release() })),
    ] {
        let refused = call_in_team(&w, CAROL, &team, tool, args).await;
        let sentence = refused["error"].as_str().unwrap_or_default();
        assert!(sentence.contains("owner or an admin"), "{tool}: {refused}");
    }
    for (who, host) in [(ALICE, &hosts[0]), (BOB, &hosts[1])] {
        let revoked = call_in_team(
            &w,
            who,
            &team,
            "aegis.edge.host.revoke",
            json!({ "node_id": host.node_id.to_string() }),
        )
        .await;
        assert_eq!(
            revoked["revoked"],
            host.node_id.to_string(),
            "{who}: {revoked}"
        );
    }
    for tool in ["aegis.edge.spoke.list", "aegis.edge.ring.list"] {
        let listed = call_in_team(&w, CAROL, &team, tool, json!({})).await;
        assert!(listed.get("error").is_none(), "{tool}: {listed}");
    }
}

/// The team's world, where `BOB` alone answers its machines' cards, and an
/// execution a machine of the team started: its agent and its id. With
/// `unattended`, the run of the team's it makes, whose version declares daemon
/// release unattended.
async fn team_with_a_machine(
    unattended: Option<StartedRun>,
) -> (
    World,
    TenantId,
    Arc<crate::application::tool_approval_service::ToolApprovalService>,
    (AgentId, ExecutionId),
) {
    use super::super::approval_gate_tests::{harness_workload, security_context, FakeTeamManagers};
    let (mut w, team) = team_world();
    let managers = Arc::new(FakeTeamManagers::default());
    managers.set(&team, BOB);
    let gate = Arc::new(
        crate::application::tool_approval_service::ToolApprovalService::new(
            Arc::new(
                crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository::new(),
            ),
            Arc::new(crate::infrastructure::event_bus::EventBus::new(16)),
        )
        .with_workload_approvers(Arc::new(
            crate::application::workload_identity_service::RegistryApprovers { managers },
        )),
    );
    let mut started_by = None;
    if let Some(started) = unattended {
        let mut workflow = WorkflowParser::parse_yaml(
            r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: nightly
  version: "1.0.0"
spec:
  initial_state: PLAN
  approvals:
    - tool_pattern: "aegis.edge.daemon.release"
      approval: unattended
  states:
    PLAN:
      kind: Action
      action: host_state_plan
      args:
        name: web
      transitions: []
"#,
        )
        .unwrap();
        workflow.tenant_id = team.clone();
        let run = started(&team, workflow.id);
        w.runs.save_for_tenant(&team, &run).await.unwrap();
        let workflows = InMemoryWorkflowRepository::new();
        workflows.save_for_tenant(&team, &workflow).await.unwrap();
        w.service = w.service.with_workflow_repository(Arc::new(workflows));
        started_by = Some(run.id.0);
    }
    let machine = harness_workload();
    let agent = AgentId::new();
    let mut execution = Execution::new_with_id(
        ExecutionId::new(),
        agent,
        ExecutionInput {
            intent: None,
            input: json!({}),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: started_by,
            attachments: Vec::new(),
        },
        5,
        "gate-test-context".to_string(),
    );
    execution.tenant_id = team.clone();
    execution.initiating_user_sub = Some(machine.subject(&team));
    execution.workload_initiator = Some(machine);
    let id = execution.id;
    let contexts =
        crate::infrastructure::security_context::InMemorySecurityContextRepository::new();
    contexts.save(security_context("aegis.*")).await.unwrap();
    w.service.security_context_repo = Arc::new(contexts);
    w.service.execution_service = Arc::new(LogsTestExecutionService { execution });
    w.service = w.service.with_tool_approvals(gate.clone());
    (w, team, gate, (agent, id))
}

/// `tool` called by the machine's execution, through the whole pipeline.
async fn machine_calls(
    w: &World,
    team: &TenantId,
    (agent, execution): (AgentId, ExecutionId),
    tool: &str,
    args: Value,
) -> Value {
    match w
        .service
        .invoke_tool_internal(
            &agent,
            execution,
            team.clone(),
            1,
            vec![],
            tool.to_string(),
            args,
        )
        .await
    {
        Ok(ToolInvocationResult::Direct(v)) => v,
        other => panic!("{tool} answered {other:?}"),
    }
}

/// A hub of the team's and a host behind it that runs a daemon a release can
/// replace.
async fn a_hub_and_its_member(w: &World, team: &TenantId) -> (EdgeDaemon, EdgeDaemon) {
    let hub_edge = edge(team, &[SSH_HUB_CAPABILITY]);
    let member = edge(team, &[]);
    w.edges.upsert(&hub_edge).await.unwrap();
    w.edges.upsert(&member).await.unwrap();
    let mut entry = registration("member-1", hub_edge.node_id);
    entry["daemon"] = json!(member.node_id.to_string());
    let registered = call_in_team(w, ALICE, team, "aegis.edge.spoke.register", entry).await;
    assert!(registered.get("error").is_none(), "{registered}");
    w.host_states
        .put_secret(
            team,
            "ssh/member-1",
            [("private_key".to_string(), KEY_MARKER.to_string())].into(),
        )
        .await
        .unwrap();
    (hub_edge, member)
}

/// A machine of the team has no role in it. Its daemon release waits for a
/// card the team's managers alone answer, and runs on a manager's yes
/// (ADR-164 W9).
#[tokio::test]
async fn a_machines_daemon_release_in_a_team_runs_on_a_managers_yes() {
    use crate::domain::tool_approval::{ToolApprovalDecision, ToolApprovalId};
    let (w, team, gate, machine) = team_with_a_machine(None).await;
    let (hub_edge, member) = a_hub_and_its_member(&w, &team).await;
    let (guard, seen) = hub(&w, hub_edge.node_id, installed);

    let held = machine_calls(
        &w,
        &team,
        machine,
        "aegis.edge.daemon.release",
        json!({ "target": { "Node": member.node_id.to_string() }, "release": release() }),
    )
    .await;
    assert_eq!(held["status"], "approval_pending", "{held}");
    let card = ToolApprovalId::from_string(held["approval_id"].as_str().unwrap()).unwrap();
    let refused = gate
        .decide(card, &team, CAROL, ToolApprovalDecision::Once, &w.service)
        .await;
    assert!(refused.is_err(), "a plain member answered: {refused:?}");

    let ran = gate
        .decide(card, &team, BOB, ToolApprovalDecision::Once, &w.service)
        .await
        .unwrap();
    assert_eq!(ran.error, None);
    let result = ran.result.unwrap_or_default();
    assert_eq!(result["failed_hosts"], 0, "{result}");
    drop(guard);
    assert_eq!(seen.await.unwrap().len(), 1, "released once, on the yes");
}

/// A machine's change that waits for no card has no one to say yes to it:
/// it is refused, the sentence naming who may do it, and nothing changes.
#[tokio::test]
async fn a_machines_edge_change_that_waits_for_no_card_is_refused_in_a_team() {
    let (w, team, gate, machine) = team_with_a_machine(None).await;
    let host = edge(&team, &[SSH_HUB_CAPABILITY]);
    w.edges.upsert(&host).await.unwrap();
    let node = host.node_id.to_string();
    let other = uuid::Uuid::new_v4().to_string();
    for (tool, args) in [
        ("aegis.edge.host.revoke", json!({ "node_id": node })),
        (
            "aegis.edge.host.update",
            json!({ "node_id": node, "name": "renamed" }),
        ),
        (
            "aegis.edge.group.create",
            json!({ "name": "all", "selector": { "tags": [] } }),
        ),
        (
            "aegis.edge.group.update",
            json!({ "group_id": other, "name": "x" }),
        ),
        ("aegis.edge.group.delete", json!({ "group_id": other })),
        ("aegis.edge.spoke.delete", json!({ "spoke_id": other })),
        (
            "aegis.edge.ring.declare",
            json!({ "name": "hubs", "members": [node] }),
        ),
        ("aegis.edge.ring.delete", json!({ "ring_id": other })),
    ] {
        let refused = machine_calls(&w, &team, machine, tool, args).await;
        let sentence = refused["error"].as_str().unwrap_or_default();
        assert!(sentence.contains("owner or an admin"), "{tool}: {refused}");
    }
    assert!(w.edges.get(&host.node_id).await.unwrap().is_some());
    assert!(
        gate.list_all(None, crate::domain::tool_approval::RequestPage::ALL)
            .await
            .unwrap()
            .is_empty(),
        "no card was raised"
    );
}

/// A machine's registration of a spoke waits for a card the team's managers
/// alone answer, and stores the spoke on a manager's yes.
#[tokio::test]
async fn a_machines_spoke_registration_in_a_team_runs_on_a_managers_yes() {
    use crate::domain::tool_approval::{ToolApprovalDecision, ToolApprovalId};
    let (w, team, gate, machine) = team_with_a_machine(None).await;
    let host = edge(&team, &[SSH_HUB_CAPABILITY]);
    w.edges.upsert(&host).await.unwrap();

    let held = machine_calls(
        &w,
        &team,
        machine,
        "aegis.edge.spoke.register",
        registration("member-1", host.node_id),
    )
    .await;
    assert_eq!(held["status"], "approval_pending", "{held}");
    let card = ToolApprovalId::from_string(held["approval_id"].as_str().unwrap()).unwrap();
    let refused = gate
        .decide(card, &team, CAROL, ToolApprovalDecision::Once, &w.service)
        .await;
    assert!(refused.is_err(), "a plain member answered: {refused:?}");
    assert!(w.spokes.list_by_tenant(&team).await.unwrap().is_empty());

    let ran = gate
        .decide(card, &team, BOB, ToolApprovalDecision::Once, &w.service)
        .await
        .unwrap();
    assert_eq!(ran.error, None);
    let stored = w.spokes.list_by_tenant(&team).await.unwrap();
    assert_eq!(stored.len(), 1, "{:?}", ran.result);
}

/// The release of a machine's run asks the team's managers in the same way.
#[tokio::test]
async fn a_machines_unattended_daemon_release_in_a_team_waits_for_a_manager() {
    use crate::domain::tool_approval::ToolApprovalDecision;
    const ANSWERS: [ToolApprovalDecision; 2] =
        [ToolApprovalDecision::Once, ToolApprovalDecision::Deny];
    for (at, decision) in [0, 0, 1, 1].into_iter().zip(ANSWERS.into_iter().cycle()) {
        let (by, run) = RUNS_THAT_ASK_NO_ONE[at];
        let runs_it = decision == ToolApprovalDecision::Once;
        let (w, team, gate, machine) = team_with_a_machine(Some(run)).await;
        let (hub_edge, member) = a_hub_and_its_member(&w, &team).await;
        let (guard, seen) = hub(&w, hub_edge.node_id, installed);
        let held = machine_calls(
            &w,
            &team,
            machine,
            "aegis.edge.daemon.release",
            json!({ "target": { "Node": member.node_id.to_string() }, "release": release() }),
        )
        .await;
        answered_by_a_manager(&w, &team, &gate, &held, decision, by).await;
        drop(guard);
        assert_eq!(
            seen.await.unwrap().len(),
            usize::from(runs_it),
            "{by}: released once on a yes, never on a no"
        );
    }
}

/// In a run whose input a plain member chose, the version's `unattended` does
/// not hold for the release either.
#[tokio::test]
async fn a_machines_unattended_daemon_release_asks_in_a_members_run() {
    use crate::domain::tool_approval::{ToolApprovalDecision, ToolApprovalId};
    for (by, run) in RUNS_THAT_ASK {
        let (w, team, gate, machine) = team_with_a_machine(Some(run)).await;
        let host = edge(&team, &[]);
        w.edges.upsert(&host).await.unwrap();
        let (guard, seen) = hub(&w, host.node_id, installed);

        let held = machine_calls(
            &w,
            &team,
            machine,
            "aegis.edge.daemon.release",
            json!({ "target": { "Node": host.node_id.to_string() }, "release": release() }),
        )
        .await;
        assert_eq!(held["status"], "approval_pending", "{by}: {held}");
        let card = ToolApprovalId::from_string(held["approval_id"].as_str().unwrap()).unwrap();
        let refused = gate
            .decide(card, &team, ALICE, ToolApprovalDecision::Once, &w.service)
            .await;
        assert!(
            refused.is_err(),
            "{by}: a plain member answered: {refused:?}"
        );
        drop(guard);
        assert!(seen.await.unwrap().is_empty(), "{by}: sent before a yes");
    }
}

/// A call that names no one, person or machine, changes nothing in a team.
#[tokio::test]
async fn an_edge_change_with_no_identity_is_refused_in_a_team() {
    let (w, team) = team_world();
    let scope = TenantScope::new(team, identity(ALICE).identity_kind);
    for tool in [
        "aegis.edge.host.revoke",
        "aegis.edge.host.update",
        "aegis.edge.group.create",
        "aegis.edge.group.update",
        "aegis.edge.group.delete",
        "aegis.edge.spoke.register",
        "aegis.edge.spoke.delete",
        "aegis.edge.ring.declare",
        "aegis.edge.ring.delete",
        "aegis.edge.daemon.release",
    ] {
        let mut args = json!({});
        let answer = w
            .service
            .invoke_aegis_edge_spoke_tool(tool, &mut args, ExecutionId::new(), None, &scope)
            .await;
        let refused = match answer {
            Ok(ToolInvocationResult::Direct(v)) => v,
            other => panic!("{tool} answered {other:?}"),
        };
        let sentence = refused["error"].as_str().unwrap_or_default();
        assert!(sentence.contains("owner or an admin"), "{tool}: {refused}");
    }
}

/// DEC-117 clause 10: the labels of a machine that runs builds are chosen
/// with its enrolment token. The host tool changes none of them, also for the
/// team's owner, and nothing else of the same call is written; the machine's
/// name still changes, and a host that runs no builds is tagged as before.
#[tokio::test]
async fn a_machine_that_runs_builds_keeps_the_labels_of_its_enrolment() {
    const TOOL: &str = "aegis.edge.host.update";
    let (w, team) = team_world();
    let mut runner = edge(&team, &["runner"]);
    runner.capabilities.tags = vec!["linux".into()];
    let node = runner.node_id.to_string();
    w.edges.upsert(&runner).await.unwrap();
    w.edges.1.lock().insert(runner.node_id);

    for change in [
        json!({ "add_tags": ["release"] }),
        json!({ "remove_tags": ["linux"] }),
        json!({ "tags": ["release"] }),
    ] {
        let mut args = change.clone();
        args["node_id"] = json!(node);
        args["name"] = json!("renamed");
        let refused = call_in_team(&w, ALICE, &team, TOOL, args).await;
        let sentence = refused["error"].as_str().unwrap_or_default();
        assert!(sentence.contains("runs builds"), "{change}: {refused}");
        let kept = w.edges.get(&runner.node_id).await.unwrap().unwrap();
        assert_eq!(kept.capabilities.tags, ["linux"], "{change}");
        assert_eq!(kept.display_name, "edge", "{change}");
    }

    let same = json!({ "node_id": node, "name": "builder", "tags": ["linux"] });
    let renamed = call_in_team(&w, ALICE, &team, TOOL, same).await;
    assert_eq!(renamed["host"]["name"], "builder", "{renamed}");

    let other = edge(&team, &[]);
    w.edges.upsert(&other).await.unwrap();
    let tag = json!({ "node_id": other.node_id.to_string(), "add_tags": ["release"] });
    let tagged = call_in_team(&w, ALICE, &team, TOOL, tag).await;
    assert_eq!(tagged["host"]["tags"], json!(["release"]), "{tagged}");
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

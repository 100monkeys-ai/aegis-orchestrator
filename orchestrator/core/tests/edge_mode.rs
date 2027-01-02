// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! ADR-117 integration tests.
//!
//! These tests exercise the in-process composition of the edge mode services
//! against an `EdgeConnectionRegistry` and a stub `EdgeDaemonRepository`. The
//! end-to-end gRPC round-trip (in-process tonic server over `tokio::io::duplex`)
//! is intentionally scoped narrowly because the `aegis_orchestrator_proto`
//! generated client/server pair fully exercises tonic surfaces.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use aegis_orchestrator_core::application::edge::manage_groups::ManageGroupsService;
use aegis_orchestrator_core::application::edge::manage_tags::{ManageTagsError, ManageTagsService};
use aegis_orchestrator_core::application::edge::revoke_edge::{RevokeEdgeError, RevokeEdgeService};
use aegis_orchestrator_core::application::edge::run_placement::EdgeRunners;
use aegis_orchestrator_core::domain::cluster::NodePeerStatus;
use aegis_orchestrator_core::domain::edge::{
    EdgeCapabilities, EdgeConnectionState, EdgeDaemon, EdgeDaemonRepository, EdgeGroup,
    EdgeGroupId, EdgeGroupRepoError, EdgeGroupRepository, EdgeSelector, LabelMatch, TagMatch,
};
use aegis_orchestrator_core::domain::shared_kernel::{NodeId, TenantId};
use aegis_orchestrator_core::infrastructure::edge::EdgeConnectionRegistry;
use async_trait::async_trait;
use chrono::Utc;
use tokio::sync::Mutex;

/// In-memory `EdgeDaemonRepository` test double for tenant-isolation
/// scenarios; mutations fake persistence behind a `Mutex<HashMap>`.
#[derive(Default)]
struct StubRepo {
    edges: Mutex<HashMap<NodeId, EdgeDaemon>>,
    /// How often it was read which machines of a workspace are registered for
    /// builds, for all of them at once.
    registrations_read: Mutex<usize>,
    /// The hosts whose enrolment token was made with "Runs builds".
    registered: Mutex<HashSet<NodeId>>,
}

impl StubRepo {
    /// Enrol `edge` as a machine that runs its workspace's builds.
    async fn register(&self, edge: &EdgeDaemon) {
        self.upsert(edge).await.unwrap();
        self.registered.lock().await.insert(edge.node_id);
    }
}

#[async_trait]
impl EdgeDaemonRepository for StubRepo {
    async fn update_public_key(
        &self,
        _: &aegis_orchestrator_core::domain::shared_kernel::NodeId,
        _: &[u8],
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn runs_builds(&self, node_id: &NodeId) -> anyhow::Result<bool> {
        Ok(self.registered.lock().await.contains(node_id))
    }
    async fn registered_for_builds(&self, tenant_id: &TenantId) -> anyhow::Result<Vec<NodeId>> {
        *self.registrations_read.lock().await += 1;
        let edges = self.list_by_tenant(tenant_id).await?;
        let registered = self.registered.lock().await;
        let nodes = edges.iter().map(|edge| edge.node_id);
        Ok(nodes.filter(|node| registered.contains(node)).collect())
    }
    async fn upsert(&self, edge: &EdgeDaemon) -> anyhow::Result<()> {
        self.edges.lock().await.insert(edge.node_id, edge.clone());
        Ok(())
    }
    async fn get(&self, node_id: &NodeId) -> anyhow::Result<Option<EdgeDaemon>> {
        Ok(self.edges.lock().await.get(node_id).cloned())
    }
    async fn list_by_tenant(&self, tenant_id: &TenantId) -> anyhow::Result<Vec<EdgeDaemon>> {
        Ok(self
            .edges
            .lock()
            .await
            .values()
            .filter(|e| &e.tenant_id == tenant_id)
            .cloned()
            .collect())
    }
    async fn list_all(&self) -> anyhow::Result<Vec<EdgeDaemon>> {
        Ok(self.edges.lock().await.values().cloned().collect())
    }
    async fn update_status(&self, node_id: &NodeId, status: NodePeerStatus) -> anyhow::Result<()> {
        if let Some(e) = self.edges.lock().await.get_mut(node_id) {
            e.status = status;
        }
        Ok(())
    }
    async fn record_heartbeat(&self, node_id: &NodeId) -> anyhow::Result<()> {
        if let Some(e) = self.edges.lock().await.get_mut(node_id) {
            e.status = NodePeerStatus::Active;
        }
        Ok(())
    }
    async fn update_tags(&self, node_id: &NodeId, tags: &[String]) -> anyhow::Result<()> {
        if let Some(e) = self.edges.lock().await.get_mut(node_id) {
            e.capabilities.tags = tags.to_vec();
        }
        Ok(())
    }
    async fn update_display_name(
        &self,
        node_id: &NodeId,
        display_name: &str,
    ) -> anyhow::Result<()> {
        if let Some(e) = self.edges.lock().await.get_mut(node_id) {
            e.display_name = display_name.to_string();
        }
        Ok(())
    }
    async fn update_capabilities(
        &self,
        node_id: &NodeId,
        capabilities: &EdgeCapabilities,
    ) -> anyhow::Result<()> {
        if let Some(e) = self.edges.lock().await.get_mut(node_id) {
            e.capabilities = capabilities.clone();
        }
        Ok(())
    }
    async fn delete(&self, node_id: &NodeId) -> anyhow::Result<()> {
        self.edges.lock().await.remove(node_id);
        Ok(())
    }
}

/// In-memory `EdgeGroupRepository` test double; rejects duplicate
/// `(tenant_id, name)` with `GroupExists` to mirror the SQL UNIQUE
/// constraint enforced by the production Postgres repo.
#[derive(Default)]
struct StubGroups {
    groups: Mutex<HashMap<EdgeGroupId, EdgeGroup>>,
    /// The groups whose rows cannot be read.
    unreadable: Mutex<HashSet<EdgeGroupId>>,
}

#[async_trait]
impl EdgeGroupRepository for StubGroups {
    async fn create(&self, group: &EdgeGroup) -> Result<(), EdgeGroupRepoError> {
        let mut g = self.groups.lock().await;
        if g.values()
            .any(|x| x.tenant_id == group.tenant_id && x.name == group.name)
        {
            return Err(EdgeGroupRepoError::GroupExists);
        }
        g.insert(group.id, group.clone());
        Ok(())
    }
    async fn get(&self, id: &EdgeGroupId) -> Result<Option<EdgeGroup>, EdgeGroupRepoError> {
        Ok(self.groups.lock().await.get(id).cloned())
    }
    async fn list_by_tenant(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Vec<EdgeGroup>, EdgeGroupRepoError> {
        let groups = self.groups.lock().await;
        let groups = groups.values().filter(|g| &g.tenant_id == tenant_id);
        let groups: Vec<EdgeGroup> = groups.cloned().collect();
        let unreadable = self.unreadable.lock().await;
        if groups.iter().any(|g| unreadable.contains(&g.id)) {
            return Err(anyhow::anyhow!("a row cannot be read").into());
        }
        Ok(groups)
    }
    async fn get_by_name(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> Result<Option<EdgeGroup>, EdgeGroupRepoError> {
        let groups = self.groups.lock().await;
        let mut groups = groups.values();
        let found = groups.find(|g| &g.tenant_id == tenant_id && g.name == name);
        let unreadable = self.unreadable.lock().await;
        if found.is_some_and(|g| unreadable.contains(&g.id)) {
            return Err(anyhow::anyhow!("a row cannot be read").into());
        }
        Ok(found.cloned())
    }
    async fn list_all(&self) -> Result<Vec<EdgeGroup>, EdgeGroupRepoError> {
        Ok(self.groups.lock().await.values().cloned().collect())
    }
    async fn update(&self, group: &EdgeGroup) -> Result<(), EdgeGroupRepoError> {
        self.groups.lock().await.insert(group.id, group.clone());
        Ok(())
    }
    async fn delete(&self, id: &EdgeGroupId) -> Result<(), EdgeGroupRepoError> {
        self.groups.lock().await.remove(id);
        Ok(())
    }
}

/// ADR-117, Update of 2026-12-30, items 1, 2 and 4 (DEC-117 clause 10; zaru
/// ITEM-907): a run placed on an edge host is refused in a sentence unless
/// the host is its own workspace's, personal or team, is registered for
/// builds and has not turned them off. One that is off is waited for. No
/// refusal offers to run it hosted instead.
#[tokio::test]
async fn a_run_is_placed_only_on_a_registered_runner_of_its_own_workspace() {
    let mine = TenantId::for_consumer_user("6f9619ff-8b86-4011-b42d-00c04fc964ff").unwrap();
    let other = TenantId::for_consumer_user("7a9619ff-8b86-4011-b42d-00c04fc964aa").unwrap();
    let team = TenantId::new("t-acme".to_string()).unwrap();
    let repo = Arc::new(StubRepo::default());
    let streams = EdgeConnectionRegistry::new();
    let runners = EdgeRunners::new(
        repo.clone(),
        Arc::new(StubGroups::default()),
        streams.clone(),
    );

    let runner = |tenant: &TenantId| {
        let mut edge = make_edge(tenant, &[], "linux");
        edge.capabilities.local_tools.push("runner".into());
        edge
    };
    let ready = runner(&mine);
    let offline = runner(&mine);
    let turned_off = make_edge(&mine, &[], "linux");
    let unregistered = runner(&mine);
    let theirs = runner(&other);
    let teams = runner(&team);
    let mut guards = Vec::new();
    for edge in [&ready, &offline, &turned_off, &theirs, &teams] {
        repo.register(edge).await;
        if edge.node_id != offline.node_id {
            let (sender, _receiver) = tokio::sync::mpsc::channel(1);
            guards.push(streams.register(edge.node_id, sender));
        }
    }
    repo.upsert(&unregistered).await.unwrap();

    assert_eq!(runners.refusal(&mine, ready.node_id).await, None);
    assert_eq!(runners.refusal(&mine, offline.node_id).await, None);
    assert_eq!(runners.refusal(&team, teams.node_id).await, None);

    let refused = |said: Option<String>, why: &str| {
        let said = said.expect(why);
        assert!(said.contains(why), "{said}");
        assert!(said.contains("nothing was started"), "{said}");
        said
    };
    refused(
        runners.refusal(&mine, unregistered.node_id).await,
        "is not registered for builds",
    );
    refused(
        runners.refusal(&mine, turned_off.node_id).await,
        "`cluster.edge.runner: true`",
    );
    refused(
        runners.refusal(&mine, teams.node_id).await,
        "is not an edge host of yours",
    );
    // Another tenant's host reads as one that does not exist.
    let unknown = NodeId::new();
    let not_mine = refused(
        runners.refusal(&mine, theirs.node_id).await,
        "is not an edge host of yours",
    );
    let nowhere = refused(
        runners.refusal(&mine, unknown).await,
        "is not an edge host of yours",
    );
    assert_eq!(
        not_mine.replace(&theirs.node_id.to_string(), "it"),
        nowhere.replace(&unknown.to_string(), "it")
    );
}

/// A run on an edge host, from its start to its steps (zaru ITEM-907).
mod placed {
    use super::*;
    use aegis_orchestrator_core::application::edge::run_placement::{
        RunPlaces, WaitingRuns, EDGE_RUN_MEMBER_INPUT_KEY, HOSTED_INSTEAD_INPUT_KEY,
    };
    use aegis_orchestrator_core::application::git_repo_service::{
        PreparedRepository, RunMount, RunRepositories, RunRepositoryError,
    };
    use aegis_orchestrator_core::application::ports::{StartWorkflowParams, WorkflowEnginePort};
    use aegis_orchestrator_core::application::run_container_step::StepNetworks;
    use aegis_orchestrator_core::application::run_context::TenantRunContexts;
    use aegis_orchestrator_core::application::start_workflow_execution::{
        StandardStartWorkflowExecutionUseCase, StartWorkflowExecutionRequest,
        StartWorkflowExecutionUseCase, StartedWorkflowExecution,
    };
    use aegis_orchestrator_core::application::state_services::ServiceNetworks;
    use aegis_orchestrator_core::application::step_room::{DeclaredStates, RecordedStates};
    use aegis_orchestrator_core::domain::edge::Enrolment;
    use aegis_orchestrator_core::domain::edge_run::{
        ContainerOrder, RunFiles, RunOrder, ServiceNetworkOrder,
    };
    use aegis_orchestrator_core::domain::execution::{ExecutionId, ExecutionStatus};
    use aegis_orchestrator_core::domain::git_repo::RunRepository;
    use aegis_orchestrator_core::domain::iam::{IdentityKind, UserIdentity, ZaruTier};
    use aegis_orchestrator_core::domain::network_policy::NetworkPolicy;
    use aegis_orchestrator_core::domain::repository::{
        WorkflowExecutionRepository, WorkflowRepository,
    };
    use aegis_orchestrator_core::domain::run_start::{RunStarts, StartPhase};
    use aegis_orchestrator_core::domain::runtime::RunEndpoint;
    use aegis_orchestrator_core::domain::workflow::{
        ContainerService, StateName, Workflow, WorkflowExecution,
    };
    use aegis_orchestrator_core::domain::workload_identity_exchange::{
        MachineTokenBinding, WorkloadInitiator,
    };
    use aegis_orchestrator_core::infrastructure::edge::edge_runs::{EdgeHostOrders, EdgeRuns};
    use aegis_orchestrator_core::infrastructure::edge::placed_runs::{
        EdgeRunsHere, PlacedNetworks, RunNetworks,
    };
    use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
    use aegis_orchestrator_core::infrastructure::repositories::postgres_run_starts::InMemoryRunStarts;
    use aegis_orchestrator_core::infrastructure::repositories::{
        InMemoryWorkflowExecutionRepository, InMemoryWorkflowRepository,
    };
    use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;
    use std::time::Duration;
    use uuid::Uuid;

    const PERSON: &str = "6f9619ff-8b86-4011-b42d-00c04fc964ff";

    const MANIFEST: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: ci
  version: "1.0.0"
spec:
  initial_state: CHECK
  states:
    CHECK:
      kind: ContainerRun
      name: check
      image: "docker.io/library/busybox:1"
      command: ["true"]
      volumes:
        - { name: tree, mount_path: /src, read_only: true }
      transitions: []
"#;

    fn workflow(manifest: &str) -> Workflow {
        WorkflowParser::parse_yaml(manifest).expect("the manifest parses")
    }

    /// `manifest` with its step on the runner that `edge` names.
    fn on(manifest: &str, edge: &str) -> String {
        let kind = "kind: ContainerRun\n";
        assert!(manifest.contains(kind));
        let placed = format!("{kind}      placement: edge\n      edge: {edge}\n");
        manifest.replace(kind, &placed)
    }

    fn on_node(manifest: &str, edge: &EdgeDaemon) -> String {
        on(manifest, &format!("{{ node: \"{}\" }}", edge.node_id.0))
    }

    /// A host that is asked nothing: no step of a run runs here.
    struct Unasked;

    #[async_trait]
    impl EdgeHostOrders for Unasked {
        async fn open(&self, _: &Enrolment, _: &RunOrder) -> Result<(), String> {
            unreachable!("no run is opened")
        }
        async fn files(&self, _: &Enrolment, _: &RunFiles) -> Result<(), String> {
            unreachable!("no files are sent")
        }
        async fn run(&self, _: &Enrolment, _: &ContainerOrder) -> Result<(), String> {
            unreachable!("no container is run")
        }
        async fn stop(&self, _: &Enrolment, _: Uuid) -> Result<(), String> {
            Ok(())
        }
        async fn close(&self, _: &Enrolment, _: Uuid) -> Result<(), String> {
            Ok(())
        }
        async fn join(&self, _: &Enrolment, _: &ServiceNetworkOrder) -> Result<(), String> {
            unreachable!("no service is run")
        }
        async fn leave(&self, _: &Enrolment, _: Uuid, _: u32) -> Result<(), String> {
            Ok(())
        }
    }

    fn edge_runs() -> Arc<EdgeRuns> {
        let events = Arc::new(EventBus::new(8));
        Arc::new(EdgeRuns::new(
            Arc::new(Unasked),
            events,
            Duration::from_secs(1),
        ))
    }

    /// A run, the host on its record, and the one it is placed on.
    type Given = (ExecutionId, Option<Uuid>, Option<Uuid>);

    /// A workflow engine that looks at a run's record as it is given the run.
    struct Engine {
        tenant: TenantId,
        executions: Arc<InMemoryWorkflowExecutionRepository>,
        runs: Arc<EdgeRuns>,
        /// Each run it was given.
        given: Mutex<Vec<Given>>,
    }

    #[async_trait]
    impl WorkflowEnginePort for Engine {
        async fn register_workflow(
            &self,
            _: &aegis_orchestrator_core::application::temporal_mapper::TemporalWorkflowDefinition,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn start_workflow(&self, params: StartWorkflowParams<'_>) -> anyhow::Result<String> {
            assert!(!params.input.contains_key(EDGE_RUN_MEMBER_INPUT_KEY));
            assert!(!params.input.contains_key("edge_run_on"));
            assert!(!params.input.contains_key("aegis_started_from"));
            let run = params.execution_id;
            let record = self
                .executions
                .find_by_id_for_tenant(&self.tenant, run)
                .await?
                .expect("the run is saved before the engine has it");
            let placed = self.runs.edge_of(run.0);
            self.given.lock().await.push((run, record.edge_id, placed));
            Ok("temporal-run".to_string())
        }
    }

    /// Every tenant is on the Pro plan.
    struct ProTenants;

    #[async_trait]
    impl TenantRunContexts for ProTenants {
        async fn tenant_context(&self, _: &TenantId) -> Result<String, String> {
            Ok("zaru-pro".to_string())
        }
    }

    /// A server that starts one person's runs, and their machines.
    struct Server {
        mine: TenantId,
        repo: Arc<StubRepo>,
        groups: Arc<StubGroups>,
        streams: EdgeConnectionRegistry,
        workflows: Arc<InMemoryWorkflowRepository>,
        executions: Arc<InMemoryWorkflowExecutionRepository>,
        records: Arc<InMemoryRunStarts>,
        runs: Arc<EdgeRuns>,
        engine: Arc<Engine>,
        starts: Arc<StandardStartWorkflowExecutionUseCase>,
        member: NodeId,
    }

    impl Server {
        fn new() -> Self {
            let mine = TenantId::for_consumer_user(PERSON).unwrap();
            let workflows = Arc::new(InMemoryWorkflowRepository::new());
            let executions = Arc::new(InMemoryWorkflowExecutionRepository::new());
            let runs = edge_runs();
            let engine = Arc::new(Engine {
                tenant: mine.clone(),
                executions: executions.clone(),
                runs: runs.clone(),
                given: Mutex::default(),
            });
            let engine_port: Arc<dyn WorkflowEnginePort> = engine.clone();
            let starts = Arc::new(StandardStartWorkflowExecutionUseCase::new(
                workflows.clone(),
                executions.clone(),
                Arc::new(tokio::sync::RwLock::new(Some(engine_port))),
                Arc::new(EventBus::new(8)),
            ));
            let records = Arc::new(InMemoryRunStarts::default());
            starts.set_run_starts(records.clone());
            starts.set_run_contexts(Arc::new(ProTenants));
            Self {
                mine,
                repo: Arc::new(StubRepo::default()),
                groups: Arc::new(StubGroups::default()),
                streams: EdgeConnectionRegistry::new(),
                workflows,
                executions,
                records,
                runs,
                engine,
                starts,
                member: NodeId::new(),
            }
        }

        /// [`Self::new`], placing runs on the person's machines.
        fn placing() -> Self {
            let server = Self::new();
            server.place();
            server
        }

        fn place(&self) {
            self.starts.set_run_places(RunPlaces {
                runners: self.runners(),
                runs: self.runs.clone(),
                member: self.member,
            });
        }

        /// A machine registered for builds with the labels `tags`.
        async fn runner(&self, tags: &[&str]) -> EdgeDaemon {
            let mut edge = make_edge(&self.mine, tags, "linux");
            edge.capabilities.local_tools.push("runner".into());
            self.repo.register(&edge).await;
            edge
        }

        /// `edge` is on for as long as the answer is held.
        fn connect(&self, edge: &EdgeDaemon) -> impl Drop {
            let (sender, _receiver) = tokio::sync::mpsc::channel(1);
            self.streams.register(edge.node_id, sender)
        }

        async fn start_with(
            &self,
            manifest: String,
            input: serde_json::Value,
        ) -> anyhow::Result<StartedWorkflowExecution> {
            self.start_signed(manifest, input, None).await
        }

        /// Start a run for the workload `signed`, whose token says where the
        /// run's files come from.
        async fn start_signed(
            &self,
            manifest: String,
            input: serde_json::Value,
            signed: Option<WorkloadInitiator>,
        ) -> anyhow::Result<StartedWorkflowExecution> {
            let person = UserIdentity {
                sub: PERSON.to_string(),
                realm_slug: "zaru-consumer".to_string(),
                email: None,
                email_verified: false,
                name: None,
                identity_kind: IdentityKind::ConsumerUser {
                    zaru_tier: ZaruTier::Pro,
                    tenant_id: self.mine.clone(),
                },
            };
            self.start_by(&person, manifest, input, signed).await
        }

        /// [`Self::start_signed`], called by `caller`.
        async fn start_by(
            &self,
            caller: &UserIdentity,
            manifest: String,
            input: serde_json::Value,
            signed: Option<WorkloadInitiator>,
        ) -> anyhow::Result<StartedWorkflowExecution> {
            let mut workflow = workflow(&manifest);
            workflow.tenant_id = self.mine.clone();
            let saved = self.workflows.save_for_tenant(&self.mine, &workflow).await;
            saved.unwrap();
            let request = StartWorkflowExecutionRequest {
                key_scopes: None,
                workflow_id: workflow.id.0.to_string(),
                input,
                blackboard: None,
                version: None,
                tenant_id: Some(self.mine.clone()),
                security_context_name: None,
                intent: None,
                workload_initiator: signed,
                seal_attestation: None,
            };
            self.starts
                .start_execution_for_tenant(&self.mine, request, Some(caller))
                .await
        }

        async fn start(&self, manifest: String) -> anyhow::Result<StartedWorkflowExecution> {
            // Whoever starts a run does not say which member holds it.
            let input = serde_json::json!({ EDGE_RUN_MEMBER_INPUT_KEY: "mine" });
            self.start_with(manifest, input).await
        }

        /// The sentence a start is refused with, nothing of it on record.
        async fn refused(&self, manifest: String, input: serde_json::Value) -> String {
            self.refused_signed(manifest, input, None).await
        }

        async fn refused_signed(
            &self,
            manifest: String,
            input: serde_json::Value,
            signed: Option<WorkloadInitiator>,
        ) -> String {
            let refused = self
                .start_signed(manifest, input, signed)
                .await
                .unwrap_err();
            assert!(self.engine.given.lock().await.is_empty());
            let recorded = self
                .executions
                .list_paginated_for_tenant(&self.mine, 10, 0)
                .await;
            assert!(recorded.unwrap().is_empty());
            let refused = format!("{refused:#}");
            assert!(refused.contains("nothing was started"), "{refused}");
            refused
        }

        async fn record(&self, run: ExecutionId) -> WorkflowExecution {
            let found = self.executions.find_by_id_for_tenant(&self.mine, run).await;
            found.unwrap().expect("the run is on record")
        }

        async fn end(&self, run: ExecutionId, status: ExecutionStatus) {
            let mut record = self.record(run).await;
            record.status = status;
            let saved = self.executions.save_for_tenant(&self.mine, &record).await;
            saved.unwrap();
        }

        fn runners(&self) -> EdgeRunners {
            let (edges, groups) = (self.repo.clone(), self.groups.clone());
            EdgeRunners::new(edges, groups, self.streams.clone())
        }

        /// The edge group `name` of `tenant`: the machines tagged `tag`, and
        /// the `pinned` ones.
        async fn group(
            &self,
            tenant: &TenantId,
            name: &str,
            tag: &str,
            pinned: &[&EdgeDaemon],
        ) -> EdgeGroup {
            let selector = EdgeSelector {
                tags: vec![TagMatch::Has(tag.to_string())],
                ..Default::default()
            };
            self.group_by(tenant, name, selector, pinned).await
        }

        /// [`Self::group`], with the machines that `selector` fits.
        async fn group_by(
            &self,
            tenant: &TenantId,
            name: &str,
            selector: EdgeSelector,
            pinned: &[&EdgeDaemon],
        ) -> EdgeGroup {
            let group = EdgeGroup {
                id: EdgeGroupId::new(),
                tenant_id: tenant.clone(),
                name: name.to_string(),
                selector,
                pinned_members: pinned.iter().map(|edge| edge.node_id).collect(),
                created_by: PERSON.to_string(),
                created_at: Utc::now(),
            };
            self.groups.create(&group).await.unwrap();
            group
        }

        /// What the status of `run` says it waits for.
        async fn waits(&self, run: ExecutionId) -> Option<String> {
            let waiting = WaitingRuns {
                starts: self.records.clone(),
                executions: self.executions.clone(),
                workflows: self.workflows.clone(),
                runners: self.runners(),
            };
            let said = waiting.of(&self.mine, run.0).await?;
            assert!(said["since"].is_string(), "{said}");
            Some(said["sentence"].as_str().expect("a sentence").to_string())
        }

        /// The runs the engine was given.
        async fn given(&self) -> Vec<ExecutionId> {
            let given = self.engine.given.lock().await;
            given.iter().map(|(run, _, _)| *run).collect()
        }
    }

    fn run_of(started: &StartedWorkflowExecution) -> ExecutionId {
        ExecutionId::from_string(&started.execution_id).unwrap()
    }

    /// A run is saved with its host, then placed there, then started. One
    /// that its host cannot run is refused with nothing recorded or started,
    /// and never offered to run hosted.
    #[tokio::test]
    async fn a_run_is_saved_with_its_host_and_then_placed_or_nothing_starts() {
        let server = Server::new();
        let ready = server.runner(&[]).await;
        let _on = server.connect(&ready);

        let input = || serde_json::json!({});
        let refused = server.refused(on_node(MANIFEST, &ready), input()).await;
        assert!(refused.contains("places no run"), "{refused}");
        server.place();

        let instead = |old: &str, new: &str| {
            assert!(MANIFEST.contains(old));
            on_node(&MANIFEST.replace(old, new), &ready)
        };
        let tree = "{ name: tree, mount_path: /src, read_only: true }";
        let command = "command: [\"true\"]";
        for (manifest, why) in [
            (
                instead(tree, "{ name: tree, mount_path: /src }"),
                "read_only: true",
            ),
            (
                instead(
                    command,
                    &format!("{command}\n      registry_credentials: \"secret:ci/registry\""),
                ),
                "credential",
            ),
            (
                instead(
                    command,
                    &format!("{command}\n      artifacts: {{ name: out, paths: [/src/dist] }}"),
                ),
                "artifact",
            ),
            (
                on(MANIFEST, "{ labels: [linux, gpu] }"),
                "the labels linux and gpu",
            ),
        ] {
            let refused = server.refused(manifest, input()).await;
            assert!(refused.contains(why), "{why}: {refused}");
        }

        server.start(on_node(MANIFEST, &ready)).await.unwrap();
        let given = server.engine.given.lock().await.clone();
        let [(run, recorded, placed)] = given.as_slice() else {
            panic!("one run: {given:?}");
        };
        let edge = Some(ready.node_id.0);
        assert_eq!((*recorded, *placed), (edge, edge));
        let record = server.record(*run).await;
        let holder = &record.input[EDGE_RUN_MEMBER_INPUT_KEY];
        assert_eq!(*holder, serde_json::json!(server.member.0));
    }

    /// A step names labels, and its run is on a machine that has all of them.
    #[tokio::test]
    async fn a_run_is_on_a_runner_with_all_of_its_labels() {
        let server = Server::placing();
        let (one, both) = (
            server.runner(&["linux"]).await,
            server.runner(&["linux", "gpu"]).await,
        );
        let _on = (server.connect(&one), server.connect(&both));
        let started = server.start(on(MANIFEST, "{ labels: [linux, gpu] }")).await;
        let run = run_of(&started.unwrap());
        assert_eq!(server.record(run).await.edge_id, Some(both.node_id.0));
        // Whoever names no runner is on our servers.
        let hosted = server.start(MANIFEST.to_string()).await.unwrap();
        assert_eq!(server.record(run_of(&hosted)).await.edge_id, None);
    }

    /// A run whose steps share a volume is placed on a runner. One that keeps
    /// it after the run, or mounts what is no shared volume, is refused before
    /// anything starts.
    #[tokio::test]
    async fn a_run_that_shares_a_volume_is_placed_and_no_other_volume_is() {
        let server = Server::placing();
        let ready = server.runner(&[]).await;
        let _on = server.connect(&ready);
        let tree = "        - { name: tree, mount_path: /src, read_only: true }\n";
        let with = |declared: &str, mounted: &str| {
            let initial = "  initial_state: CHECK\n";
            let mount = format!("{tree}        - {{ name: {mounted}, mount_path: /out }}\n");
            let manifest = MANIFEST
                .replace(initial, &format!("{initial}{declared}"))
                .replace(tree, &mount);
            on_node(&manifest, &ready)
        };
        let shared = |more: &str| {
            format!("  storage:\n    shared_volumes:\n      - {{ name: run-out{more} }}\n")
        };
        let kept = shared(", storage_class: persistent");
        for (manifest, why) in [
            (with(&kept, "run-out"), "kept after its run"),
            (with("", "run-out"), "is not mounted on a runner"),
            (
                with(&shared(""), "repository"),
                "is not mounted on a runner",
            ),
            (
                with(&shared(""), "attachments"),
                "is not mounted on a runner",
            ),
        ] {
            let refused = server.refused(manifest, serde_json::json!({})).await;
            assert!(refused.contains(why), "{why}: {refused}");
        }
        let limited = shared(", size_limit_bytes: 2147483648");
        let started = server.start(with(&limited, "run-out")).await.unwrap();
        let record = server.record(run_of(&started)).await;
        assert_eq!(record.edge_id, Some(ready.node_id.0));
    }

    /// AEGIS cannot see whose files a lane holds, and a fork's code runs on
    /// no team's machine.
    #[tokio::test]
    async fn a_forks_run_and_a_direct_run_on_a_lane_are_refused() {
        let server = Server::placing();
        let ready = server.runner(&[]).await;
        let _on = server.connect(&ready);
        let lane = serde_json::json!({ "trees": [{
            "workspace": "c8b0fadf-176c-418a-a8a4-a148dcf9fd1d",
            "path": "repos/app",
            "lane": "somebody/a-change",
        }] });
        let fork = serde_json::json!({ "carbon_pipeline": { "from_fork": true } });
        for (input, why) in [(fork, "fork"), (lane, "lane")] {
            let refused = server.refused(on_node(MANIFEST, &ready), input).await;
            assert!(refused.contains(why), "{refused}");
        }
    }

    /// The workload of a Carbon Forge run on `run_on`, with what its token
    /// says of a fork.
    fn signed(run_on: &str, from_fork: Option<bool>) -> Option<WorkloadInitiator> {
        let mut src = serde_json::json!({
            "iss": "https://carbonforge.dev",
            "sub": "carbon-forge:instance:i:workspace:w:tree:t:pipeline:ci",
            "run_event": "manual",
            "run_on": run_on,
        });
        if let Some(from_fork) = from_fork {
            src["from_fork"] = serde_json::json!(from_fork);
        }
        Some(WorkloadInitiator {
            binding: MachineTokenBinding {
                id: Uuid::new_v4(),
                revision: 1,
            },
            issuer: Uuid::new_v4(),
            src,
        })
    }

    /// A lane's run is placed only when Carbon Forge signed that its files
    /// are no fork's. A run that another run starts has that run's workload
    /// and an input of its own, which says nothing for it.
    #[tokio::test]
    async fn a_lanes_run_is_placed_only_on_the_signed_word_that_it_is_no_forks() {
        let server = Server::placing();
        let ready = server.runner(&[]).await;
        let _on = server.connect(&ready);
        let placed = || on_node(MANIFEST, &ready);
        let lane = serde_json::json!({ "trees": [{
            "workspace": "c8b0fadf-176c-418a-a8a4-a148dcf9fd1d",
            "path": "repos/app",
            "lane": "somebody/a-change",
        }] });
        let no_tree = serde_json::json!({});
        let says_no = serde_json::json!({ "carbon_pipeline": { "from_fork": false } });
        for from_fork in [None, Some(true)] {
            for input in [&lane, &no_tree, &says_no] {
                let workload = signed("lane", from_fork);
                let refused = server.refused_signed(placed(), input.clone(), workload);
                let refused = refused.await;
                assert!(refused.contains("fork"), "{refused}");
            }
        }
        // What the input says of a fork refuses beside the token.
        let says_fork = serde_json::json!({ "carbon_pipeline": { "from_fork": true } });
        let refused = server
            .refused_signed(placed(), says_fork, signed("lane", Some(false)))
            .await;
        assert!(refused.contains("fork"), "{refused}");

        let edge = Some(ready.node_id.0);
        for workload in [signed("lane", Some(false)), signed("trunk", None)] {
            let started = server.start_signed(placed(), no_tree.clone(), workload);
            let run = run_of(&started.await.unwrap());
            assert_eq!(server.record(run).await.edge_id, edge);
            server.end(run, ExecutionStatus::Completed).await;
        }
    }

    /// A run is a lane's by its token, whatever event it started on, by its
    /// trees, by the lane its input names, or because a lane's run started
    /// it. Each needs Carbon Forge's own token with `run_on: lane` and a
    /// `from_fork` that is `false` and nothing else.
    #[tokio::test]
    async fn a_run_is_a_lanes_however_that_is_said() {
        let server = Server::placing();
        let ready = server.runner(&[]).await;
        let _on = server.connect(&ready);
        let claiming = |name: &str, value: serde_json::Value| {
            let mut workload = signed("lane", Some(false)).unwrap();
            workload.src[name] = value;
            Some(workload)
        };
        let json = |value: &str| serde_json::from_str::<serde_json::Value>(value).unwrap();
        let nothing = || json("{}");
        let mut concluded = signed("lane", None).unwrap();
        concluded.src["run_event"] = json(r#""pipeline.concluded""#);
        let from_a_lane = || json(r#"{ "aegis_started_from": { "as": "lane" } }"#);
        let for_a_lane = || json(r#"{ "carbon_pipeline": { "lane": "a/b" } }"#);
        for (input, workload) in [
            (nothing(), Some(concluded)),
            (nothing(), claiming("from_fork", json(r#""false""#))),
            (nothing(), claiming("run_on", json("null"))),
            (nothing(), claiming("iss", json(r#""https://example.com""#))),
            (for_a_lane(), None),
            (for_a_lane(), signed("trunk", None)),
            (from_a_lane(), None),
            (from_a_lane(), signed("trunk", None)),
        ] {
            let said = format!("{input} {workload:?}");
            let refused = server.refused_signed(on_node(MANIFEST, &ready), input, workload);
            assert!(refused.await.contains("lane"), "{said}");
        }
        let started = server.start_signed(
            on_node(MANIFEST, &ready),
            from_a_lane(),
            signed("lane", Some(false)),
        );
        let run = run_of(&started.await.unwrap());
        let edge = Some(ready.node_id.0);
        assert_eq!(server.record(run).await.edge_id, edge);
    }

    /// A proposed run is a lane's, also where nothing names the lane, so it
    /// is placed on the same signed word.
    #[tokio::test]
    async fn a_proposed_run_that_names_no_lane_is_placed_as_a_lanes_run_is() {
        let server = Server::placing();
        let ready = server.runner(&[]).await;
        let _on = server.connect(&ready);
        let proposed = || serde_json::json!({ "carbon_pipeline": { "proposed": true } });
        for workload in [None, signed("trunk", None), signed("lane", None)] {
            let said = format!("{workload:?}");
            let refused = server.refused_signed(on_node(MANIFEST, &ready), proposed(), workload);
            assert!(refused.await.contains("no fork's"), "{said}");
        }
        let started = server.start_signed(
            on_node(MANIFEST, &ready),
            proposed(),
            signed("lane", Some(false)),
        );
        let run = run_of(&started.await.unwrap());
        let edge = Some(ready.node_id.0);
        assert_eq!(server.record(run).await.edge_id, edge);
    }

    /// A run that a workload starts is placed with that workload on its
    /// record, for its token says where the run's files come from.
    #[tokio::test]
    async fn a_workloads_run_is_placed_with_its_workload_on_record() {
        let server = Server::placing();
        let ready = server.runner(&[]).await;
        let _on = server.connect(&ready);
        let workload = signed("trunk", None).unwrap();
        let caller = workload.identity(&workload.subject(&server.mine), &server.mine);
        let input = || serde_json::json!({});

        let unnamed = server
            .start_by(&caller, on_node(MANIFEST, &ready), input(), None)
            .await;
        let refused = format!("{:#}", unnamed.unwrap_err());
        assert!(refused.contains("workload"), "{refused}");
        assert!(refused.contains("nothing was started"), "{refused}");
        assert!(server.given().await.is_empty());

        let named = server.start_by(
            &caller,
            on_node(MANIFEST, &ready),
            input(),
            Some(workload.clone()),
        );
        let record = server.record(run_of(&named.await.unwrap())).await;
        assert_eq!(record.edge_id, Some(ready.node_id.0));
        assert_eq!(record.workload_initiator, Some(workload));
    }

    /// A start by hand names one machine for all steps of the run, also for a
    /// workflow whose steps name none or only labels.
    #[tokio::test(start_paused = true)]
    async fn a_start_names_one_machine_for_the_whole_run() {
        let server = Server::placing();
        let (one, other) = (
            server.runner(&["linux"]).await,
            server.runner(&["linux"]).await,
        );
        let named = |edge: &EdgeDaemon| {
            let node = edge.node_id.0;
            serde_json::json!({ "edge_run_on": { "node": node } })
        };
        let refused = server.refused(on_node(MANIFEST, &other), named(&one));
        let refused = refused.await;
        assert!(refused.contains("another machine"), "{refused}");
        let refused = server.refused(on(MANIFEST, "{ labels: [gpu] }"), named(&one));
        let refused = refused.await;
        assert!(refused.contains("the label gpu"), "{refused}");

        let _on = (server.connect(&one), server.connect(&other));
        for (manifest, edge) in [
            (MANIFEST.to_string(), &one),
            (on(MANIFEST, "{ labels: [linux] }"), &other),
        ] {
            let started = server.start_with(manifest, named(edge)).await.unwrap();
            let record = server.record(run_of(&started)).await;
            assert_eq!(record.edge_id, Some(edge.node_id.0));
        }
        // Both are busy now, and the run waits for the one it names.
        let waits = server.start_with(MANIFEST.to_string(), named(&one)).await;
        let waits = run_of(&waits.unwrap());
        // Its record says so a moment after the start is answered.
        tokio::time::sleep(Duration::from_secs(30)).await;
        let sentence = server.waits(waits).await.expect("it waits");
        assert!(sentence.contains(&one.node_id.to_string()), "{sentence}");
    }

    /// A workspace has only so many runs that wait on one server. A further
    /// one is refused, and is taken once one of them no longer waits.
    #[tokio::test(start_paused = true)]
    async fn only_so_many_runs_of_a_workspace_wait() {
        let server = Server::placing();
        server.runner(&["linux"]).await;
        let labelled = || on(MANIFEST, "{ labels: [linux] }");
        let mut waiting = Vec::new();
        let refused = loop {
            match server.start(labelled()).await {
                Ok(started) => waiting.push(run_of(&started)),
                Err(refused) => break format!("{refused:#}"),
            }
            assert!(waiting.len() < 200, "no run is refused");
        };
        assert!(refused.contains("nothing was started"), "{refused}");
        assert!(waiting.len() >= 10, "{refused}");
        let recorded = server
            .executions
            .list_paginated_for_tenant(&server.mine, 500, 0)
            .await;
        assert_eq!(recorded.unwrap().len(), waiting.len());
        // A run that needs no runner is not held up by them.
        server.start(MANIFEST.to_string()).await.unwrap();

        server.end(waiting[0], ExecutionStatus::Cancelled).await;
        tokio::time::sleep(Duration::from_secs(60)).await;
        server.start(labelled()).await.unwrap();
    }

    /// A child run is given no machine, so a workflow that starts one whose
    /// steps name a runner is refused, however deep the child is.
    #[tokio::test]
    async fn a_child_whose_steps_name_a_runner_is_refused() {
        let server = Server::placing();
        let ready = server.runner(&[]).await;
        let _on = server.connect(&ready);
        let mut child = workflow(&on_node(MANIFEST, &ready));
        child.tenant_id = server.mine.clone();
        let saved = server.workflows.save_for_tenant(&server.mine, &child).await;
        saved.unwrap();
        let parent = format!(
            r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: parent
  version: "1.0.0"
spec:
  initial_state: CHILD
  states:
    CHILD:
      kind: Subworkflow
      workflow_id: "{}"
      mode: fire_and_forget
      transitions: []
"#,
            child.id.0
        );
        let refused = server.refused(parent, serde_json::json!({})).await;
        assert!(refused.contains("CHILD"), "{refused}");
    }

    /// A run whose runner is off or busy is on record at once, waits, and
    /// starts when the runner is free. One that is cancelled never starts.
    #[tokio::test(start_paused = true)]
    async fn a_run_waits_for_its_runner_and_a_runner_takes_one_run_at_a_time() {
        let server = Server::placing();
        let runner = server.runner(&["linux"]).await;
        let labelled = || on(MANIFEST, "{ labels: [linux] }");
        let look = || tokio::time::sleep(Duration::from_secs(30));

        let first = server.start(labelled()).await.unwrap();
        assert_eq!(first.status, "pending");
        let first = run_of(&first);
        look().await;
        let record = server.record(first).await;
        assert_eq!(
            (record.status, record.edge_id),
            (ExecutionStatus::Pending, None)
        );
        let said = server.records.find(&server.mine, &[first.0]).await.unwrap();
        assert_eq!(said[0].1.phase, StartPhase::WaitingForRunner);
        assert!(server.given().await.is_empty());
        let off = server.waits(first).await.expect("it waits");
        assert!(off.contains("the label linux, which is off"), "{off}");

        let _on = server.connect(&runner);
        look().await;
        assert_eq!(server.given().await, [first]);
        assert_eq!(server.waits(first).await, None);
        let record = server.record(first).await;
        assert_eq!(record.edge_id, Some(runner.node_id.0));

        let cancelled = run_of(&server.start(labelled()).await.unwrap());
        let second = run_of(&server.start(labelled()).await.unwrap());
        look().await;
        assert_eq!(server.given().await, [first], "the runner is busy");
        let busy = server.waits(second).await.expect("it waits");
        assert!(busy.contains("busy with another run"), "{busy}");
        server.end(cancelled, ExecutionStatus::Cancelled).await;
        look().await;
        server.end(first, ExecutionStatus::Completed).await;
        look().await;
        assert_eq!(server.given().await, [first, second]);
        let record = server.record(cancelled).await;
        assert_eq!(
            (record.status, record.edge_id),
            (ExecutionStatus::Cancelled, None)
        );
    }

    /// The key of a run that waits for its runner answers the run as soon as
    /// the start is answered, so a server that ends then starts no second one.
    #[tokio::test]
    async fn the_key_of_a_waiting_run_answers_it() {
        use aegis_orchestrator_core::application::stimulus_router::{
            claim, Claim, InMemoryStimulusReceipts, ReceiptKey, StimulusReceipts,
        };
        let server = Server::placing();
        server.runner(&["linux"]).await;
        let mut waits = workflow(&on(MANIFEST, "{ labels: [linux] }"));
        waits.tenant_id = server.mine.clone();
        let saved = server.workflows.save_for_tenant(&server.mine, &waits).await;
        saved.unwrap();
        let person = UserIdentity {
            sub: PERSON.to_string(),
            realm_slug: "zaru-consumer".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::ConsumerUser {
                zaru_tier: ZaruTier::Pro,
                tenant_id: server.mine.clone(),
            },
        };
        let request = StartWorkflowExecutionRequest {
            key_scopes: None,
            workflow_id: waits.id.0.to_string(),
            input: serde_json::json!({}),
            blackboard: None,
            version: None,
            tenant_id: Some(server.mine.clone()),
            security_context_name: None,
            intent: None,
            workload_initiator: None,
            seal_attestation: None,
        };
        let receipts: Arc<dyn StimulusReceipts> = Arc::new(InMemoryStimulusReceipts::default());
        let key = ReceiptKey {
            tenant_id: server.mine.clone(),
            source: "carbon-forge".to_string(),
            idempotency_key: "k1".to_string(),
        };
        let Claim::Held(hold) = claim(&receipts, None, key.clone()).await.unwrap() else {
            panic!("a new key is held");
        };
        let started = server
            .starts
            .start_held_for_tenant(&server.mine, request, Some(&person), &hold)
            .await
            .unwrap();
        assert_eq!(started.status, "pending");
        assert_eq!(run_of(&started), hold.execution_id());
        let Claim::Answered { execution, .. } = claim(&receipts, None, key).await.unwrap() else {
            panic!("the key does not answer its run");
        };
        assert_eq!(execution, started.execution_id);
    }

    /// A run waits for a day, and then fails; it is never run hosted.
    #[tokio::test(start_paused = true)]
    async fn a_run_whose_runner_is_off_for_a_day_fails() {
        let server = Server::placing();
        server.runner(&["linux"]).await;
        let started = server.start(on(MANIFEST, "{ labels: [linux] }")).await;
        let run = run_of(&started.unwrap());
        let hour = Duration::from_secs(3600);
        tokio::time::sleep(23 * hour).await;
        assert_eq!(server.record(run).await.status, ExecutionStatus::Pending);
        tokio::time::sleep(2 * hour).await;
        assert_eq!(server.record(run).await.status, ExecutionStatus::Failed);
        assert!(server.given().await.is_empty());
    }

    /// A step names an edge group, and its run is on the first member that is
    /// free. A machine of another workspace, one that is not registered for
    /// builds and one outside the group are left out.
    #[tokio::test(start_paused = true)]
    async fn a_run_is_on_a_free_member_of_its_group() {
        let server = Server::placing();
        let tagged = server.runner(&["builds"]).await;
        let pinned = server.runner(&[]).await;
        let outside = server.runner(&["other"]).await;
        let as_runner = |tenant: &TenantId| {
            let mut edge = make_edge(tenant, &["builds"], "linux");
            edge.capabilities.local_tools.push("runner".into());
            edge
        };
        let unregistered = as_runner(&server.mine);
        server.repo.upsert(&unregistered).await.unwrap();
        let theirs = as_runner(&TenantId::new("t-acme".to_string()).unwrap());
        server.repo.register(&theirs).await;
        let all = [&tagged, &pinned, &outside, &unregistered, &theirs];
        let _on = all.map(|edge| server.connect(edge));
        let members = [&pinned, &theirs];
        server
            .group(&server.mine, "builders", "builds", &members)
            .await;

        let grouped = || on(MANIFEST, "{ group: builders }");
        let mut taken = HashSet::new();
        for _ in 0..2 {
            let run = run_of(&server.start(grouped()).await.unwrap());
            taken.insert(server.record(run).await.edge_id);
        }
        let expected = [&tagged, &pinned].map(|edge| Some(edge.node_id.0));
        assert_eq!(taken, HashSet::from(expected));

        // Both members are busy now, and no other machine takes the third.
        let third = run_of(&server.start(grouped()).await.unwrap());
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert_eq!(server.record(third).await.edge_id, None);
        let waits = server.waits(third).await.expect("it waits");
        let group = "a runner of the group \"builders\"";
        assert!(waits.contains(group), "{waits}");
        assert!(waits.contains("busy with another run"), "{waits}");
    }

    /// The sentence on the record of the run `started`, which the engine was
    /// given at once and which is on our servers.
    async fn hosted_at_once(server: &Server, started: StartedWorkflowExecution) -> String {
        assert_eq!(started.status, "running");
        let run = run_of(&started);
        assert!(server.given().await.contains(&run));
        let record = server.record(run).await;
        assert_eq!(record.edge_id, None);
        let why = &record.input[HOSTED_INSTEAD_INPUT_KEY];
        assert!(why["since"].is_string(), "{why}");
        why["sentence"].as_str().expect("a sentence").to_string()
    }

    /// A run that no machine can take starts on our servers at once where its
    /// pipeline allows that, and its record says why. The same run without
    /// that line is refused.
    #[tokio::test]
    async fn a_run_that_no_machine_fits_starts_on_our_servers_at_once() {
        let server = Server::placing();
        let runner = server.runner(&["linux"]).await;
        let unregistered = make_edge(&server.mine, &["builds"], "linux");
        server.repo.upsert(&unregistered).await.unwrap();
        let team = TenantId::new("t-acme".to_string()).unwrap();
        let mut theirs = make_edge(&team, &["gpu"], "linux");
        theirs.capabilities.local_tools.push("runner".into());
        server.repo.register(&theirs).await;
        let _on = [&runner, &unregistered, &theirs].map(|edge| server.connect(edge));
        server.group(&server.mine, "builders", "builds", &[]).await;
        server.group(&team, "theirs", "gpu", &[]).await;

        // The machine that fits is too old to run a service.
        let command = "command: [\"true\"]";
        assert!(MANIFEST.contains(command));
        let image = format!("docker.io/library/postgres@sha256:{}", "b".repeat(64));
        let with_service = MANIFEST.replace(
            command,
            &format!(
                "{command}\n      services:\n        - {{ name: postgres, image: \"{image}\", ports: [5432] }}"
            ),
        );

        let node = |node: Uuid| format!("node: \"{node}\"");
        let none = "registered for builds";
        for (manifest, named, why) in [
            (MANIFEST, "labels: [gpu]".to_string(), none),
            (MANIFEST, node(Uuid::new_v4()), "not an edge host of yours"),
            (
                MANIFEST,
                node(theirs.node_id.0),
                "not an edge host of yours",
            ),
            (
                MANIFEST,
                node(unregistered.node_id.0),
                "does not run containers",
            ),
            (MANIFEST, "group: nobody".to_string(), "no edge group named"),
            (MANIFEST, "group: theirs".to_string(), "no edge group named"),
            (MANIFEST, "group: builders".to_string(), none),
            (
                with_service.as_str(),
                "labels: [linux]".to_string(),
                "runs no services",
            ),
        ] {
            let hosted = on(manifest, &format!("{{ {named}, or_hosted: true }}"));
            let started = server.start(hosted).await;
            let started = started.unwrap_or_else(|error| panic!("{named}: {error:#}"));
            let sentence = hosted_at_once(&server, started).await;
            for said in [why, "started on our servers"] {
                assert!(sentence.contains(said), "{named}: {sentence}");
            }
            assert!(!sentence.contains("five minutes"), "{named}: {sentence}");

            let alone = server.start(on(manifest, &format!("{{ {named} }}"))).await;
            let refused = format!("{:#}", alone.unwrap_err());
            for said in [why, "nothing was started"] {
                assert!(refused.contains(said), "{named}: {refused}");
            }
        }
    }

    /// A server that places no run on a machine keeps a run that our servers
    /// may take.
    #[tokio::test]
    async fn a_server_that_places_no_runs_starts_one_that_may_be_hosted() {
        let server = Server::new();
        let started = server.start(or_hosted()).await.unwrap();
        let sentence = hosted_at_once(&server, started).await;
        assert!(sentence.contains("places no run"), "{sentence}");
    }

    /// What only a machine is not given keeps no run off our servers. A run
    /// that has a machine is refused for it as before.
    #[tokio::test]
    async fn what_a_runner_is_not_given_refuses_only_a_run_that_has_one() {
        let server = Server::placing();
        let tree = "{ name: tree, mount_path: /src, read_only: true }";
        let written = or_hosted().replace(tree, "{ name: tree, mount_path: /src }");
        assert_ne!(written, or_hosted());
        let runner = server.runner(&["linux"]).await;
        let _on = server.connect(&runner);
        let refused = server.refused(written.clone(), serde_json::json!({})).await;
        assert!(refused.contains("read_only: true"), "{refused}");

        server.repo.delete(&runner.node_id).await.unwrap();
        let started = server.start(written).await.unwrap();
        let sentence = hosted_at_once(&server, started).await;
        assert!(sentence.contains("registered for builds"), "{sentence}");
    }

    /// A group that is not there, another workspace's, and one with no
    /// machine registered for builds are refused at once.
    #[tokio::test]
    async fn a_group_without_a_runner_is_refused_at_once() {
        let server = Server::placing();
        let member = make_edge(&server.mine, &["builds"], "linux");
        server.repo.upsert(&member).await.unwrap();
        let _on = server.connect(&member);
        server.group(&server.mine, "builders", "builds", &[]).await;
        let team = TenantId::new("t-acme".to_string()).unwrap();
        server.group(&team, "theirs", "builds", &[&member]).await;
        for (name, why) in [
            ("nobody", "no edge group named \"nobody\""),
            ("theirs", "no edge group named \"theirs\""),
            ("builders", "registered for builds"),
        ] {
            let manifest = on(MANIFEST, &format!("{{ group: {name} }}"));
            let refused = server.refused(manifest, serde_json::json!({})).await;
            assert!(refused.contains(why), "{why}: {refused}");
        }
    }

    /// The members of a group for runs are chosen by their workspace, by tag
    /// or one by one. A group that selects by tools or labels takes no run,
    /// also with a tag or a pinned member beside them; the fleet tools still
    /// find its machines.
    #[tokio::test]
    async fn a_group_that_selects_by_tools_or_labels_takes_no_run() {
        let server = Server::placing();
        let mut machine = server.runner(&["builds"]).await;
        let has = &mut machine.capabilities;
        has.custom_labels.insert("release".into(), "yes".into());
        has.local_tools.push("signer".into());
        server.repo.register(&machine).await;
        let _on = server.connect(&machine);

        let by_label = || EdgeSelector {
            labels: vec![LabelMatch::Exists("release".into())],
            ..Default::default()
        };
        let by_tool = EdgeSelector {
            tools: vec!["signer".into()],
            ..Default::default()
        };
        let with_tag = EdgeSelector {
            tags: vec![TagMatch::Has("builds".into())],
            ..by_label()
        };
        let pinned = [&machine];
        for (name, selector, pinned) in [
            ("labelled", by_label(), &[][..]),
            ("equipped", by_tool, &[][..]),
            ("tagged", with_tag, &[][..]),
            ("pinned", by_label(), &pinned[..]),
        ] {
            let group = server.group_by(&server.mine, name, selector, pinned);
            assert!(group.await.has(&machine), "{name}");
            for more in ["", ", or_hosted: true"] {
                let manifest = on(MANIFEST, &format!("{{ group: {name}{more} }}"));
                let refused = server.refused(manifest, serde_json::json!({})).await;
                for why in [
                    "by tools or labels",
                    "take them out",
                    "tags or pinned members",
                ] {
                    assert!(refused.contains(why), "{name}: {refused}");
                }
            }
        }
    }

    /// A selector counts for runs only when it names a tag that a machine must
    /// have. Without one, a group has the machines it pins, and one that pins
    /// none takes no run; the fleet tools still find every machine it fits.
    #[tokio::test(start_paused = true)]
    async fn a_group_without_a_tag_has_only_its_pinned_members() {
        let by_tag = |tag: TagMatch| EdgeSelector {
            tags: vec![tag],
            ..Default::default()
        };
        let by_system = EdgeSelector {
            os: Some("linux".into()),
            arch: Some("x86_64".into()),
            ..Default::default()
        };
        let by_os = EdgeSelector {
            os: Some("linux".into()),
            ..Default::default()
        };
        for (said, selector) in [
            ("nothing", EdgeSelector::default()),
            ("an operating system", by_os),
            ("a system", by_system),
            (
                "a tag to lack",
                by_tag(TagMatch::NoneOf(vec!["other".into()])),
            ),
            ("no tag in a list", by_tag(TagMatch::AllOf(Vec::new()))),
        ] {
            let server = Server::placing();
            let pinned = server.runner(&[]).await;
            let fits = server.runner(&["builds"]).await;
            let _on = [&pinned, &fits].map(|edge| server.connect(edge));
            let mine = &server.mine;
            let unpinned = server.group_by(mine, "unpinned", selector.clone(), &[]);
            assert!(unpinned.await.has(&fits), "{said}");
            for more in ["", ", or_hosted: true"] {
                let manifest = on(MANIFEST, &format!("{{ group: unpinned{more} }}"));
                let refused = server.refused(manifest, serde_json::json!({})).await;
                for why in ["names no tag", "pins no machine"] {
                    assert!(refused.contains(why), "{said}: {refused}");
                }
            }

            let members = [&pinned];
            server.group_by(mine, "builders", selector, &members).await;
            let grouped = || on(MANIFEST, "{ group: builders }");
            let first = run_of(&server.start(grouped()).await.unwrap());
            let second = run_of(&server.start(grouped()).await.unwrap());
            minutes(1).await;
            let edge = Some(pinned.node_id.0);
            assert_eq!(server.record(first).await.edge_id, edge, "{said}");
            assert_eq!(server.record(second).await.edge_id, None, "{said}");
        }
    }

    /// A machine's system may narrow the tag of a group.
    #[tokio::test(start_paused = true)]
    async fn a_system_narrows_the_tag_of_a_group() {
        let server = Server::placing();
        let mut other = make_edge(&server.mine, &["builds"], "windows");
        other.capabilities.local_tools.push("runner".into());
        server.repo.register(&other).await;
        let linux = server.runner(&["builds"]).await;
        let _on = [&other, &linux].map(|edge| server.connect(edge));
        let selector = EdgeSelector {
            os: Some("linux".into()),
            tags: vec![TagMatch::Has("builds".into())],
            ..Default::default()
        };
        let mine = &server.mine;
        server.group_by(mine, "builders", selector, &[]).await;
        let grouped = || on(MANIFEST, "{ group: builders }");
        let first = run_of(&server.start(grouped()).await.unwrap());
        let second = run_of(&server.start(grouped()).await.unwrap());
        minutes(1).await;
        let edge = Some(linux.node_id.0);
        assert_eq!(server.record(first).await.edge_id, edge);
        assert_eq!(server.record(second).await.edge_id, None);
    }

    /// One look at a run's machines reads once which of them are registered
    /// for builds, however many fit.
    #[tokio::test]
    async fn a_look_reads_the_registrations_of_all_machines_at_once() {
        use aegis_orchestrator_core::domain::runner_choice::run_on;

        let server = Server::placing();
        for _ in 0..3 {
            server.runner(&["builds"]).await;
        }
        let mut unregistered = make_edge(&server.mine, &["builds"], "linux");
        unregistered.capabilities.local_tools.push("runner".into());
        server.repo.upsert(&unregistered).await.unwrap();
        server.group(&server.mine, "builders", "builds", &[]).await;

        let workflow = workflow(&on(MANIFEST, "{ group: builders }"));
        let runs_on = run_on(&workflow.spec, None).unwrap().expect("a runner");
        let runners = server.runners();
        let found = runners.matching(&server.mine, &workflow, &runs_on).await;
        let found = found.unwrap();
        assert_eq!(found.len(), 3);
        let left_out = unregistered.node_id;
        assert!(found.iter().all(|edge| edge.node_id != left_out));
        assert_eq!(*server.repo.registrations_read.lock().await, 1);
    }

    /// A group that cannot be read holds up the runs that name it, and no
    /// others.
    #[tokio::test]
    async fn a_group_that_cannot_be_read_holds_up_no_other() {
        let server = Server::placing();
        let runner = server.runner(&["builds"]).await;
        let _on = server.connect(&runner);
        let mine = &server.mine;
        server.group(mine, "builders", "builds", &[]).await;
        let broken = server.group(mine, "broken", "builds", &[]).await;
        server.groups.unreadable.lock().await.insert(broken.id);

        let input = serde_json::json!({});
        let refused = server.refused(on(MANIFEST, "{ group: broken }"), input);
        let refused = refused.await;
        assert!(refused.contains("could not be read"), "{refused}");
        let started = server.start(on(MANIFEST, "{ group: builders }")).await;
        let record = server.record(run_of(&started.unwrap())).await;
        assert_eq!(record.edge_id, Some(runner.node_id.0));
    }

    /// Two workspaces may each have a group of one name. A run is on a member
    /// of its own workspace's, and waits for one also while the other's is
    /// free.
    #[tokio::test(start_paused = true)]
    async fn a_group_is_the_one_of_the_runs_own_workspace() {
        let server = Server::placing();
        let team = TenantId::new("t-acme".to_string()).unwrap();
        let mut theirs = make_edge(&team, &["builds"], "linux");
        theirs.capabilities.local_tools.push("runner".into());
        server.repo.register(&theirs).await;
        let ours = server.runner(&["builds"]).await;
        let _on = [&theirs, &ours].map(|edge| server.connect(edge));
        server.group(&team, "builders", "builds", &[&theirs]).await;
        server.group(&server.mine, "builders", "builds", &[]).await;

        let grouped = || on(MANIFEST, "{ group: builders }");
        let first = run_of(&server.start(grouped()).await.unwrap());
        let second = run_of(&server.start(grouped()).await.unwrap());
        minutes(1).await;
        let edge = Some(ours.node_id.0);
        assert_eq!(server.record(first).await.edge_id, edge);
        assert_eq!(server.record(second).await.edge_id, None);
    }

    /// A group changes nothing about whose files a run may bring to a runner.
    #[tokio::test]
    async fn a_group_takes_no_forks_lane_and_no_unsigned_proposed_run() {
        let server = Server::placing();
        let runner = server.runner(&["builds"]).await;
        let _on = server.connect(&runner);
        server.group(&server.mine, "builders", "builds", &[]).await;
        let nothing = serde_json::json!({});
        let fork = serde_json::json!({ "carbon_pipeline": { "from_fork": true } });
        let proposed = serde_json::json!({ "carbon_pipeline": { "proposed": true } });
        let grouped = || on(MANIFEST, "{ group: builders }");
        for (input, workload) in [
            (&nothing, signed("lane", Some(true))),
            (&fork, signed("lane", Some(false))),
            (&proposed, signed("lane", None)),
            (&proposed, None),
        ] {
            let said = format!("{input} {workload:?}");
            let refused = server.refused_signed(grouped(), input.clone(), workload);
            assert!(refused.await.contains("fork"), "{said}");
        }
    }

    /// A fork's run, and a lane's of which nobody signed that it is no fork's,
    /// start on our servers at once where the pipeline allows that, also while
    /// a machine that fits is on and free. None of them is given the machine.
    #[tokio::test]
    async fn a_forks_run_starts_on_our_servers_at_once_and_on_no_runner() {
        let server = Server::placing();
        let runner = server.runner(&["linux"]).await;
        let _on = server.connect(&runner);
        let json = |value: &str| serde_json::from_str::<serde_json::Value>(value).unwrap();
        let nothing = json("{}");
        let fork = json(r#"{ "carbon_pipeline": { "from_fork": true } }"#);
        let proposed = json(r#"{ "carbon_pipeline": { "proposed": true } }"#);
        let for_a_lane = json(r#"{ "carbon_pipeline": { "lane": "a/b" } }"#);
        let from_a_lane = json(r#"{ "aegis_started_from": { "as": "lane" } }"#);
        let (forks, unsigned) = ("are a fork's", "signed that the lane is no fork's");
        for (input, workload, why) in [
            (&nothing, signed("lane", Some(true)), forks),
            (&fork, signed("lane", Some(false)), forks),
            (&fork, None, forks),
            (&nothing, signed("lane", None), unsigned),
            (&proposed, signed("lane", None), unsigned),
            (&proposed, None, unsigned),
            (&for_a_lane, None, unsigned),
            (&from_a_lane, None, unsigned),
        ] {
            let said = format!("{input} {workload:?}");
            let started = server.start_signed(or_hosted(), input.clone(), workload);
            let started = started.await;
            let started = started.unwrap_or_else(|error| panic!("{said}: {error:#}"));
            let sentence = hosted_at_once(&server, started).await;
            for part in [why, "started on our servers"] {
                assert!(sentence.contains(part), "{said}: {sentence}");
            }
        }

        // The machine was free all the time, and a member's lane is given it.
        let members = server.start_signed(or_hosted(), nothing, signed("lane", Some(false)));
        let record = server.record(run_of(&members.await.unwrap())).await;
        assert_eq!(record.edge_id, Some(runner.node_id.0));
        assert!(record.input.get(HOSTED_INSTEAD_INPUT_KEY).is_none());
    }

    /// The lane a person names as the run's files is not placed on a machine
    /// either, and is not refused for the machine's sake: what this server has
    /// not is the service that reads the files.
    #[tokio::test]
    async fn a_direct_run_on_a_lanes_files_is_hosted_where_its_pipeline_allows_it() {
        let server = Server::placing();
        let runner = server.runner(&["linux"]).await;
        let _on = server.connect(&runner);
        let lane = serde_json::json!({ "trees": [{
            "workspace": "c8b0fadf-176c-418a-a8a4-a148dcf9fd1d",
            "path": "repos/app",
            "lane": "somebody/a-change",
        }] });
        for workload in [None, signed("lane", Some(false))] {
            let said = format!("{workload:?}");
            let started = server.start_signed(or_hosted(), lane.clone(), workload);
            let error = format!("{:#}", started.await.unwrap_err());
            assert!(!error.contains("run hosted instead"), "{said}: {error}");
        }
        let recorded = server
            .executions
            .list_paginated_for_tenant(&server.mine, 10, 0)
            .await
            .unwrap();
        assert_eq!(recorded.len(), 2);
        for run in recorded {
            assert_eq!(run.edge_id, None);
            let why = &run.input[HOSTED_INSTEAD_INPUT_KEY]["sentence"];
            assert!(
                why.as_str().is_some_and(|why| why.contains("lane")),
                "{why}"
            );
        }
    }

    async fn minutes(count: u64) {
        tokio::time::sleep(Duration::from_secs(60 * count)).await;
    }

    /// Labels, with our servers allowed to take over.
    fn or_hosted() -> String {
        on(MANIFEST, "{ labels: [linux], or_hosted: true }")
    }

    /// A run whose pipeline allows it starts on our servers once none of its
    /// machines was connected for five minutes, and says so. The same run
    /// without that line goes on waiting.
    #[tokio::test(start_paused = true)]
    async fn a_run_starts_on_our_servers_where_its_pipeline_allows_it() {
        let server = Server::placing();
        server.runner(&["linux"]).await;
        let moves = run_of(&server.start(or_hosted()).await.unwrap());
        let stays = server.start(on(MANIFEST, "{ labels: [linux] }")).await;
        let stays = run_of(&stays.unwrap());

        minutes(4).await;
        assert!(server.given().await.is_empty());
        let said = server.waits(moves).await.expect("it waits");
        assert!(said.contains("our servers"), "{said}");
        let said = server.waits(stays).await.expect("it waits");
        assert!(!said.contains("our servers"), "{said}");

        minutes(2).await;
        assert_eq!(server.given().await, [moves]);
        assert_eq!(server.waits(moves).await, None);
        let record = server.record(moves).await;
        assert_eq!(record.edge_id, None);
        let why = &record.input[HOSTED_INSTEAD_INPUT_KEY];
        assert!(why["since"].is_string(), "{why}");
        let sentence = why["sentence"].as_str().expect("a sentence");
        assert!(sentence.contains("the label linux"), "{sentence}");

        // Its steps are given room on a server, and the other's are not.
        let states = RecordedStates {
            executions: server.executions.clone(),
            workflows: server.workflows.clone(),
        };
        for (run, expected) in [(moves, true), (stays, false)] {
            let hosted = states.hosted_instead(&server.mine, run.0).await;
            assert_eq!(hosted, Ok(expected));
        }
        minutes(60).await;
        assert_eq!(server.given().await, [moves]);
        let status = server.record(stays).await.status;
        assert_eq!(status, ExecutionStatus::Pending);
    }

    /// A Carbon pipeline of a workspace that our servers do not run starts on
    /// the workspace's own machine, which uses no room of ours. Our servers do
    /// not take it over where no machine of its own comes on.
    #[tokio::test(start_paused = true)]
    async fn a_pipeline_our_servers_do_not_run_starts_on_its_own_machine_alone() {
        use aegis_orchestrator_core::domain::carbon_pipelines::{
            CarbonPipelines, NOT_RUN_HERE_YET,
        };
        use aegis_orchestrator_core::domain::execution::ExecutionError;
        use aegis_orchestrator_core::domain::node_config::CarbonPipelinesConfig;
        let nobodys = CarbonPipelinesConfig { tenants: vec![] };
        for on_at_all in [true, false] {
            let server = Server::placing();
            let rule = CarbonPipelines::new(Some(&nobodys)).unwrap();
            server.starts.set_carbon_pipelines(rule);
            let runner = server.runner(&["linux"]).await;
            let _on = on_at_all.then(|| server.connect(&runner));
            let pipeline = signed("trunk", Some(false));
            let started = server
                .start_signed(or_hosted(), serde_json::json!({}), pipeline)
                .await;
            let run = run_of(&started.unwrap());
            minutes(6).await;
            let record = server.record(run).await;
            if on_at_all {
                assert_eq!(server.given().await, [run]);
                assert_eq!(record.edge_id, Some(runner.node_id.0));
            } else {
                assert!(server.given().await.is_empty());
                assert_eq!(record.status, ExecutionStatus::Failed);
                let events = server.executions.find_events_by_execution(run, 10, 0);
                let events = events.await.unwrap();
                let why = events.iter().map(|event| &event.payload["error"]);
                let why: Vec<_> = why.collect();
                let refused = ExecutionError::Refused(NOT_RUN_HERE_YET.to_string());
                assert_eq!(why, [refused.to_string().as_str()]);
            }
        }
    }

    /// A machine that is connected and busy is waited for. A run that has a
    /// machine stays on it when the machine is lost, and one that had none
    /// yet is moved then.
    #[tokio::test(start_paused = true)]
    async fn a_busy_runner_is_waited_for_and_a_begun_run_is_not_moved() {
        let server = Server::placing();
        let runner = server.runner(&["linux"]).await;
        let connected = server.connect(&runner);
        let begun = run_of(&server.start(or_hosted()).await.unwrap());
        let waits = run_of(&server.start(or_hosted()).await.unwrap());
        minutes(20).await;
        assert_eq!(server.given().await, [begun]);

        drop(connected);
        minutes(4).await;
        assert_eq!(server.given().await, [begun]);
        minutes(2).await;
        assert_eq!(server.given().await, [begun, waits]);
        let edge = Some(runner.node_id.0);
        assert_eq!(server.record(begun).await.edge_id, edge);
        assert_eq!(server.record(waits).await.edge_id, None);
    }

    /// Machines that cannot be read are not taken for off: the five minutes
    /// begin once they are read again.
    #[tokio::test(start_paused = true)]
    async fn a_group_that_cannot_be_read_does_not_move_its_run() {
        let server = Server::placing();
        server.runner(&["builds"]).await;
        let group = server.group(&server.mine, "builders", "builds", &[]).await;
        let grouped = on(MANIFEST, "{ group: builders, or_hosted: true }");
        let run = run_of(&server.start(grouped).await.unwrap());
        server.groups.unreadable.lock().await.insert(group.id);
        minutes(20).await;
        assert!(server.given().await.is_empty());
        assert_eq!(server.record(run).await.status, ExecutionStatus::Pending);

        server.groups.unreadable.lock().await.clear();
        minutes(4).await;
        assert!(server.given().await.is_empty());
        minutes(3).await;
        assert_eq!(server.given().await, [run]);
    }

    /// A machine that a run was given is its own although the answer was
    /// lost: the run is not moved while the machine is off, and starts there
    /// once it is on.
    #[tokio::test(start_paused = true)]
    async fn a_run_whose_claims_answer_was_lost_is_not_moved() {
        let server = Server::placing();
        let runner = server.runner(&["linux"]).await;
        let run = run_of(&server.start(or_hosted()).await.unwrap());
        minutes(1).await;
        let node = runner.node_id.0;
        let runs = &server.executions;
        let claimed = runs.claim_edge_host(&server.mine, run, node).await;
        assert!(claimed.unwrap());
        minutes(20).await;
        assert!(server.given().await.is_empty());

        let _on = server.connect(&runner);
        minutes(1).await;
        assert_eq!(server.given().await, [run]);
        assert_eq!(server.record(run).await.edge_id, Some(node));
    }

    /// A run that was given a machine fails when the machine is revoked, also
    /// where the answer that gave it was lost. It is not moved.
    #[tokio::test(start_paused = true)]
    async fn a_run_that_was_given_a_machine_is_not_moved_when_it_is_revoked() {
        let server = Server::placing();
        let runner = server.runner(&["linux"]).await;
        let run = run_of(&server.start(or_hosted()).await.unwrap());
        minutes(1).await;
        let node = runner.node_id.0;
        let runs = &server.executions;
        let claimed = runs.claim_edge_host(&server.mine, run, node).await;
        assert!(claimed.unwrap());
        server.repo.delete(&runner.node_id).await.unwrap();
        minutes(10).await;
        assert!(server.given().await.is_empty());
        let status = server.record(run).await.status;
        assert_eq!(status, ExecutionStatus::Failed);
    }

    /// A group is read again for as long as a run waits. Once it is gone, or
    /// has no machine for builds left, the run fails; where its pipeline
    /// allows it, the run starts on our servers then, without the five
    /// minutes. A group that is set up wrongly fails both.
    #[tokio::test(start_paused = true)]
    async fn a_waiting_run_ends_its_wait_once_its_group_has_no_runner() {
        let changes = ["deleted", "selects others", "untagged", "member revoked"];
        let cases = changes.map(|change| [(change, false), (change, true)]);
        for (change, or_hosted) in cases.into_iter().flatten() {
            let server = Server::placing();
            let runner = server.runner(&["builds"]).await;
            let mut group = server.group(&server.mine, "builders", "builds", &[]).await;
            let grouped = on(
                MANIFEST,
                &format!("{{ group: builders, or_hosted: {or_hosted} }}"),
            );
            let run = run_of(&server.start(grouped).await.unwrap());
            minutes(1).await;
            let status = server.record(run).await.status;
            assert_eq!(status, ExecutionStatus::Pending, "{change}");
            match change {
                "deleted" => server.groups.delete(&group.id).await.unwrap(),
                "selects others" => {
                    group.selector.tags = vec![TagMatch::Has("other".into())];
                    server.groups.update(&group).await.unwrap();
                }
                "untagged" => {
                    group.selector = EdgeSelector::default();
                    server.groups.update(&group).await.unwrap();
                }
                _ => server.repo.delete(&runner.node_id).await.unwrap(),
            }
            minutes(1).await;
            if or_hosted && change != "untagged" {
                assert_eq!(server.given().await, [run], "{change}");
                let record = server.record(run).await;
                assert_eq!(record.edge_id, None, "{change}");
                let why = &record.input[HOSTED_INSTEAD_INPUT_KEY]["sentence"];
                let why = why.as_str().expect("a sentence");
                assert!(why.contains("started on our servers"), "{change}: {why}");
                assert!(!why.contains("five minutes"), "{change}: {why}");
                continue;
            }
            let status = server.record(run).await.status;
            assert_eq!(status, ExecutionStatus::Failed, "{change}");
            assert!(server.given().await.is_empty(), "{change}");
        }
    }

    /// Repositories whose preparation goes on until it is let go.
    #[derive(Default)]
    struct HeldPreparation {
        began: tokio::sync::Notify,
        go: tokio::sync::Notify,
    }

    #[async_trait]
    impl RunRepositories for HeldPreparation {
        async fn prepare_for_run(
            &self,
            _: &TenantId,
            _: Option<&str>,
            _: Uuid,
            entries: &[RunRepository],
        ) -> Result<Vec<RunRepository>, RunRepositoryError> {
            self.began.notify_one();
            self.go.notified().await;
            Ok(entries.to_vec())
        }
        async fn mounts_for_run(
            &self,
            _: &TenantId,
            _: Option<&str>,
            _: Uuid,
            _: &[RunRepository],
        ) -> Result<Vec<RunMount>, RunRepositoryError> {
            Ok(Vec::new())
        }
        fn release_run(&self, _: Uuid) {}
        fn take_prepared(&self, _: Uuid) -> Vec<PreparedRepository> {
            Vec::new()
        }
    }

    /// A run's preparation can take minutes. A machine that is unpinned or
    /// revoked meanwhile is not given the run, which fails.
    #[tokio::test]
    async fn a_machine_that_left_its_group_during_the_preparation_gets_no_run() {
        for change in ["none", "unpinned", "revoked"] {
            let server = Server::placing();
            let runner = server.runner(&[]).await;
            let _on = server.connect(&runner);
            let held = Arc::new(HeldPreparation::default());
            server.starts.set_repositories(held.clone());
            let members = [&runner];
            let group =
                server.group_by(&server.mine, "builders", EdgeSelector::default(), &members);
            let mut group = group.await;

            let repositories = serde_json::json!([{ "binding_id": Uuid::new_v4() }]);
            let input = serde_json::json!({ "repositories": repositories });
            let start = server.start_with(on(MANIFEST, "{ group: builders }"), input);
            let changed = async {
                held.began.notified().await;
                match change {
                    "unpinned" => {
                        group.pinned_members.clear();
                        server.groups.update(&group).await.unwrap();
                    }
                    "revoked" => server.repo.delete(&runner.node_id).await.unwrap(),
                    _ => {}
                }
                held.go.notify_one();
            };
            let (started, ()) = tokio::join!(start, changed);
            if change == "none" {
                let run = run_of(&started.unwrap());
                assert_eq!(server.given().await, [run]);
                continue;
            }
            let refused = format!("{:#}", started.unwrap_err());
            assert!(refused.contains("not started"), "{change}: {refused}");
            assert!(server.given().await.is_empty(), "{change}");
            let recorded = server
                .executions
                .list_paginated_for_tenant(&server.mine, 10, 0)
                .await
                .unwrap();
            assert_eq!(recorded.len(), 1, "{change}");
            assert_eq!(recorded[0].status, ExecutionStatus::Failed, "{change}");
        }
    }

    /// Whoever starts a run does not allow what its pipeline does not say:
    /// not with the machine they name, nor by writing that it was done. The
    /// machine a start names is not exchanged for our servers either.
    #[tokio::test(start_paused = true)]
    async fn a_start_cannot_send_a_run_to_our_servers() {
        let server = Server::placing();
        let runner = server.runner(&["linux"]).await;
        let node = runner.node_id.0;
        let allowing = serde_json::json!({ "edge_run_on": { "node": node, "or_hosted": true } });
        let refused = server.refused(MANIFEST.to_string(), allowing).await;
        assert!(refused.contains("names one machine"), "{refused}");

        let named = serde_json::json!({
            "edge_run_on": { "node": node },
            HOSTED_INSTEAD_INPUT_KEY: { "since": "now", "sentence": "mine" },
        });
        let run = run_of(&server.start_with(or_hosted(), named).await.unwrap());
        minutes(10).await;
        assert!(server.given().await.is_empty());
        let record = server.record(run).await;
        assert_eq!(record.status, ExecutionStatus::Pending);
        assert!(record.input.get(HOSTED_INSTEAD_INPUT_KEY).is_none());
    }

    /// Networks that place a step on one of this name.
    struct Named(&'static str);

    #[async_trait]
    impl StepNetworks for Named {
        async fn place_step(
            &self,
            _: Uuid,
            _: &TenantId,
            _: &StateName,
            _: &NetworkPolicy,
        ) -> Result<RunEndpoint, String> {
            Ok(RunEndpoint {
                network: self.0.to_string(),
                address: "10.90.0.3".parse().unwrap(),
                nal_address: "10.90.0.2".parse().unwrap(),
            })
        }
        async fn release_step(&self, _: Uuid, _: &RunEndpoint) {}
    }

    #[async_trait]
    impl ServiceNetworks for Named {
        async fn place_service(
            &self,
            run: Uuid,
            tenant: &TenantId,
            state: &StateName,
            _: &ContainerService,
            _: HashMap<String, std::net::IpAddr>,
        ) -> Result<RunEndpoint, String> {
            self.place_step(run, tenant, state, &NetworkPolicy::deny_all())
                .await
        }
        async fn release_service(&self, _: Uuid, _: &RunEndpoint) {}
        async fn accepts(&self, _: Uuid, _: std::net::SocketAddr) -> Result<(), String> {
            Err(self.0.to_string())
        }
    }

    /// A run placed on an edge host has its steps and services there or
    /// nowhere: a server that does not hold it, after a restart for one,
    /// refuses them.
    #[tokio::test]
    async fn a_placed_run_is_never_run_hosted_instead() {
        let tenant = TenantId::for_consumer_user(PERSON).unwrap();
        let executions = Arc::new(InMemoryWorkflowExecutionRepository::new());
        let host = make_edge(&tenant, &[], "linux").enrolment();
        let edge = host.node_id.0;
        let mut recorded = Vec::new();
        for edge_id in [Some(edge), Some(edge), None] {
            let mut run = WorkflowExecution::new(
                &workflow(MANIFEST),
                ExecutionId::new(),
                serde_json::json!({}),
                "zaru-pro".to_string(),
            );
            run.edge_id = edge_id;
            executions.save_for_tenant(&tenant, &run).await.unwrap();
            recorded.push(run.id.0);
        }
        let [held, lost, hosted] = recorded[..] else {
            unreachable!()
        };
        let runs = edge_runs();
        let here = EdgeRunsHere::default();
        let networks = PlacedNetworks::new(
            Arc::new(Named("hosted")),
            executions,
            here.clone(),
            Box::new(|_| Ok(Arc::new(Named("edge")) as Arc<dyn RunNetworks>)),
        );
        let service: ContainerService = serde_json::from_value(serde_json::json!({
            "name": "postgres", "image": "postgres:17", "ports": [5432],
        }))
        .unwrap();
        let place_service = |run: Uuid| {
            let (networks, tenant, service) = (&networks, &tenant, &service);
            async move {
                let state = StateName::new("CHECK").unwrap();
                let placed = networks
                    .place_service(run, tenant, &state, service, HashMap::new())
                    .await;
                placed.map(|endpoint| endpoint.network)
            }
        };
        let place = |run: Uuid| {
            let (networks, tenant) = (&networks, &tenant);
            async move {
                let state = StateName::new("CHECK").unwrap();
                let placed = networks
                    .place_step(run, tenant, &state, &NetworkPolicy::deny_all())
                    .await;
                placed.map(|endpoint| endpoint.network)
            }
        };
        let refused = |placed: Result<String, String>| {
            let why = placed.expect_err("it is not run");
            assert!(why.contains("not run hosted instead"), "{why}");
        };
        refused(place(held).await);
        assert!(networks.runs_on_hosts().is_empty());

        assert!(here.set(runs.clone()).is_ok());
        runs.place(held, host);
        assert_eq!(networks.runs_on_hosts(), [held], "held before any step");
        assert_eq!(place(held).await, Ok("edge".to_string()));
        assert_eq!(networks.edge_host(held), Some(edge));
        assert_eq!(place(hosted).await, Ok("hosted".to_string()));
        assert_eq!(networks.edge_host(hosted), None);
        refused(place(lost).await);
        assert_eq!(place_service(held).await, Ok("edge".to_string()));
        assert_eq!(place_service(hosted).await, Ok("hosted".to_string()));
        refused(place_service(lost).await);
        let port = "10.90.0.3:5432".parse().unwrap();
        let asked = networks.accepts(held, port).await;
        assert_eq!(asked, Err("edge".to_string()));

        networks.end_run(held).await;
        assert_eq!(runs.edge_of(held), None);
        assert!(networks.runs_on_hosts().is_empty());
        refused(place(held).await);
    }
}

/// Builds a minimal `EdgeDaemon` in `Disconnected` state for selector
/// and tag tests. Caller supplies the tenant, tags, and OS; all other
/// capabilities default to lab-friendly stable values.
fn make_edge(tenant: &TenantId, tags: &[&str], os: &str) -> EdgeDaemon {
    EdgeDaemon {
        node_id: NodeId::new(),
        tenant_id: tenant.clone(),
        public_key: vec![0; 32],
        capabilities: EdgeCapabilities {
            os: os.to_string(),
            arch: "x86_64".into(),
            local_tools: vec!["docker".into()],
            mount_points: vec!["/".into()],
            custom_labels: Default::default(),
            tags: tags.iter().map(|s| s.to_string()).collect(),
        },
        status: NodePeerStatus::Active,
        connection: EdgeConnectionState::Disconnected { since: Utc::now() },
        last_heartbeat_at: None,
        enrolled_at: Utc::now(),
        display_name: String::new(),
    }
}

#[tokio::test]
async fn cross_tenant_revoke_refused() {
    let repo: Arc<dyn EdgeDaemonRepository> = Arc::new(StubRepo::default());
    let registry = EdgeConnectionRegistry::new();
    let svc = RevokeEdgeService::new(repo.clone(), registry);
    let tenant_a = TenantId::new("tenant-a").unwrap();
    let tenant_b = TenantId::new("tenant-b").unwrap();
    let edge = make_edge(&tenant_a, &[], "linux");
    let id = edge.node_id;
    repo.upsert(&edge).await.unwrap();
    let r = svc.revoke(&tenant_b, id).await;
    assert!(
        matches!(r, Err(RevokeEdgeError::NotFound)),
        "expected cross-tenant revoke to fail with NotFound (HTTP 404), \
         got {r:?} — see ADR-083 §4.5–§4.8 / audit 002 findings 4.33/4.37.7"
    );

    // Side-effect check: re-fetch the edge and assert it's still Active
    let persisted = repo.get(&id).await.unwrap().expect("edge still present");
    assert_eq!(
        persisted.status,
        NodePeerStatus::Active,
        "wrong-tenant revoke must not mutate status"
    );
    assert_eq!(
        persisted.tenant_id, tenant_a,
        "wrong-tenant revoke must not mutate tenant"
    );
}

#[tokio::test]
async fn cross_tenant_tag_mutation_refused() {
    let repo: Arc<dyn EdgeDaemonRepository> = Arc::new(StubRepo::default());
    let svc = ManageTagsService::new(repo.clone());
    let tenant_a = TenantId::new("tenant-a").unwrap();
    let tenant_b = TenantId::new("tenant-b").unwrap();
    let edge = make_edge(&tenant_a, &[], "linux");
    let id = edge.node_id;
    repo.upsert(&edge).await.unwrap();

    // add_tags from foreign tenant must surface as NotFound (HTTP 404),
    // not Forbidden (HTTP 403): the latter would leak resource existence
    // to the wrong tenant. See ADR-083 §4.5–§4.8 / audit 002 4.33/4.37.7.
    let r = svc.add_tags(&tenant_b, id, vec!["prod".into()]).await;
    assert!(
        matches!(r, Err(ManageTagsError::NotFound)),
        "expected cross-tenant add_tags to fail with NotFound, got {r:?}"
    );

    // Side-effect check: tags unchanged.
    let persisted = repo.get(&id).await.unwrap().expect("edge still present");
    assert!(
        persisted.capabilities.tags.is_empty(),
        "wrong-tenant add_tags must not mutate tags, got {:?}",
        persisted.capabilities.tags
    );

    // Seed a tag from the right tenant, then attempt remove_tags from foreign tenant.
    svc.add_tags(&tenant_a, id, vec!["prod".into()])
        .await
        .unwrap();
    let r = svc.remove_tags(&tenant_b, id, vec!["prod".into()]).await;
    assert!(
        matches!(r, Err(ManageTagsError::NotFound)),
        "expected cross-tenant remove_tags to fail with NotFound, got {r:?}"
    );

    // Side-effect check: tags still contain "prod".
    let persisted = repo.get(&id).await.unwrap().expect("edge still present");
    assert_eq!(
        persisted.capabilities.tags,
        vec!["prod".to_string()],
        "wrong-tenant remove_tags must not mutate tags"
    );
}

#[tokio::test]
async fn add_remove_tags_round_trip() {
    let repo: Arc<dyn EdgeDaemonRepository> = Arc::new(StubRepo::default());
    let svc = ManageTagsService::new(repo.clone());
    let tenant = TenantId::new("tenant-a").unwrap();
    let edge = make_edge(&tenant, &[], "linux");
    let id = edge.node_id;
    repo.upsert(&edge).await.unwrap();
    let after_add = svc
        .add_tags(&tenant, id, vec!["prod".into(), "db-host".into()])
        .await
        .unwrap();
    assert_eq!(after_add.len(), 2);
    let after_rm = svc
        .remove_tags(&tenant, id, vec!["prod".into()])
        .await
        .unwrap();
    assert_eq!(after_rm, vec!["db-host".to_string()]);
}

#[tokio::test]
async fn group_exists_unique_per_tenant() {
    let repo: Arc<dyn EdgeGroupRepository> = Arc::new(StubGroups::default());
    let svc = ManageGroupsService::new(repo);
    let tenant = TenantId::new("tenant-a").unwrap();
    let _ = svc
        .create(
            tenant.clone(),
            "prod-fleet".into(),
            EdgeSelector::default(),
            vec![],
            "user-1".into(),
        )
        .await
        .unwrap();
    let dup = svc
        .create(
            tenant,
            "prod-fleet".into(),
            EdgeSelector::default(),
            vec![],
            "user-1".into(),
        )
        .await;
    assert!(matches!(
        dup,
        Err(aegis_orchestrator_core::application::edge::manage_groups::ManageGroupError::Exists)
    ));
}

/// A group is made and renamed only with a name that a step can give and that
/// reads as it is written. One that has another name since before is changed
/// in everything else all the same, also when that name is sent along.
#[tokio::test]
async fn a_group_is_named_as_a_step_can_name_it() {
    let list = include_str!("fixtures/edge-group-names.json");
    let list: serde_json::Value = serde_json::from_str(list).unwrap();
    let names = |which: &str| -> Vec<String> {
        let names = list[which].as_array().expect(which).iter();
        names.map(|name| name.as_str().unwrap().into()).collect()
    };
    let repo = Arc::new(StubGroups::default());
    let svc = ManageGroupsService::new(repo.clone());
    let tenant = TenantId::new("tenant-a").unwrap();
    let create = |name: &str| {
        svc.create(
            tenant.clone(),
            name.to_string(),
            EdgeSelector::default(),
            vec![],
            "user-1".into(),
        )
    };
    let mut group = create("builders").await.unwrap();
    let taken = names("taken");
    for name in &taken {
        create(name).await.expect(name);
    }
    for name in names("refused") {
        let made = create(&name).await.map(|_| ());
        let renamed = svc.amend(&tenant, group.id, Some(name.clone()), None, None);
        for refused in [made, renamed.await.map(|_| ())] {
            let refused = refused.expect_err(&name).to_string();
            assert!(refused.contains("can all be seen"), "{name:?}: {refused}");
        }
    }
    assert_eq!(svc.list(&tenant).await.unwrap().len(), taken.len() + 1);

    group.name = "builders ".to_string();
    repo.update(&group).await.unwrap();
    for sent in [None, Some(group.name.clone())] {
        let pinned = vec![NodeId::new()];
        let amended = svc.amend(&tenant, group.id, sent, None, Some(pinned.clone()));
        let amended = amended.await.unwrap();
        assert_eq!(amended.name, group.name);
        assert_eq!(amended.pinned_members, pinned);
    }
}

#[test]
fn selector_matches_compound() {
    let caps = EdgeCapabilities {
        os: "linux".into(),
        arch: "x86_64".into(),
        local_tools: vec!["docker".into()],
        custom_labels: [("region".to_string(), "us".to_string())]
            .into_iter()
            .collect(),
        tags: vec!["prod".into()],
        mount_points: vec![],
    };
    let sel = EdgeSelector {
        os: Some("linux".into()),
        arch: Some("x86_64".into()),
        tools: vec!["docker".into()],
        labels: vec![LabelMatch::Equals("region".into(), "us".into())],
        tags: vec![TagMatch::Has("prod".into())],
    };
    assert!(caps.satisfies(&sel));
}

#[test]
fn selector_rejects_compound_mismatch() {
    let caps = EdgeCapabilities {
        os: "linux".into(),
        arch: "x86_64".into(),
        local_tools: vec!["docker".into()],
        custom_labels: [("region".to_string(), "us".to_string())]
            .into_iter()
            .collect(),
        tags: vec!["prod".into()],
        mount_points: vec![],
    };

    // Wrong OS.
    let sel = EdgeSelector {
        os: Some("windows".into()),
        arch: Some("x86_64".into()),
        tools: vec![],
        labels: vec![],
        tags: vec![],
    };
    assert!(!caps.satisfies(&sel), "wrong os must not satisfy");

    // Missing required tool.
    let sel = EdgeSelector {
        os: Some("linux".into()),
        arch: None,
        tools: vec!["kubectl".into()],
        labels: vec![],
        tags: vec![],
    };
    assert!(
        !caps.satisfies(&sel),
        "absent required tool must not satisfy"
    );

    // Missing required tag.
    let sel = EdgeSelector {
        os: None,
        arch: None,
        tools: vec![],
        labels: vec![],
        tags: vec![TagMatch::Has("staging".into())],
    };
    assert!(
        !caps.satisfies(&sel),
        "missing required tag must not satisfy"
    );

    // Mismatched label value.
    let sel = EdgeSelector {
        os: None,
        arch: None,
        tools: vec![],
        labels: vec![LabelMatch::Equals("region".into(), "eu".into())],
        tags: vec![],
    };
    assert!(
        !caps.satisfies(&sel),
        "mismatched label value must not satisfy"
    );

    // Combined mismatch (compound failure across multiple fields).
    let sel = EdgeSelector {
        os: Some("windows".into()),
        arch: Some("x86_64".into()),
        tools: vec!["kubectl".into()],
        labels: vec![LabelMatch::Equals("region".into(), "us".into())],
        tags: vec![TagMatch::Has("staging".into())],
    };
    assert!(!caps.satisfies(&sel), "combined mismatch must not satisfy");
}

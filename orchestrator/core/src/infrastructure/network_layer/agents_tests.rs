// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Agents on their run's network (AEGIS ADR-169 D9 as amended 2026-12-23;
//! zaru ITEM-905).

use super::agents::{dispatch_address, RunAgentNetworks};
use super::forwarder::CONTROL_SOCKET;
use super::nal::{ContainerBinding, SystemResolver, DISPATCH_PORT};
use super::run::{NalAttachment, RunNetworkLayer, SidecarRuntime};
use super::steps::RunContexts;
use crate::domain::agent::Agent;
use crate::domain::execution::{Execution, ExecutionInput, ExecutionStatus};
use crate::domain::network_decision::{AnyPublicHostGrant, InternalHosts, NetworkCeiling};
use crate::domain::network_event::{NetworkEvent, NetworkEventContext, NetworkEventSink};
use crate::domain::network_layer::{
    RunNetwork, RunNetworkError, RunNetworkKind, RunNetworkProvider, Subnet, SubnetPool,
};
use crate::domain::network_policy::{EgressTarget, NetworkPolicy, PresetCatalog};
use crate::domain::repository::{AgentRepository, ExecutionRepository, WorkflowRepository};
use crate::domain::runtime::{AgentNetworks, AgentPlacement};
use crate::domain::tenant::TenantId;
use crate::domain::workflow::Workflow;
use crate::infrastructure::agent_manifest_parser::AgentManifestParser;
use crate::infrastructure::repositories::{
    InMemoryAgentRepository, InMemoryExecutionRepository, InMemoryWorkflowRepository,
};
use crate::infrastructure::workflow_parser::WorkflowParser;
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

/// A container engine that holds its networks past the process that made
/// them, and refuses to remove one a container is still on.
#[derive(Default)]
struct Engine {
    networks: parking_lot::Mutex<HashMap<String, RunNetwork>>,
    occupied: parking_lot::Mutex<bool>,
}

#[async_trait::async_trait]
impl RunNetworkProvider for Engine {
    async fn create(
        &self,
        execution_id: uuid::Uuid,
        kind: RunNetworkKind,
        subnet: Option<Subnet>,
    ) -> Result<RunNetwork, RunNetworkError> {
        let network = RunNetwork {
            name: RunNetwork::name_of(kind, execution_id),
            execution_id,
            kind,
            subnet,
        };
        self.networks
            .lock()
            .insert(network.name.clone(), network.clone());
        Ok(network)
    }

    async fn left(&self) -> Result<Vec<RunNetwork>, RunNetworkError> {
        Ok(self.networks.lock().values().cloned().collect())
    }

    async fn destroy(&self, network: &RunNetwork) -> Result<(), RunNetworkError> {
        if *self.occupied.lock() {
            return Err(RunNetworkError::Runtime("has active endpoints".to_string()));
        }
        self.networks.lock().remove(&network.name);
        Ok(())
    }

    async fn connect(
        &self,
        _: &RunNetwork,
        _: &str,
        _: Option<Ipv4Addr>,
    ) -> Result<(), RunNetworkError> {
        Ok(())
    }

    async fn disconnect(&self, _: &RunNetwork, _: &str) -> Result<(), RunNetworkError> {
        Ok(())
    }
}

/// A sidecar that opens its control connection and holds it.
#[derive(Default)]
struct HeldSidecars(tokio::sync::Mutex<Vec<tokio::net::UnixStream>>);

#[async_trait::async_trait]
impl SidecarRuntime for HeldSidecars {
    async fn start(
        &self,
        _: uuid::Uuid,
        _: &str,
        _: &str,
        run_dir: &std::path::Path,
        _: &RunNetwork,
        _: &RunNetwork,
    ) -> Result<String, RunNetworkError> {
        let control = tokio::net::UnixStream::connect(run_dir.join(CONTROL_SOCKET))
            .await
            .map_err(|e| RunNetworkError::Runtime(e.to_string()))?;
        self.0.lock().await.push(control);
        Ok("sidecar".to_string())
    }

    async fn remove(&self, _: &str) -> Result<(), RunNetworkError> {
        Ok(())
    }
}

struct NoEvents;

impl NetworkEventSink for NoEvents {
    fn record(&self, _: NetworkEvent) {}
}

/// Every workflow run is one of `workflow`, in the `ci` context.
struct RunsOf(uuid::Uuid);

#[async_trait::async_trait]
impl RunContexts for RunsOf {
    async fn context_of(
        &self,
        _: &TenantId,
        _: uuid::Uuid,
    ) -> Result<(uuid::Uuid, String), String> {
        Ok((self.0, "ci".to_string()))
    }

    async fn any_public_host_grant(
        &self,
        _: &str,
        _: uuid::Uuid,
    ) -> Result<AnyPublicHostGrant, String> {
        Ok(AnyPublicHostGrant::None)
    }
}

struct Node {
    engine: Arc<Engine>,
    layer: Arc<RunNetworkLayer>,
    networks: RunAgentNetworks,
    executions: Arc<InMemoryExecutionRepository>,
    agents: Arc<InMemoryAgentRepository>,
    _run_root: tempfile::TempDir,
}

/// A node whose `ci` context admits any host, and whose `narrow` one admits
/// none.
async fn node(workflow: Option<Workflow>) -> Node {
    node_on(Arc::new(Engine::default()), workflow).await
}

fn sidecar(run_root: &tempfile::TempDir) -> NalAttachment {
    NalAttachment::Sidecar {
        image: "aegis-runtime".to_string(),
        user: "0:0".to_string(),
        run_root: run_root.path().to_path_buf(),
    }
}

fn layer_of(
    engine: Arc<Engine>,
    attachment: NalAttachment,
    internal: InternalHosts,
) -> RunNetworkLayer {
    RunNetworkLayer::new(
        engine,
        Some(Arc::new(HeldSidecars::default())),
        attachment,
        SubnetPool::new(Subnet::parse("10.200.0.0/24").unwrap()).unwrap(),
        Arc::new(SystemResolver),
        internal,
        Arc::new(NoEvents),
    )
}

async fn node_on(engine: Arc<Engine>, workflow: Option<Workflow>) -> Node {
    let run_root = tempfile::tempdir().unwrap();
    let layer = Arc::new(layer_of(
        engine.clone(),
        sidecar(&run_root),
        InternalHosts::default(),
    ));
    layer.set_dispatch("127.0.0.1:8088".parse().unwrap());
    let executions = Arc::new(InMemoryExecutionRepository::new());
    let agents = Arc::new(InMemoryAgentRepository::new());
    let workflows = Arc::new(InMemoryWorkflowRepository::new());
    let mut workflow_id = uuid::Uuid::nil();
    if let Some(workflow) = workflow {
        workflow_id = workflow.id.0;
        workflows
            .save_for_tenant(&TenantId::consumer(), &workflow)
            .await
            .unwrap();
    }
    let networks = RunAgentNetworks::new(
        layer.clone(),
        PresetCatalog::default(),
        HashMap::from([
            ("ci".to_string(), NetworkCeiling::unbounded()),
            ("narrow".to_string(), NetworkCeiling::default()),
        ]),
        Arc::new(RunsOf(workflow_id)),
        executions.clone(),
        agents.clone(),
        workflows,
    );
    Node {
        engine,
        layer,
        networks,
        executions,
        agents,
        _run_root: run_root,
    }
}

impl Node {
    /// Save an agent that may reach `hosts`.
    async fn agent(&self, name: &str, hosts: &[&str]) -> Agent {
        let mut yaml = format!(
            "apiVersion: 100monkeys.ai/v1\nkind: Agent\nmetadata:\n  name: {name}\n  version: \"1.0.0\"\nspec:\n  runtime:\n    language: python\n    version: \"3.11\"\n  task:\n    instruction: \"Work\"\n"
        );
        if !hosts.is_empty() {
            yaml.push_str("  security:\n    network:\n      egress:\n");
            for host in hosts {
                yaml.push_str(&format!(
                    "        - host: {host}\n          ports: [443]\n"
                ));
                // Any host takes ports and nothing else.
                if *host != "\"*\"" {
                    yaml.push_str("          protocol: tls\n");
                }
            }
        }
        let mut agent = Agent::new(AgentManifestParser::parse_yaml(&yaml).unwrap());
        agent.tenant_id = TenantId::consumer();
        self.agents
            .save_for_tenant(&TenantId::consumer(), &agent)
            .await
            .unwrap();
        agent
    }

    async fn save(&self, execution: &Execution) {
        self.executions
            .save_for_tenant(&TenantId::consumer(), execution)
            .await
            .unwrap();
    }

    /// Start an execution of `agent` in `context`, in the workflow run `run`
    /// where one is given.
    async fn start(&self, agent: &Agent, context: &str, run: Option<uuid::Uuid>) -> Execution {
        let mut execution = Execution::new(agent.id, input(run), 1, context.to_string());
        execution.tenant_id = TenantId::consumer();
        self.save(&execution).await;
        execution
    }

    async fn child(&self, agent: &Agent, parent: &Execution) -> Execution {
        let child = Execution::new_child(agent.id, input(None), 1, parent).unwrap();
        self.save(&child).await;
        child
    }

    /// The hosts the agent of `execution` may reach.
    async fn hosts(&self, execution: &Execution) -> Result<Vec<String>, String> {
        Ok(self
            .networks
            .effective(execution.id)
            .await?
            .egress
            .iter()
            .map(|rule| match &rule.target {
                EgressTarget::Host(host) => host.to_string(),
                other => format!("{other:?}"),
            })
            .collect())
    }

    async fn place(&self, execution: &Execution) -> Result<AgentPlacement, String> {
        self.networks.place_agent(execution.id).await
    }

    fn holds(&self, run: uuid::Uuid) -> bool {
        self.engine
            .networks
            .lock()
            .contains_key(&RunNetwork::name_for(run))
    }
}

fn input(workflow_execution_id: Option<uuid::Uuid>) -> ExecutionInput {
    ExecutionInput {
        intent: None,
        input: serde_json::Value::Null,
        workspace_volume_id: None,
        workspace_volume_mount_path: None,
        workspace_remote_path: None,
        workflow_execution_id,
        attachments: Vec::new(),
    }
}

fn workflow(network: &str) -> Workflow {
    WorkflowParser::parse_yaml(&format!(
        "apiVersion: 100monkeys.ai/v1\nkind: Workflow\nmetadata:\n  name: build\n  version: \"1.0.0\"\nspec:\n  initial_state: START\n{network}  states:\n    START:\n      kind: Agent\n      agent: coder\n      input: \"go\"\n      transitions: []\n"
    ))
    .unwrap()
}

fn env<'a>(placement: &'a AgentPlacement, name: &str) -> Option<&'a str> {
    placement
        .env
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

#[tokio::test]
async fn a_standalone_agent_is_placed_on_a_run_network_of_its_own() {
    let node = node(None).await;
    let agent = node.agent("coder", &[]).await;
    let execution = node.start(&agent, "ci", None).await;

    let placed = node.place(&execution).await.unwrap();

    assert_eq!(placed.run, execution.id.0);
    assert_eq!(
        placed.endpoint.network,
        RunNetwork::name_for(execution.id.0)
    );
    assert_eq!(
        env(&placed, "AEGIS_ORCHESTRATOR_URL"),
        Some(format!("http://{}:{DISPATCH_PORT}", placed.endpoint.nal_address).as_str())
    );
    // The bootstrap's own call to the network layer does not go through its
    // proxy, which carries only what the policy admits.
    assert!(env(&placed, "NO_PROXY")
        .unwrap()
        .split(',')
        .any(|host| host == placed.endpoint.nal_address.to_string()));
}

#[tokio::test]
async fn a_workflows_agent_and_its_child_are_placed_on_the_runs_step_network() {
    let node = node(Some(workflow(""))).await;
    let agent = node.agent("coder", &[]).await;
    let run = uuid::Uuid::new_v4();
    let parent = node.start(&agent, "narrow", Some(run)).await;
    let child = node.child(&agent, &parent).await;

    let first = node.place(&parent).await.unwrap();
    let second = node.place(&child).await.unwrap();

    assert_eq!(first.endpoint.network, RunNetwork::name_for(run));
    assert_eq!(second.endpoint.network, RunNetwork::name_for(run));
    assert_ne!(first.endpoint.address, second.endpoint.address);
}

#[tokio::test]
async fn an_agents_policy_is_within_its_workflows_and_its_parents() {
    let network = "  network:\n    egress:\n      - host: a.example.com\n        ports: [443]\n        protocol: tls\n      - host: b.example.com\n        ports: [443]\n        protocol: tls\n";
    let node = node(Some(workflow(network))).await;
    let wide = node
        .agent("wide", &["a.example.com", "b.example.com", "c.example.com"])
        .await;
    let narrow = node.agent("narrow", &["a.example.com"]).await;
    let run = uuid::Uuid::new_v4();

    let parent = node.start(&wide, "ci", Some(run)).await;
    assert_eq!(
        node.hosts(&parent).await.unwrap(),
        ["a.example.com", "b.example.com"],
        "the workflow does not admit c.example.com"
    );

    let parent = node.start(&narrow, "ci", Some(run)).await;
    let child = node.child(&wide, &parent).await;
    assert_eq!(
        node.hosts(&child).await.unwrap(),
        ["a.example.com"],
        "a child is never wider than its parent"
    );
}

#[tokio::test]
async fn a_standalone_agents_policy_is_bounded_by_its_own_context() {
    let node = node(None).await;
    let agent = node.agent("coder", &["a.example.com"]).await;

    let admitted = node.start(&agent, "ci", None).await;
    assert_eq!(node.hosts(&admitted).await.unwrap(), ["a.example.com"]);

    let refused = node.start(&agent, "narrow", None).await;
    let why = node.place(&refused).await.unwrap_err();
    assert!(
        why.contains("a.example.com") && why.contains("narrow"),
        "{why}"
    );
    assert!(!node.holds(refused.id.0), "no network is made for it");
}

#[tokio::test]
async fn an_agent_whose_parent_has_no_record_is_refused() {
    let node = node(None).await;
    let agent = node.agent("coder", &[]).await;
    let mut parent = Execution::new(agent.id, input(None), 1, "ci".to_string());
    parent.tenant_id = TenantId::consumer();
    let child = node.child(&agent, &parent).await;

    let why = node.place(&child).await.unwrap_err();
    assert!(why.contains(&parent.id.0.to_string()), "{why}");
}

/// A run's networks outlive its root while a child still runs, and go with
/// the last container.
#[tokio::test]
async fn a_standalone_runs_networks_go_with_its_last_container() {
    let node = node(None).await;
    let agent = node.agent("coder", &[]).await;
    let mut root = node.start(&agent, "ci", None).await;
    let child = node.child(&agent, &root).await;
    let first = node.place(&root).await.unwrap();
    let second = node.place(&child).await.unwrap();

    // A try that ends does not end the run.
    node.networks.release_agent(&first).await;
    assert!(node.holds(root.id.0));

    root.status = ExecutionStatus::Completed;
    node.save(&root).await;
    node.networks.execution_ended(root.id).await;
    assert!(node.holds(root.id.0), "its child still runs");

    node.networks.release_agent(&second).await;
    assert!(!node.holds(root.id.0));
}

/// The networks an earlier process left keep their subnets until they are
/// removed, so no new run is given a subnet the engine still holds.
#[tokio::test]
async fn networks_left_by_an_earlier_process_are_kept_clear_of_and_then_removed() {
    let engine = Arc::new(Engine::default());
    let before = node_on(engine.clone(), None).await;
    let agent = before.agent("coder", &[]).await;
    let left = before.start(&agent, "ci", None).await;
    let left_at = before.place(&left).await.unwrap();

    let after = node_on(engine.clone(), None).await;
    assert_eq!(after.layer.claim_left().await.unwrap(), 1);
    let agent = after.agent("coder", &[]).await;
    let fresh = after.start(&agent, "ci", None).await;
    let fresh_at = after.place(&fresh).await.unwrap();
    assert_ne!(fresh_at.endpoint.nal_address, left_at.endpoint.nal_address);

    // Its container is still there: the networks stay until a later sweep.
    *engine.occupied.lock() = true;
    after.layer.end_left(left.id.0).await;
    assert!(after.holds(left.id.0));

    *engine.occupied.lock() = false;
    after.layer.end_left(left.id.0).await;
    assert!(!after.holds(left.id.0));
    assert!(after.holds(fresh.id.0), "a running agent's networks stay");
}

/// A cancelled run's networks can still hold an agent's container that is
/// being removed. Their subnets are not given to another run until the
/// networks are gone.
#[tokio::test]
async fn a_network_that_could_not_be_removed_keeps_its_subnet_until_it_is() {
    let node = node(Some(workflow(""))).await;
    let agent = node.agent("coder", &[]).await;
    let run = uuid::Uuid::new_v4();
    let cancelled = node.start(&agent, "ci", Some(run)).await;
    let was_at = node.place(&cancelled).await.unwrap();

    *node.engine.occupied.lock() = true;
    node.layer.end_run(run).await;
    assert!(node.holds(run));

    let next = node.start(&agent, "ci", Some(uuid::Uuid::new_v4())).await;
    let next_at = node.place(&next).await.unwrap();
    assert_ne!(next_at.endpoint.nal_address, was_at.endpoint.nal_address);

    *node.engine.occupied.lock() = false;
    node.layer.end_left(run).await;
    assert!(!node.holds(run));
}

/// The end of a standalone agent's execution may not be heard: the bus drops
/// events for a listener that falls behind.
#[tokio::test]
async fn a_standalone_runs_end_that_was_not_heard_is_found_on_its_record() {
    let node = node(None).await;
    let agent = node.agent("coder", &[]).await;
    let mut ended = node.start(&agent, "ci", None).await;
    let running = node.start(&agent, "ci", None).await;
    let placed = node.place(&ended).await.unwrap();
    node.place(&running).await.unwrap();

    ended.status = ExecutionStatus::Completed;
    node.save(&ended).await;
    node.networks.sweep().await;
    assert!(node.holds(ended.id.0), "its container is still placed");
    node.networks.release_agent(&placed).await;
    assert!(!node.holds(ended.id.0));

    node.networks.sweep().await;
    assert!(node.holds(running.id.0), "a running agent's networks stay");
}

fn open_to_any_host(ports: &str) -> NetworkPolicy {
    serde_yaml::from_str(&format!(
        "egress:\n  - any_public_host: true\n    ports: {ports}\n"
    ))
    .unwrap()
}

/// AEGIS ADR-169, Update of 2026-12-24, items 4 and 5: an agent open to any
/// host is held to what a step is.
#[tokio::test]
async fn an_agent_open_to_any_host_needs_the_nodes_own_addresses() {
    let node = node(None).await;
    let agent = node.agent("open", &["\"*\""]).await;
    let execution = node.start(&agent, "ci", None).await;
    let why = node.place(&execution).await.unwrap_err();
    assert!(why.contains("spec.network_layer.own_addresses"), "{why}");
    assert!(!node.holds(execution.id.0), "no network is made for it");
}

/// The check is the network layer's own, so it holds for every binding,
/// placed or taken up again.
#[tokio::test]
async fn the_layer_binds_no_container_to_an_open_policy_it_would_refuse() {
    let own: std::net::IpAddr = "192.0.2.1".parse().unwrap();
    let named = InternalHosts::default().with_own_addresses([own]);
    for (internal, ports, said) in [
        (InternalHosts::default(), "[443]", "own_addresses"),
        (named, "[443, 22]", "443 and 80, not 22"),
    ] {
        let engine = Arc::new(Engine::default());
        let run_root = tempfile::tempdir().unwrap();
        let layer = layer_of(engine.clone(), sidecar(&run_root), internal);
        let run = uuid::Uuid::new_v4();
        let binding = || ContainerBinding {
            policy: open_to_any_host(ports),
            context: NetworkEventContext {
                tenant_id: TenantId::consumer().as_str().to_string(),
                execution_id: run,
                state_name: None,
                container_role: "any".to_string(),
                workload_identity: None,
            },
            peers: HashMap::new(),
        };
        let steps = RunNetworkKind::Steps;
        let address = Ipv4Addr::new(10, 200, 0, 3);
        for refused in [
            layer
                .place(run, steps, binding(), Duration::ZERO)
                .await
                .map(|_| ()),
            layer
                .place_agent(run, binding(), Duration::ZERO)
                .await
                .map(|_| ()),
            layer.adopt(run, steps, address, binding()).await,
        ] {
            let why = refused.unwrap_err().to_string();
            assert!(why.contains(said), "{why}");
        }
        assert!(engine.networks.lock().is_empty(), "no network is made");
    }
}

/// AEGIS ADR-169, Update of 2026-12-23: an agent runs where the network
/// layer is attached as a sidecar.
#[tokio::test]
async fn an_agent_is_placed_only_where_the_network_layer_is_a_sidecar() {
    let engine = Arc::new(Engine::default());
    let attached = NalAttachment::Container {
        container: "core".to_string(),
    };
    let layer = layer_of(engine.clone(), attached, InternalHosts::default());
    let run = uuid::Uuid::new_v4();
    let binding = ContainerBinding {
        policy: NetworkPolicy::deny_all(),
        context: NetworkEventContext {
            tenant_id: TenantId::consumer().as_str().to_string(),
            execution_id: run,
            state_name: None,
            container_role: "agent".to_string(),
            workload_identity: None,
        },
        peers: HashMap::new(),
    };
    let refused = layer.place_agent(run, binding, Duration::ZERO).await;
    let why = refused.unwrap_err().to_string();
    assert!(why.contains("attach.sidecar"), "{why}");
    assert!(engine.networks.lock().is_empty());
}

#[test]
fn the_dispatch_endpoint_is_dialled_where_the_orchestrator_listens() {
    for (bind, dialled) in [
        ("0.0.0.0", "127.0.0.1:8088"),
        ("127.0.0.1", "127.0.0.1:8088"),
        ("10.1.2.3", "10.1.2.3:8088"),
        ("::", "[::1]:8088"),
        ("localhost", "127.0.0.1:8088"),
    ] {
        assert_eq!(
            dispatch_address(bind, 8088).unwrap(),
            dialled.parse().unwrap(),
            "{bind}"
        );
    }
    assert!(dispatch_address("core.example.com", 8088).is_err());
}

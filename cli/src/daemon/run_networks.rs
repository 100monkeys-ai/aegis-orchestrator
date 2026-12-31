// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The daemon's run network layer (AEGIS ADR-169 D2, D5, D7, D8).
//!
//! A node configures `spec.network_layer`, and every ContainerRun step and
//! every agent of one of its runs is then placed on the run's step network
//! under its policy, bounded by the context recorded on the run. An agent no
//! workflow run started has a run network of its own. A run's networks are
//! removed when the run completes, fails or is cancelled. A node with no
//! `network_layer` refuses every step and every agent at its start, naming
//! why.
//!
//! A run on an edge host has the same network layer, whose networks and
//! sidecar the host makes ([`PlacedNetworks`]).

use std::collections::HashMap;
use std::sync::Arc;

use aegis_orchestrator_core::application::held_runs::{HeldByRuns, HeldRuns};
use aegis_orchestrator_core::application::run_container_step::{
    RunContainerStepUseCase, StepNetworks,
};
use aegis_orchestrator_core::application::state_services::StateServicesUseCase;
use aegis_orchestrator_core::domain::events::{ExecutionEvent, WorkflowEvent};
use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::harness::HarnessRepository;
use aegis_orchestrator_core::domain::network_decision::{InternalHosts, NetworkCeiling};
use aegis_orchestrator_core::domain::network_event::NetworkEventSink;
use aegis_orchestrator_core::domain::network_layer::{Subnet, SubnetPool};
use aegis_orchestrator_core::domain::network_policy::PresetCatalog;
use aegis_orchestrator_core::domain::node_config::{
    NalAttachConfig, NetworkLayerConfig, SecurityContextDefinition,
};
use aegis_orchestrator_core::domain::repository::{
    AgentRepository, ExecutionRepository, WorkflowExecutionRepository, WorkflowRepository,
};
use aegis_orchestrator_core::infrastructure::cluster::run_records_repo::PgRunRecords;
use aegis_orchestrator_core::infrastructure::edge::edge_runs::EdgeRuns;
use aegis_orchestrator_core::infrastructure::edge::placed_runs::{
    EdgeRunsHere, NetworksOfHost, PlacedNetworks, RunNetworks,
};
use aegis_orchestrator_core::infrastructure::event_bus::{
    DomainEvent, EventBus, EventBusError, EventReceiver,
};
use aegis_orchestrator_core::infrastructure::image_build::NoStepNetworks;
use aegis_orchestrator_core::infrastructure::network_layer::agents::RunAgentNetworks;
use aegis_orchestrator_core::infrastructure::network_layer::events::RecordedNetworkEvents;
use aegis_orchestrator_core::infrastructure::network_layer::nal::SystemResolver;
use aegis_orchestrator_core::infrastructure::network_layer::run::{NalAttachment, RunNetworkLayer};
use aegis_orchestrator_core::infrastructure::network_layer::steps::{
    HarnessRunContexts, RecordRunContexts, RunContexts, RunStepNetworks,
};
use aegis_orchestrator_core::infrastructure::network_layer::terminate::NodeTermination;
use aegis_orchestrator_core::infrastructure::network_layer::{
    EngineRunNetworkProvider, EngineSidecars,
};
use aegis_orchestrator_core::infrastructure::runtime::ContainerRuntime;
use aegis_orchestrator_core::infrastructure::seal::signature::SecurityTokenIssuer;
use anyhow::{anyhow, Context, Result};
use bollard::Docker;
use sqlx::{PgPool, Row};
use tracing::{error, info, warn};

/// A workflow run's networks here, with the services and the left containers
/// on them, and its place on an edge host.
struct NetworksOfRuns {
    services: Arc<StateServicesUseCase>,
    steps: Arc<RunContainerStepUseCase>,
    placed: Arc<PlacedNetworks>,
    layer: Arc<RunNetworkLayer>,
}

#[async_trait::async_trait]
impl HeldByRuns for NetworksOfRuns {
    fn what(&self) -> &'static str {
        "networks"
    }

    async fn runs(&self) -> Vec<uuid::Uuid> {
        let mut runs = self.layer.held_runs().await;
        for run in self.placed.runs_on_hosts() {
            if !runs.contains(&run) {
                runs.push(run);
            }
        }
        runs
    }

    /// In the order of a run's end: what is on a network goes before it.
    async fn free(&self, run: uuid::Uuid) {
        self.steps.end_run(run).await;
        self.services.stop_run(run).await;
        self.placed.end_run(run).await;
        // Where the run was on an edge host, its agents' network is here.
        self.layer.end_run(run).await;
    }
}

/// The image a sidecar runs when the node names none: the orchestrator's
/// own published image of this build (AEGIS ADR-169 D8).
pub fn default_sidecar_image() -> String {
    image_of_build(crate::daemon::handlers::daemon_release::BUILD_COMMIT)
}

/// The published image of the build made from `commit`: CI tags one
/// `sha-<7 hex>` for each commit it publishes. A build that names no commit is
/// a release's binary or a local one, and has the image of its version.
fn image_of_build(commit: Option<&str>) -> String {
    let tag = match commit.and_then(|commit| commit.get(..7)) {
        Some(commit) => format!("sha-{commit}"),
        None => env!("CARGO_PKG_VERSION").to_string(),
    };
    format!("ghcr.io/100monkeys-ai/aegis-runtime:{tag}")
}

/// The image that holds a networked image build's namespace (AEGIS ADR-174
/// D5): the node's sidecar image, or the orchestrator's own where the node
/// names none.
pub fn build_network_image(config: Option<&NetworkLayerConfig>) -> String {
    match config.map(|config| &config.attach) {
        Some(NalAttachConfig::Sidecar {
            image: Some(image), ..
        }) => image.clone(),
        _ => default_sidecar_image(),
    }
}

/// Each configured context's network ceiling, by name; a context with no
/// `network` has the ceiling that admits no egress.
pub fn ceilings_of(
    contexts: Option<&Vec<SecurityContextDefinition>>,
) -> HashMap<String, NetworkCeiling> {
    contexts
        .into_iter()
        .flatten()
        .map(|context| {
            (
                context.name.clone(),
                context.network.clone().unwrap_or_default(),
            )
        })
        .collect()
}

/// The node's own CA bundle, which the network layer trusts an upstream by
/// beside the Mozilla roots (D3): the file `SSL_CERT_FILE` names, else the
/// distribution's. A bundle the node names and cannot read is an error; a
/// node with none has the Mozilla roots alone.
fn node_ca_bundle() -> Result<Option<Vec<u8>>> {
    if let Some(path) = std::env::var_os("SSL_CERT_FILE") {
        let path = std::path::PathBuf::from(path);
        return std::fs::read(&path)
            .map(Some)
            .with_context(|| format!("reading SSL_CERT_FILE {}", path.display()));
    }
    Ok([
        "/etc/ssl/certs/ca-certificates.crt",
        "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
    ]
    .iter()
    .find_map(|path| std::fs::read(path).ok()))
}

/// The user a sidecar runs as, so it can open the run directory's sockets,
/// which only the orchestrator's user may (0700, 0600) and which a sidecar
/// with every capability dropped cannot override:
/// - a containerised orchestrator (`containerised`): its own uid and gid,
///   which are already the engine's (zaru ITEM-1792: the core pod runs the
///   runtime as 10000);
/// - a host-process orchestrator under a rootless engine: root in that
///   engine's namespace, which is the orchestrator's own user on the host;
/// - elsewhere: the orchestrator's own uid and gid.
pub fn sidecar_user_for(containerised: bool, rootless: bool, uid: u32, gid: u32) -> String {
    if rootless && !containerised {
        "0:0".to_string()
    } else {
        format!("{uid}:{gid}")
    }
}

/// Whether this process runs in a container: Podman writes
/// `/run/.containerenv` into every container, Docker `/.dockerenv`.
fn containerised() -> bool {
    std::path::Path::new("/run/.containerenv").exists()
        || std::path::Path::new("/.dockerenv").exists()
}

async fn sidecar_user(docker: &Docker) -> String {
    let rootless = docker
        .info()
        .await
        .ok()
        .and_then(|info| info.security_options)
        .is_some_and(|options| options.iter().any(|o| o.contains("rootless")));
    // SAFETY: getuid and getgid cannot fail and touch no memory.
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    sidecar_user_for(containerised(), rootless, uid, gid)
}

/// Log each grant row naming a context the node does not configure: it
/// grants nothing (ADR-169, Update of 2026-12-19 on where the grants live).
async fn report_unknown_grant_contexts(
    pool: &PgPool,
    ceilings: &HashMap<String, NetworkCeiling>,
) -> Result<()> {
    let rows = sqlx::query(
        "SELECT context_name, workflow_id, granted_by FROM network_any_public_host_grants \
         ORDER BY context_name, workflow_id",
    )
    .fetch_all(pool)
    .await
    .context("reading network_any_public_host_grants")?;
    for row in rows {
        let context: String = row.get("context_name");
        if ceilings.contains_key(&context) {
            continue;
        }
        let workflow: uuid::Uuid = row.get("workflow_id");
        let granted_by: String = row.get("granted_by");
        warn!(
            context = %context,
            workflow_id = %workflow,
            granted_by = %granted_by,
            "An any_public_host grant names security context {context}, which this node does \
             not configure; it grants nothing"
        );
    }
    Ok(())
}

/// The subnets a network layer of `config` gives its runs.
fn subnet_pool(config: &NetworkLayerConfig) -> Result<SubnetPool> {
    let pool = Subnet::parse(&config.subnet_pool).and_then(SubnetPool::new);
    pool.map_err(|e| anyhow!("spec.network_layer.subnet_pool: {e}"))
}

fn internal_hosts(config: &NetworkLayerConfig) -> InternalHosts {
    InternalHosts::new(&config.internal_hosts)
        .with_own_addresses(config.own_addresses.iter().copied())
}

/// Where the sockets of the runs on edge hosts are: beside those of this
/// node's own runs, where it has any.
fn edge_run_root(config: &NetworkLayerConfig) -> std::path::PathBuf {
    match &config.attach {
        NalAttachConfig::Sidecar { run_root, .. } => std::path::Path::new(run_root).join("edge"),
        NalAttachConfig::Container { .. } => std::env::temp_dir().join("aegis-edge-runs"),
    }
}

/// The network layer of the runs on edge host `edge`, whose networks and
/// sidecars are made by orders through `runs`. Each host has its own, so a
/// slow one holds up no other's runs, and hosts share no subnets. Its events
/// go to `events`, as this node's own do.
fn edge_run_layer(
    config: &NetworkLayerConfig,
    runs: Arc<EdgeRuns>,
    edge: uuid::Uuid,
    events: Arc<dyn NetworkEventSink>,
) -> Result<RunNetworkLayer> {
    Ok(RunNetworkLayer::new(
        runs.clone(),
        Some(runs),
        // The image and the user are the host's own choice.
        NalAttachment::Sidecar {
            image: String::new(),
            user: String::new(),
            run_root: edge_run_root(config).join(edge.simple().to_string()),
        },
        subnet_pool(config)?,
        Arc::new(SystemResolver),
        internal_hosts(config),
        events,
    ))
}

/// The node's run network layer, from `config`, on the engine `docker` asks.
/// `engine_socket` is that engine's Unix socket, where the node names one.
/// Its events go to `events` (D11).
pub async fn run_network_layer(
    config: &NetworkLayerConfig,
    docker: Docker,
    engine_socket: Option<&str>,
    events: Arc<dyn NetworkEventSink>,
) -> Result<Arc<RunNetworkLayer>> {
    let pool = subnet_pool(config)?;
    let (attachment, sidecars) = match &config.attach {
        NalAttachConfig::Container { container } => (
            NalAttachment::Container {
                container: container.clone(),
            },
            None,
        ),
        NalAttachConfig::Sidecar { image, run_root } => (
            NalAttachment::Sidecar {
                image: image.clone().unwrap_or_else(default_sidecar_image),
                user: sidecar_user(&docker).await,
                run_root: run_root.into(),
            },
            Some(Arc::new(EngineSidecars::new(docker.clone()))
                as Arc<
                    dyn aegis_orchestrator_core::infrastructure::network_layer::run::SidecarRuntime,
                >),
        ),
    };
    let provider = EngineRunNetworkProvider::new(docker).with_podman_api(
        engine_socket.map(|path| path.strip_prefix("unix://").unwrap_or(path).into()),
    );
    // Said at the start; each run network is refused on its own as well, so an
    // engine updated later is taken without a restart.
    if let Err(e) = provider.check_engine().await {
        warn!(error = %e, "No container step can start on this node's container engine");
    }
    Ok(Arc::new(RunNetworkLayer::new(
        Arc::new(provider),
        sidecars,
        attachment,
        pool,
        Arc::new(SystemResolver),
        internal_hosts(config),
        events,
    )))
}

/// What the node's agents are placed with.
pub struct Agents {
    pub runtime: Arc<ContainerRuntime>,
    pub executions: Arc<dyn ExecutionRepository>,
    pub agents: Arc<dyn AgentRepository>,
    /// The orchestrator's own REST listener, whose dispatch endpoint the
    /// network layer serves them.
    pub dispatch: std::net::SocketAddr,
}

/// Give `steps` and `agents` the node's run network layer, and end each run's
/// networks when it ends. Nothing with no `network_layer`. A run that `edge_runs` has
/// on an edge host is given its networks there. Answers the step networks an
/// image build's `RUN` containers join (AEGIS ADR-174 D5), always this node's
/// own: with no `network_layer`, none, so only a build with no network runs.
#[allow(clippy::too_many_arguments)]
pub async fn wire(
    config: Option<&NetworkLayerConfig>,
    contexts: Option<&Vec<SecurityContextDefinition>>,
    docker: Docker,
    engine_socket: Option<&str>,
    db: Option<&PgPool>,
    executions: Arc<dyn WorkflowExecutionRepository>,
    workflows: Arc<dyn WorkflowRepository>,
    harnesses: Arc<dyn HarnessRepository>,
    event_bus: &EventBus,
    steps: &Arc<RunContainerStepUseCase>,
    services: &Arc<StateServicesUseCase>,
    edge_runs: &EdgeRunsHere,
    agents: Agents,
    seal: Arc<SecurityTokenIssuer>,
) -> Result<Arc<dyn StepNetworks>> {
    // AEGIS ADR-169 D8: no network layer, no step and no agent.
    let Some(config) = config else {
        warn!(
            "spec.network_layer is not configured: every agent and every ContainerRun step on \
             this node is refused at its start"
        );
        return Ok(Arc::new(NoStepNetworks));
    };
    if matches!(config.attach, NalAttachConfig::Container { .. }) {
        error!(
            "spec.network_layer.attach is not a sidecar: every agent on this node is refused at \
             its start"
        );
    }
    // D11: each event of the network layer is published on the event bus, and
    // stored in `network_events` where the node has a database.
    let events: Arc<dyn NetworkEventSink> =
        Arc::new(RecordedNetworkEvents::new(event_bus.clone(), db.cloned()));
    let layer = run_network_layer(config, docker, engine_socket, events.clone()).await?;
    layer.set_dispatch(agents.dispatch);
    // zaru ITEM-1946: the networks of runs the last process did not end are
    // on the engine still, so none of their subnets is given to another run.
    match layer.claim_left().await {
        Ok(0) => {}
        Ok(runs) => info!(
            runs,
            "Run networks left by the last process are kept for their runs"
        ),
        Err(e) => {
            warn!(error = %e, "Run networks left by the last process could not be read; they are read again before a run is given networks")
        }
    }
    // A `tls: terminate` rule's secret is read as a step's own is (D3, AEGIS
    // ADR-172 D3).
    // D12: a host of `seal_audiences` is told which run a request comes from,
    // in an attestation `seal` signs.
    let termination = NodeTermination::new(node_ca_bundle()?.as_deref(), steps.run_secrets())
        .map_err(|e| anyhow!("the network layer's TLS termination: {e}"))?
        .with_seal_audiences(&config.seal_audiences, seal);
    layer.set_termination(termination.clone());
    let presets = PresetCatalog::with_operator(&config.presets)
        .map_err(|e| anyhow!("spec.network_layer.presets: {e}"))?;
    let ceilings = ceilings_of(contexts);
    if config.own_addresses.is_empty() {
        let mut open: Vec<&str> = ceilings
            .iter()
            .filter(|(_, ceiling)| ceiling.allow_any_public_host)
            .map(|(name, _)| name.as_str())
            .collect();
        open.sort_unstable();
        if !open.is_empty() {
            error!(
                contexts = ?open,
                "allow_any_public_host is not in force: spec.network_layer.own_addresses names \
                 no address, so every step and agent open to any public host is refused"
            );
        }
    }
    if let Some(pool) = db {
        report_unknown_grant_contexts(pool, &ceilings).await?;
    }
    let run_contexts: Arc<dyn RunContexts> = Arc::new(HarnessRunContexts::new(
        Arc::new(RecordRunContexts::new(
            executions.clone(),
            workflows.clone(),
            db.cloned(),
        )),
        harnesses,
    ));
    // D9: an agent runs on this node, so its network is here also where its
    // run's steps are on an edge host.
    let agent_networks = Arc::new(RunAgentNetworks::new(
        layer.clone(),
        presets.clone(),
        ceilings.clone(),
        run_contexts.clone(),
        agents.executions,
        agents.agents,
        workflows,
    ));
    agents.runtime.set_agent_networks(agent_networks.clone());
    let hosted = Arc::new(
        RunStepNetworks::new(
            layer.clone(),
            presets.clone(),
            ceilings.clone(),
            run_contexts.clone(),
        )
        .with_state_peers(services.peers()),
    );
    let image_builds: Arc<dyn StepNetworks> = hosted.clone();
    // DEC-117 clause 10: a run on an edge host is under the same policy, its
    // networks made there. What a process that has since died left of such
    // runs here is sockets alone.
    let _ = std::fs::remove_dir_all(edge_run_root(config));
    let on_host: NetworksOfHost = {
        let (here, config, peers) = (edge_runs.clone(), config.clone(), services.peers());
        Box::new(move |edge| {
            let runs = here
                .get()
                .ok_or("this server holds no run on an edge host")?;
            let layer = edge_run_layer(&config, runs.clone(), edge, events.clone())
                .map_err(|e| e.to_string())?;
            layer.set_termination(termination.clone());
            let networks = RunStepNetworks::new(
                Arc::new(layer),
                presets.clone(),
                ceilings.clone(),
                run_contexts.clone(),
            )
            .with_state_peers(peers.clone());
            Ok(Arc::new(networks) as Arc<dyn RunNetworks>)
        })
    };
    let networks = Arc::new(PlacedNetworks::new(
        hosted,
        executions,
        edge_runs.clone(),
        on_host,
    ));
    steps.set_step_networks(networks.clone());
    // A container state's services sit on the run's service network
    // (ADR-169, Update of 2026-12-19, where a service is declared).
    services.set_service_networks(networks.clone());
    let services = services.clone();
    // What no step comes back for is removed at its time limit. The first
    // sweep waits its turn, so that this node's harness children are taken up
    // before it.
    {
        let steps = steps.clone();
        let agent_networks = agent_networks.clone();
        tokio::spawn(async move {
            let every = aegis_orchestrator_core::application::git_repo_service::RECONCILE_EVERY;
            loop {
                tokio::time::sleep(every).await;
                steps.sweep_left().await;
                agent_networks.sweep().await;
            }
        });
    }
    let mut executions_ended = RunEnds::of_executions(event_bus);
    tokio::spawn(async move {
        while let Some(execution) = executions_ended.next().await {
            agent_networks.execution_ended(ExecutionId(execution)).await;
        }
    });
    // An end this node did not hear is found on the run's record. Harness
    // children and image builds have networks too and end their own: only
    // workflow runs are asked about.
    if let Some(pool) = db {
        HeldRuns::new(
            Arc::new(PgRunRecords::of_workflow_runs(pool.clone())),
            Arc::new(NetworksOfRuns {
                services: services.clone(),
                steps: steps.clone(),
                placed: networks.clone(),
                layer: layer.clone(),
            }),
        )
        .compare_periodically();
    }
    let ended_steps = steps.clone();
    let mut ends = RunEnds::of(event_bus);
    tokio::spawn(async move {
        while let Some(run) = ends.next().await {
            // A step of the run still in progress here ends with it, and a
            // step asked for afterwards is refused. A step's container the
            // last process left is removed too.
            let ended = ended_steps.end_run(run).await;
            if ended > 0 {
                info!(execution_id = %run, ended, "a run's steps in progress are ended at its end");
            }
            // A service the worker did not stop, its run cancelled or its
            // worker gone, is removed before its network.
            let removed = services.stop_run(run).await;
            if removed > 0 {
                info!(execution_id = %run, removed, "a run's services are removed at its end");
            }
            networks.end_run(run).await;
            // Where the run was on an edge host, its agents' network is here.
            layer.end_run(run).await;
        }
    });
    info!("Run network layer initialized");
    Ok(image_builds)
}

/// The ends of workflow runs, or of agent executions, those that peers relay
/// included: a run's steps and its end can be on different nodes (AEGIS
/// ADR-152 D3).
struct RunEnds {
    events: EventReceiver,
    /// The run that an event says has ended.
    ended: fn(&DomainEvent) -> Option<uuid::Uuid>,
}

impl RunEnds {
    fn of(event_bus: &EventBus) -> Self {
        Self {
            events: event_bus.subscribe_cluster_wide(),
            ended: |event| match event {
                DomainEvent::Workflow(
                    WorkflowEvent::WorkflowExecutionCompleted { execution_id, .. }
                    | WorkflowEvent::WorkflowExecutionFailed { execution_id, .. }
                    | WorkflowEvent::WorkflowExecutionCancelled { execution_id, .. },
                ) => Some(execution_id.0),
                _ => None,
            },
        }
    }

    fn of_executions(event_bus: &EventBus) -> Self {
        Self {
            events: event_bus.subscribe_cluster_wide(),
            ended: |event| match event {
                DomainEvent::Execution(
                    ExecutionEvent::ExecutionCompleted { execution_id, .. }
                    | ExecutionEvent::ExecutionFailed { execution_id, .. }
                    | ExecutionEvent::ExecutionCancelled { execution_id, .. }
                    | ExecutionEvent::ExecutionTimedOut { execution_id, .. },
                ) => Some(execution_id.0),
                _ => None,
            },
        }
    }

    /// The next one that ended; `None` once the bus is closed.
    async fn next(&mut self) -> Option<uuid::Uuid> {
        loop {
            match self.events.recv().await {
                Ok(event) => {
                    if let Some(run) = (self.ended)(&event) {
                        return Some(run);
                    }
                }
                Err(EventBusError::Lagged(_) | EventBusError::Empty) => {}
                Err(_) => return None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{sidecar_user_for, RunEnds};
    use aegis_orchestrator_core::domain::agent::AgentId;
    use aegis_orchestrator_core::domain::events::{ExecutionEvent, WorkflowEvent};
    use aegis_orchestrator_core::domain::execution::ExecutionId;
    use aegis_orchestrator_core::infrastructure::event_bus::{DomainEvent, EventBus, EventOrigin};

    /// AEGIS ADR-152 D3: a run's steps and its end can be on different nodes,
    /// so a node hears the ends its peers relay as it hears its own.
    #[tokio::test]
    async fn a_run_s_end_is_heard_from_this_node_and_from_a_peer() {
        let bus = EventBus::new(16);
        let mut ends = RunEnds::of(&bus);
        let (here, there) = (ExecutionId::new(), ExecutionId::new());
        let end = |execution_id| WorkflowEvent::WorkflowExecutionCancelled {
            execution_id,
            cancelled_at: chrono::Utc::now(),
        };
        bus.publish_workflow_event(end(here));
        bus.publish_relayed(
            DomainEvent::Workflow(end(there)),
            EventOrigin {
                node_id: uuid::Uuid::new_v4(),
                incarnation: 1,
                seq: 1,
            },
        );
        drop(bus);
        assert_eq!(ends.next().await, Some(here.0));
        assert_eq!(ends.next().await, Some(there.0));
        assert_eq!(ends.next().await, None, "the bus is closed");
    }

    /// An agent that no workflow run started has a run network of its own,
    /// which goes at its execution's end.
    #[tokio::test]
    async fn an_execution_s_end_is_heard_apart_from_a_workflow_run_s() {
        let bus = EventBus::new(16);
        let mut runs = RunEnds::of(&bus);
        let mut executions = RunEnds::of_executions(&bus);
        let (run, execution) = (ExecutionId::new(), ExecutionId::new());
        bus.publish_workflow_event(WorkflowEvent::WorkflowExecutionCancelled {
            execution_id: run,
            cancelled_at: chrono::Utc::now(),
        });
        bus.publish_execution_event(ExecutionEvent::ExecutionCancelled {
            execution_id: execution,
            agent_id: AgentId::new(),
            reason: None,
            cancelled_at: chrono::Utc::now(),
        });
        drop(bus);
        assert_eq!(runs.next().await, Some(run.0));
        assert_eq!(runs.next().await, None);
        assert_eq!(executions.next().await, Some(execution.0));
        assert_eq!(executions.next().await, None);
    }

    /// AEGIS ADR-169 D8: the sidecar is this build's own image. CI publishes
    /// one for each commit of `main` as `sha-<7 hex>`, while the version in
    /// Cargo.toml stays that of the last release, whose image can lack
    /// `nal-forward` (zaru ITEM-907).
    #[test]
    fn a_sidecar_s_image_is_the_one_published_for_this_build() {
        let image = |tag: &str| format!("ghcr.io/100monkeys-ai/aegis-runtime:{tag}");
        let commit = "90b17c8c0123456789abcdef0123456789abcdef";
        assert_eq!(super::image_of_build(Some(commit)), image("sha-90b17c8"));
        // A release's binary and a local build carry no commit.
        for none in [None, Some("")] {
            assert_eq!(
                super::image_of_build(none),
                image(env!("CARGO_PKG_VERSION"))
            );
        }
    }

    /// zaru ITEM-1792: a containerised orchestrator (the core pod's runtime
    /// runs as uid 10000) makes the run directory 0700 and its sockets 0600
    /// as its own uid, so its sidecar, which drops every capability, runs as
    /// that same uid and gid, not as root of a rootless engine's namespace.
    #[test]
    fn a_containerised_orchestrator_s_sidecar_runs_as_its_own_user() {
        assert_eq!(sidecar_user_for(true, true, 10000, 10000), "10000:10000");
        assert_eq!(sidecar_user_for(true, false, 10000, 10000), "10000:10000");
    }

    /// A host-process orchestrator under a rootless engine is root in that
    /// engine's namespace; elsewhere it is its own uid and gid.
    #[test]
    fn a_host_process_orchestrator_s_sidecar_runs_as_it_does_in_the_engine() {
        assert_eq!(sidecar_user_for(false, true, 1001, 1001), "0:0");
        assert_eq!(sidecar_user_for(false, false, 1001, 1002), "1001:1002");
    }
}

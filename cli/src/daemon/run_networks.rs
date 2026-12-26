// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The daemon's run network layer (AEGIS ADR-169 D2, D5, D7, D8).
//!
//! A node configures `spec.network_layer`, and every ContainerRun step of
//! one of its runs is then placed on the run's step network under its
//! policy, bounded by the context recorded on the run. A run's networks
//! are removed when the run completes, fails or is cancelled. A node with
//! no `network_layer` gives its steps no network layer, and every step is
//! refused at its start, naming why.

use std::collections::HashMap;
use std::sync::Arc;

use aegis_orchestrator_core::application::run_container_step::{
    RunContainerStepUseCase, StepNetworks,
};
use aegis_orchestrator_core::application::state_services::StateServicesUseCase;
use aegis_orchestrator_core::domain::events::WorkflowEvent;
use aegis_orchestrator_core::domain::harness::HarnessRepository;
use aegis_orchestrator_core::domain::network_decision::{InternalHosts, NetworkCeiling};
use aegis_orchestrator_core::domain::network_event::{NetworkEvent, NetworkEventSink};
use aegis_orchestrator_core::domain::network_layer::{Subnet, SubnetPool};
use aegis_orchestrator_core::domain::network_policy::PresetCatalog;
use aegis_orchestrator_core::domain::node_config::{
    NalAttachConfig, NetworkLayerConfig, SecurityContextDefinition,
};
use aegis_orchestrator_core::domain::repository::{
    WorkflowExecutionRepository, WorkflowRepository,
};
use aegis_orchestrator_core::infrastructure::event_bus::{
    DomainEvent, EventBus, EventBusError, EventReceiver,
};
use aegis_orchestrator_core::infrastructure::image_build::NoStepNetworks;
use aegis_orchestrator_core::infrastructure::network_layer::nal::SystemResolver;
use aegis_orchestrator_core::infrastructure::network_layer::run::{NalAttachment, RunNetworkLayer};
use aegis_orchestrator_core::infrastructure::network_layer::steps::{
    HarnessRunContexts, RecordRunContexts, RunStepNetworks,
};
use aegis_orchestrator_core::infrastructure::network_layer::terminate::NodeTermination;
use aegis_orchestrator_core::infrastructure::network_layer::{
    EngineRunNetworkProvider, EngineSidecars,
};
use anyhow::{anyhow, Context, Result};
use bollard::Docker;
use sqlx::{PgPool, Row};
use tracing::{error, info, warn};

/// The image a sidecar runs when the node names none: the orchestrator's
/// own published image at this build's version.
pub fn default_sidecar_image() -> String {
    format!(
        "ghcr.io/100monkeys-ai/aegis-runtime:{}",
        env!("CARGO_PKG_VERSION")
    )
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

/// The network layer's events, logged (D11's record is the bus and
/// `network_events`; each event is also a log line).
struct LoggedNetworkEvents;

impl NetworkEventSink for LoggedNetworkEvents {
    fn record(&self, event: NetworkEvent) {
        let context = event.context();
        info!(
            kind = event.kind(),
            tenant_id = %context.tenant_id,
            execution_id = %context.execution_id,
            state_name = ?context.state_name,
            container_role = %context.container_role,
            event = ?event,
            "network layer event"
        );
    }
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

/// The node's run network layer, from `config`, on the engine `docker` asks.
/// `engine_socket` is that engine's Unix socket, where the node names one.
pub async fn run_network_layer(
    config: &NetworkLayerConfig,
    docker: Docker,
    engine_socket: Option<&str>,
) -> Result<Arc<RunNetworkLayer>> {
    let pool = SubnetPool::new(
        Subnet::parse(&config.subnet_pool)
            .map_err(|e| anyhow!("spec.network_layer.subnet_pool: {e}"))?,
    )
    .map_err(|e| anyhow!("spec.network_layer.subnet_pool: {e}"))?;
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
    Ok(Arc::new(RunNetworkLayer::new(
        Arc::new(EngineRunNetworkProvider::new(docker).with_podman_api(
            engine_socket.map(|path| path.strip_prefix("unix://").unwrap_or(path).into()),
        )),
        sidecars,
        attachment,
        pool,
        Arc::new(SystemResolver),
        InternalHosts::new(&config.internal_hosts)
            .with_own_addresses(config.own_addresses.iter().copied()),
        Arc::new(LoggedNetworkEvents),
    )))
}

/// Give `steps` the node's run network layer, and end each run's networks
/// when it ends. Nothing with no `network_layer`. Answers the step networks
/// an image build's `RUN` containers join (AEGIS ADR-174 D5): with no
/// `network_layer`, none, so only a build with no network runs.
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
) -> Result<Arc<dyn StepNetworks>> {
    // AEGIS ADR-169 D8: no network layer, no step.
    let Some(config) = config else {
        warn!(
            "spec.network_layer is not configured: every ContainerRun step on this node is \
             refused at its start"
        );
        return Ok(Arc::new(NoStepNetworks));
    };
    let layer = run_network_layer(config, docker, engine_socket).await?;
    // zaru ITEM-1946: the networks of runs the last process did not end are
    // on the engine still, so none of their subnets is given to another run.
    match layer.claim_left().await {
        Ok(0) => {}
        Ok(runs) => info!(
            runs,
            "Run networks left by the last process are kept for their runs"
        ),
        Err(e) => {
            warn!(error = %e, "Run networks left by the last process could not be read; a new run may be refused their subnets")
        }
    }
    // A `tls: terminate` rule's secret is read as a step's own is (D3, AEGIS
    // ADR-172 D3).
    layer.set_termination(
        NodeTermination::new(node_ca_bundle()?.as_deref(), steps.run_secrets())
            .map_err(|e| anyhow!("the network layer's TLS termination: {e}"))?,
    );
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
                 no address, so every step open to any public host is refused"
            );
        }
    }
    if let Some(pool) = db {
        report_unknown_grant_contexts(pool, &ceilings).await?;
    }
    let networks = Arc::new(
        RunStepNetworks::new(
            layer.clone(),
            presets,
            ceilings,
            Arc::new(HarnessRunContexts::new(
                Arc::new(RecordRunContexts::new(executions, workflows, db.cloned())),
                harnesses,
            )),
        )
        .with_state_peers(services.peers()),
    );
    steps.set_step_networks(networks.clone());
    let image_builds: Arc<dyn StepNetworks> = networks.clone();
    // A container state's services sit on the run's service network
    // (ADR-169, Update of 2026-12-19, where a service is declared).
    services.set_service_networks(networks);
    let services = services.clone();
    // What no step comes back for is removed at its time limit. The first
    // sweep waits its turn, so that this node's harness children are taken up
    // before it.
    {
        let steps = steps.clone();
        tokio::spawn(async move {
            let every = aegis_orchestrator_core::application::git_repo_service::RECONCILE_EVERY;
            loop {
                tokio::time::sleep(every).await;
                steps.sweep_left().await;
            }
        });
    }
    let ended_steps = steps.clone();
    let mut ends = RunEnds::of(event_bus);
    tokio::spawn(async move {
        while let Some(run) = ends.next().await {
            // A service the worker did not stop, its run cancelled or its
            // worker gone, is removed before its network.
            let removed = services.stop_run(run).await;
            if removed > 0 {
                info!(execution_id = %run, removed, "a run's services are removed at its end");
            }
            // So is a step's container the last process left.
            ended_steps.remove_left_of(run).await;
            layer.end_run(run).await;
        }
    });
    info!("Run network layer initialized");
    Ok(image_builds)
}

/// The ends of workflow runs, those that peers relay included: a run's
/// steps and its end can be on different nodes (AEGIS ADR-152 D3).
struct RunEnds(EventReceiver);

impl RunEnds {
    fn of(event_bus: &EventBus) -> Self {
        Self(event_bus.subscribe_cluster_wide())
    }

    /// The next run that ended; `None` once the bus is closed.
    async fn next(&mut self) -> Option<uuid::Uuid> {
        loop {
            match self.0.recv().await {
                Ok(DomainEvent::Workflow(
                    WorkflowEvent::WorkflowExecutionCompleted { execution_id, .. }
                    | WorkflowEvent::WorkflowExecutionFailed { execution_id, .. }
                    | WorkflowEvent::WorkflowExecutionCancelled { execution_id, .. },
                )) => return Some(execution_id.0),
                Ok(_) | Err(EventBusError::Lagged(_)) | Err(EventBusError::Empty) => continue,
                Err(_) => return None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{sidecar_user_for, RunEnds};
    use aegis_orchestrator_core::domain::events::WorkflowEvent;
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

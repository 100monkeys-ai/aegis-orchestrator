// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A run's steps on its step network (AEGIS ADR-169 D2, D5, D8).
//!
//! When a step is placed, its declared policy has its presets expanded and
//! is bounded by its run's context. That context is the one recorded on
//! the run's workflow execution, never one a request names. The step is
//! then given an address on the run's step network and bound to the
//! effective policy before its container starts.

use super::nal::ContainerBinding;
use super::run::RunNetworkLayer;
use crate::application::run_container_step::StepNetworks;
use crate::application::state_services::{ServiceNetworks, StatePeers};
use crate::domain::network_decision::{AnyPublicHostGrant, NetworkCeiling};
use crate::domain::network_event::NetworkEventContext;
use crate::domain::network_layer::RunNetworkKind;
use crate::domain::network_policy::{NetworkPolicy, PresetCatalog};
use crate::domain::runtime::RunEndpoint;
use crate::domain::tenant::TenantId;
use crate::domain::workflow::{ContainerService, StateName};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};

/// The bound of a state that declares no `timeout` (AEGIS ADR-015, Update of
/// 2026-12-19), as the Temporal worker applies it.
const STATE_TIMEOUT_DEFAULT: Duration = Duration::from_secs(3600);

/// The most a step's wait for an address ends before its state's bound.
const ADDRESS_WAIT_MARGIN: Duration = Duration::from_secs(60);

/// How long a step waits for an address on its run's step network: its
/// state's timeout less a tenth, at most [`ADDRESS_WAIT_MARGIN`], so the
/// state fails with the sentence naming the capacity and not with its own
/// timeout.
fn address_wait(state_timeout: Option<Duration>) -> Duration {
    let bound = state_timeout.unwrap_or(STATE_TIMEOUT_DEFAULT);
    bound - (bound / 10).min(ADDRESS_WAIT_MARGIN)
}

/// What a run's record says of its context (D2, Update of 2026-12-19).
#[async_trait::async_trait]
pub trait RunContexts: Send + Sync {
    /// The workflow and the security context of the workflow run `run`, as
    /// its record holds them.
    async fn context_of(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
    ) -> Result<(uuid::Uuid, String), String>;
    /// Whether a row of `network_any_public_host_grants` pairs `context`
    /// with `workflow_id`.
    async fn any_public_host_grant(
        &self,
        context: &str,
        workflow_id: uuid::Uuid,
    ) -> Result<AnyPublicHostGrant, String>;
    /// The `timeout` that `state` declares in the workflow the run was
    /// started with; `None` when it declares none.
    async fn state_timeout(
        &self,
        _tenant_id: &TenantId,
        _run: uuid::Uuid,
        _state: &StateName,
    ) -> Result<Option<Duration>, String> {
        Ok(None)
    }
}

/// [`StepNetworks`] over the node's run network layer.
pub struct RunStepNetworks {
    layer: Arc<RunNetworkLayer>,
    presets: PresetCatalog,
    /// Each configured context's ceiling, by name. A context the node does
    /// not configure admits no egress.
    ceilings: HashMap<String, NetworkCeiling>,
    contexts: Arc<dyn RunContexts>,
    /// Each running state's services: a step's peers (AEGIS ADR-169,
    /// Update of 2026-12-19, where a service is declared).
    peers: Arc<StatePeers>,
}

impl RunStepNetworks {
    /// The running states' services every step of theirs may reach.
    pub fn with_state_peers(mut self, peers: Arc<StatePeers>) -> Self {
        self.peers = peers;
        self
    }

    pub fn new(
        layer: Arc<RunNetworkLayer>,
        presets: PresetCatalog,
        ceilings: HashMap<String, NetworkCeiling>,
        contexts: Arc<dyn RunContexts>,
    ) -> Self {
        Self {
            layer,
            presets,
            ceilings,
            contexts,
            peers: Arc::new(StatePeers::new()),
        }
    }

    /// How long a step of `state` waits for an address. A timeout that
    /// cannot be read is the default one.
    async fn address_wait_of(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        state: &StateName,
    ) -> Duration {
        let declared = self
            .contexts
            .state_timeout(tenant_id, run, state)
            .await
            .unwrap_or_else(|error| {
                warn!(execution_id = %run, state = %state, error = %error, "a state's timeout could not be read; its step waits for an address as under the default");
                None
            });
        address_wait(declared)
    }

    /// `declared` as the step runs under it: presets expanded, then bounded
    /// by the run's context.
    pub async fn effective(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        declared: &NetworkPolicy,
    ) -> Result<NetworkPolicy, String> {
        let (expanded, expansions) = declared.expand_presets(&self.presets)?;
        for expansion in &expansions {
            info!(run = %run, preset = %expansion.preset, hosts = ?expansion.hosts, "a step's preset is expanded");
        }
        if expanded.egress.is_empty() {
            return Ok(expanded);
        }
        let (workflow_id, context) = self.contexts.context_of(tenant_id, run).await?;
        let ceiling = self.ceilings.get(&context).cloned().unwrap_or_default();
        let granted = self
            .contexts
            .any_public_host_grant(&context, workflow_id)
            .await?;
        let bounded = ceiling.bound(&context, granted, &expanded)?;
        self.layer
            .check_termination(tenant_id, run, &bounded)
            .await?;
        Ok(bounded)
    }

    /// What a step of `state` is bound to: `declared` as its run's context
    /// bounds it, and its state's services as its peers.
    async fn step_binding(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        state: &StateName,
        declared: &NetworkPolicy,
    ) -> Result<ContainerBinding, String> {
        Ok(ContainerBinding {
            policy: self.effective(tenant_id, run, declared).await?,
            context: NetworkEventContext {
                tenant_id: tenant_id.as_str().to_string(),
                execution_id: run,
                state_name: Some(state.as_str().to_string()),
                container_role: "step".to_string(),
                workload_identity: None,
            },
            peers: self.peers.of(run, state),
        })
    }
}

/// Refuse a `tls: terminate` rule of a container that is not given the run's
/// CA, so could verify no terminated host (D3).
fn refuse_termination(declared: &NetworkPolicy, what: &str) -> Result<(), String> {
    match declared.terminate_rule() {
        Some(rule) => Err(format!(
            "egress rule {rule} cannot be served: {what} is not given the run's CA, so it takes no tls: terminate rule"
        )),
        None => Ok(()),
    }
}

#[async_trait::async_trait]
impl StepNetworks for RunStepNetworks {
    async fn place_step(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        state: &StateName,
        declared: &NetworkPolicy,
    ) -> Result<RunEndpoint, String> {
        let binding = self.step_binding(run, tenant_id, state, declared).await?;
        let wait = self.address_wait_of(tenant_id, run, state).await;
        let placement = self
            .layer
            .place(run, RunNetworkKind::Steps, binding, wait)
            .await
            .map_err(|e| e.to_string())?;
        Ok(RunEndpoint {
            network: placement.network,
            address: placement.address,
            nal_address: placement.nal_address,
        })
    }

    async fn release_step(&self, run: uuid::Uuid, endpoint: &RunEndpoint) {
        self.layer.release(run, endpoint.address).await;
    }

    async fn run_ca(&self, run: uuid::Uuid, endpoint: &RunEndpoint) -> Option<String> {
        self.layer.run_ca(run, endpoint.address).await
    }

    async fn place_build(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        state: &StateName,
        declared: &NetworkPolicy,
    ) -> Result<RunEndpoint, String> {
        // The state's policy, bounded by the run's context, as a step's
        // (AEGIS ADR-174 D5); a build has no services, so no peers.
        refuse_termination(declared, "an image build")?;
        let policy = self.effective(tenant_id, run, declared).await?;
        let binding = ContainerBinding {
            policy,
            context: NetworkEventContext {
                tenant_id: tenant_id.as_str().to_string(),
                execution_id: run,
                state_name: Some(state.as_str().to_string()),
                container_role: "image build".to_string(),
                workload_identity: None,
            },
            peers: HashMap::new(),
        };
        let wait = self.address_wait_of(tenant_id, run, state).await;
        let placement = self
            .layer
            .place(run, RunNetworkKind::Steps, binding, wait)
            .await
            .map_err(|e| e.to_string())?;
        Ok(RunEndpoint {
            network: placement.network,
            address: placement.address,
            nal_address: placement.nal_address,
        })
    }

    async fn adopt_step(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        state: &StateName,
        declared: &NetworkPolicy,
        endpoint: &RunEndpoint,
    ) -> Result<(), String> {
        let binding = self.step_binding(run, tenant_id, state, declared).await?;
        self.layer
            .adopt(run, RunNetworkKind::Steps, endpoint.address, binding)
            .await
            .map_err(|e| e.to_string())
    }

    async fn end_run(&self, run: uuid::Uuid) {
        self.layer.end_run(run).await;
    }

    async fn left_runs(&self) -> Vec<uuid::Uuid> {
        self.layer.left_runs()
    }

    async fn hold_left(
        &self,
        run: uuid::Uuid,
        addresses: &[std::net::Ipv4Addr],
    ) -> Result<(), String> {
        self.layer
            .hold_left(run, addresses)
            .await
            .map_err(|e| e.to_string())
    }

    async fn end_left(&self, run: uuid::Uuid) {
        self.layer.end_left(run).await;
    }
}

#[async_trait::async_trait]
impl ServiceNetworks for RunStepNetworks {
    async fn place_service(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        state: &StateName,
        service: &ContainerService,
        peers: HashMap<String, std::net::IpAddr>,
    ) -> Result<RunEndpoint, String> {
        // A service has no egress of its own unless it declares one (D6),
        // and what it declares is bounded by the run's context, as a step's.
        let declared = service
            .network
            .clone()
            .unwrap_or_else(NetworkPolicy::deny_all);
        refuse_termination(&declared, "a service")?;
        let policy = self.effective(tenant_id, run, &declared).await?;
        let binding = ContainerBinding {
            policy,
            context: NetworkEventContext {
                tenant_id: tenant_id.as_str().to_string(),
                execution_id: run,
                state_name: Some(state.as_str().to_string()),
                container_role: format!("service {}", service.name),
                workload_identity: None,
            },
            peers,
        };
        let placement = self
            .layer
            .place(run, RunNetworkKind::Services, binding, Duration::ZERO)
            .await
            .map_err(|e| e.to_string())?;
        Ok(RunEndpoint {
            network: placement.network,
            address: placement.address,
            nal_address: placement.nal_address,
        })
    }

    async fn release_service(&self, run: uuid::Uuid, endpoint: &RunEndpoint) {
        self.layer.release(run, endpoint.address).await;
    }

    async fn accepts(&self, run: uuid::Uuid, address: std::net::SocketAddr) -> Result<(), String> {
        self.layer
            .probe(run, address)
            .await
            .map_err(|e| e.to_string())
    }
}

/// [`RunContexts`] of a node that also runs harness children (AEGIS ADR-172
/// D1): a harness child's run is the child itself, under the context its
/// record holds, and any other run is `runs`'s. No workflow is a harness
/// child's, so no `any_public_host` grant names it.
pub struct HarnessRunContexts {
    runs: Arc<dyn RunContexts>,
    harnesses: Arc<dyn crate::domain::harness::HarnessRepository>,
}

impl HarnessRunContexts {
    pub fn new(
        runs: Arc<dyn RunContexts>,
        harnesses: Arc<dyn crate::domain::harness::HarnessRepository>,
    ) -> Self {
        Self { runs, harnesses }
    }

    /// The harness child `run` is, when it is one.
    async fn harness(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
    ) -> Result<Option<crate::domain::harness::HarnessExecution>, String> {
        self.harnesses
            .find(tenant_id, crate::domain::harness::HarnessExecutionId(run))
            .await
            .map_err(|e| format!("the run's record could not be read: {e}"))
    }
}

#[async_trait::async_trait]
impl RunContexts for HarnessRunContexts {
    async fn context_of(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
    ) -> Result<(uuid::Uuid, String), String> {
        match self.harness(tenant_id, run).await? {
            Some(harness) => Ok((run, harness.security_context_name)),
            None => self.runs.context_of(tenant_id, run).await,
        }
    }

    async fn any_public_host_grant(
        &self,
        context: &str,
        workflow_id: uuid::Uuid,
    ) -> Result<AnyPublicHostGrant, String> {
        self.runs.any_public_host_grant(context, workflow_id).await
    }

    async fn state_timeout(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        state: &StateName,
    ) -> Result<Option<Duration>, String> {
        match self.harness(tenant_id, run).await? {
            Some(harness) => Ok(Some(harness.profile.timeout())),
            None => self.runs.state_timeout(tenant_id, run, state).await,
        }
    }
}

/// [`RunContexts`] read from the run's record and the grants table.
pub struct RecordRunContexts {
    executions: Arc<dyn crate::domain::repository::WorkflowExecutionRepository>,
    workflows: Arc<dyn crate::domain::repository::WorkflowRepository>,
    /// The grants table; `None` on a node with no database, which holds no
    /// grant.
    grants: Option<sqlx::PgPool>,
}

impl RecordRunContexts {
    pub fn new(
        executions: Arc<dyn crate::domain::repository::WorkflowExecutionRepository>,
        workflows: Arc<dyn crate::domain::repository::WorkflowRepository>,
        grants: Option<sqlx::PgPool>,
    ) -> Self {
        Self {
            executions,
            workflows,
            grants,
        }
    }
}

#[async_trait::async_trait]
impl RunContexts for RecordRunContexts {
    async fn context_of(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
    ) -> Result<(uuid::Uuid, String), String> {
        let execution = self
            .executions
            .find_by_id_for_tenant(tenant_id, crate::domain::execution::ExecutionId(run))
            .await
            .map_err(|e| format!("the run's record could not be read: {e}"))?
            .ok_or_else(|| format!("workflow run {run} has no record"))?;
        Ok((execution.workflow_id.0, execution.security_context_name))
    }

    async fn any_public_host_grant(
        &self,
        context: &str,
        workflow_id: uuid::Uuid,
    ) -> Result<AnyPublicHostGrant, String> {
        let Some(pool) = &self.grants else {
            return Ok(AnyPublicHostGrant::None);
        };
        let row = sqlx::query(
            "SELECT 1 FROM network_any_public_host_grants WHERE context_name = $1 AND workflow_id = $2",
        )
        .bind(context)
        .bind(workflow_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| format!("the run's any_public_host grants could not be read: {e}"))?;
        Ok(match row {
            Some(_) => AnyPublicHostGrant::Granted,
            None => AnyPublicHostGrant::None,
        })
    }

    async fn state_timeout(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        state: &StateName,
    ) -> Result<Option<Duration>, String> {
        let (workflow_id, _) = self.context_of(tenant_id, run).await?;
        let workflow = self
            .workflows
            .find_by_id_for_tenant(tenant_id, crate::domain::workflow::WorkflowId(workflow_id))
            .await
            .map_err(|e| format!("the run's workflow could not be read: {e}"))?
            .ok_or_else(|| format!("the workflow of run {run} has no record"))?;
        Ok(workflow.get_state(state).and_then(|state| state.timeout))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::network_decision::InternalHosts;
    use crate::domain::network_event::{NetworkEvent, NetworkEventSink};
    use crate::domain::network_layer::{
        RunNetwork, RunNetworkError, RunNetworkProvider, Subnet, SubnetPool,
    };
    use crate::infrastructure::network_layer::forwarder::CONTROL_SOCKET;
    use crate::infrastructure::network_layer::nal::SystemResolver;
    use crate::infrastructure::network_layer::run::{NalAttachment, SidecarRuntime};
    use std::net::Ipv4Addr;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    /// The container addresses of a run's /28 step network.
    const ADDRESSES: usize = 12;

    /// A container engine whose networks are only their names.
    struct NamedNetworks;

    #[async_trait::async_trait]
    impl RunNetworkProvider for NamedNetworks {
        async fn create(
            &self,
            execution_id: uuid::Uuid,
            kind: RunNetworkKind,
            subnet: Option<Subnet>,
        ) -> Result<RunNetwork, RunNetworkError> {
            Ok(RunNetwork {
                name: RunNetwork::name_of(kind, execution_id),
                execution_id,
                kind,
                subnet,
            })
        }

        async fn destroy(&self, _: &RunNetwork) -> Result<(), RunNetworkError> {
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

    /// Every run is in the `ci` context, with no grant.
    struct CiRuns;

    #[async_trait::async_trait]
    impl RunContexts for CiRuns {
        async fn context_of(
            &self,
            _: &TenantId,
            _: uuid::Uuid,
        ) -> Result<(uuid::Uuid, String), String> {
            Ok((uuid::Uuid::nil(), "ci".to_string()))
        }

        async fn any_public_host_grant(
            &self,
            _: &str,
            _: uuid::Uuid,
        ) -> Result<AnyPublicHostGrant, String> {
            Ok(AnyPublicHostGrant::None)
        }
    }

    /// Every state of every run declares a timeout of 100 s.
    struct HundredSecondStates;

    #[async_trait::async_trait]
    impl RunContexts for HundredSecondStates {
        async fn context_of(
            &self,
            tenant_id: &TenantId,
            run: uuid::Uuid,
        ) -> Result<(uuid::Uuid, String), String> {
            CiRuns.context_of(tenant_id, run).await
        }

        async fn any_public_host_grant(
            &self,
            context: &str,
            workflow_id: uuid::Uuid,
        ) -> Result<AnyPublicHostGrant, String> {
            CiRuns.any_public_host_grant(context, workflow_id).await
        }

        async fn state_timeout(
            &self,
            _: &TenantId,
            _: uuid::Uuid,
            _: &StateName,
        ) -> Result<Option<Duration>, String> {
            Ok(Some(Duration::from_secs(100)))
        }
    }

    /// One node: its layer, and its runs' step networks over it.
    struct Node {
        layer: Arc<RunNetworkLayer>,
        networks: Arc<RunStepNetworks>,
        _run_root: tempfile::TempDir,
    }

    fn node(contexts: Arc<dyn RunContexts>) -> Node {
        let run_root = tempfile::tempdir().unwrap();
        let layer = Arc::new(RunNetworkLayer::new(
            Arc::new(NamedNetworks),
            Some(Arc::new(HeldSidecars::default())),
            NalAttachment::Sidecar {
                image: "aegis-runtime".to_string(),
                user: "0:0".to_string(),
                run_root: run_root.path().to_path_buf(),
            },
            SubnetPool::new(Subnet::parse("10.200.0.0/24").unwrap()).unwrap(),
            Arc::new(SystemResolver),
            InternalHosts::default(),
            Arc::new(NoEvents),
        ));
        let networks = Arc::new(RunStepNetworks::new(
            layer.clone(),
            PresetCatalog::default(),
            HashMap::new(),
            contexts,
        ));
        Node {
            layer,
            networks,
            _run_root: run_root,
        }
    }

    /// A container engine that holds its networks past the process that made
    /// them.
    #[derive(Default)]
    struct KeptNetworks(parking_lot::Mutex<HashMap<String, RunNetwork>>);

    #[async_trait::async_trait]
    impl RunNetworkProvider for KeptNetworks {
        async fn create(
            &self,
            execution_id: uuid::Uuid,
            kind: RunNetworkKind,
            subnet: Option<Subnet>,
        ) -> Result<RunNetwork, RunNetworkError> {
            let network = NamedNetworks.create(execution_id, kind, subnet).await?;
            let mut held = self.0.lock();
            // An engine refuses a name or a subnet it already holds.
            if held
                .values()
                .any(|other| other.name == network.name || other.subnet == network.subnet)
            {
                return Err(RunNetworkError::Runtime(format!(
                    "{} or its subnet is already used",
                    network.name
                )));
            }
            held.insert(network.name.clone(), network.clone());
            Ok(network)
        }

        async fn left(&self) -> Result<Vec<RunNetwork>, RunNetworkError> {
            Ok(self.0.lock().values().cloned().collect())
        }

        async fn existing(
            &self,
            execution_id: uuid::Uuid,
            kind: RunNetworkKind,
        ) -> Result<Option<RunNetwork>, RunNetworkError> {
            let name = RunNetwork::name_of(kind, execution_id);
            Ok(self.0.lock().get(&name).cloned())
        }

        async fn destroy(&self, network: &RunNetwork) -> Result<(), RunNetworkError> {
            self.0.lock().remove(&network.name);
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

    /// AEGIS ADR-172 D1: a harness child still running after its node
    /// restarted keeps its address, its run's networks keep their subnets,
    /// and its end removes them.
    #[tokio::test]
    async fn a_step_still_running_after_a_restart_is_bound_where_it_was() {
        let engine = Arc::new(KeptNetworks::default());
        let run_root = tempfile::tempdir().unwrap();
        let process = || {
            RunStepNetworks::new(
                Arc::new(RunNetworkLayer::new(
                    engine.clone(),
                    Some(Arc::new(HeldSidecars::default())),
                    NalAttachment::Sidecar {
                        image: "aegis-runtime".to_string(),
                        user: "0:0".to_string(),
                        run_root: run_root.path().to_path_buf(),
                    },
                    SubnetPool::new(Subnet::parse("10.200.0.0/24").unwrap()).unwrap(),
                    Arc::new(SystemResolver),
                    InternalHosts::default(),
                    Arc::new(NoEvents),
                )),
                PresetCatalog::default(),
                HashMap::new(),
                Arc::new(CiRuns),
            )
        };
        let run = uuid::Uuid::new_v4();
        let left = place(&process(), run).await.unwrap();

        let restarted = process();
        let adopt = |run: uuid::Uuid| {
            let (restarted, left) = (&restarted, &left);
            async move {
                restarted
                    .adopt_step(
                        run,
                        &TenantId::consumer(),
                        &StateName::new("TEST").unwrap(),
                        &NetworkPolicy::deny_all(),
                        left,
                    )
                    .await
            }
        };
        adopt(run).await.unwrap();
        let beside = place(&restarted, run).await.unwrap();
        assert_eq!(beside.network, left.network);
        assert_ne!(beside.address, left.address);
        let other = place(&restarted, uuid::Uuid::new_v4()).await.unwrap();
        assert_ne!(other.nal_address, left.nal_address);

        restarted.end_run(run).await;
        let gone = adopt(run).await.unwrap_err();
        assert!(gone.contains("is gone"), "{gone}");
    }

    /// zaru ITEM-1946: a core that died during a run left the run's networks
    /// on the engine. The next one handed out their subnets again, so the
    /// engine refused every later run's networks, and it could not make the
    /// interrupted run's again under a name still taken. The networks found
    /// at start are now kept out of the way, taken up when their run comes
    /// back, with the addresses its containers still have, and removed when
    /// it does not.
    #[tokio::test]
    async fn a_dead_cores_run_networks_are_in_no_other_runs_way() {
        let engine = Arc::new(KeptNetworks::default());
        let run_root = tempfile::tempdir().unwrap();
        let process = || {
            RunStepNetworks::new(
                Arc::new(RunNetworkLayer::new(
                    engine.clone(),
                    Some(Arc::new(HeldSidecars::default())),
                    NalAttachment::Sidecar {
                        image: "aegis-runtime".to_string(),
                        user: "0:0".to_string(),
                        run_root: run_root.path().to_path_buf(),
                    },
                    SubnetPool::new(Subnet::parse("10.200.0.0/24").unwrap()).unwrap(),
                    Arc::new(SystemResolver),
                    InternalHosts::default(),
                    Arc::new(NoEvents),
                )),
                PresetCatalog::default(),
                HashMap::new(),
                Arc::new(CiRuns),
            )
        };
        let interrupted = uuid::Uuid::new_v4();
        let forgotten = uuid::Uuid::new_v4();
        let dead = process();
        let left = place(&dead, interrupted).await.unwrap();
        place(&dead, forgotten).await.unwrap();

        let restarted = process();
        assert_eq!(restarted.layer.claim_left().await.unwrap(), 2);
        let mut runs = restarted.left_runs().await;
        runs.sort();
        let mut expected = vec![interrupted, forgotten];
        expected.sort();
        assert_eq!(runs, expected);

        // Another run starts beside them.
        let other = place(&restarted, uuid::Uuid::new_v4()).await.unwrap();
        assert_ne!(other.nal_address, left.nal_address);

        // The interrupted run's next step is on its networks, at an address
        // that no container of it still has.
        restarted
            .hold_left(interrupted, &[left.address])
            .await
            .unwrap();
        let next = place(&restarted, interrupted).await.unwrap();
        assert_eq!(next.network, left.network);
        assert_ne!(next.address, left.address);
        assert_eq!(restarted.left_runs().await, vec![forgotten]);

        // What nobody came back for is removed, and a run that came back is
        // not taken for one.
        restarted.end_left(forgotten).await;
        restarted.end_left(interrupted).await;
        assert!(restarted.left_runs().await.is_empty());
        let held: Vec<uuid::Uuid> = engine.0.lock().values().map(|n| n.execution_id).collect();
        assert!(!held.contains(&forgotten), "{held:?}");
        assert!(held.contains(&interrupted), "{held:?}");

        // A run that ends without having come back leaves nothing either.
        let again = process();
        again.layer.claim_left().await.unwrap();
        again.end_run(interrupted).await;
        let held: Vec<uuid::Uuid> = engine.0.lock().values().map(|n| n.execution_id).collect();
        assert!(!held.contains(&interrupted), "{held:?}");
    }

    async fn place(networks: &RunStepNetworks, run: uuid::Uuid) -> Result<RunEndpoint, String> {
        networks
            .place_step(
                run,
                &TenantId::consumer(),
                &StateName::new("TEST").unwrap(),
                &NetworkPolicy::deny_all(),
            )
            .await
    }

    /// zaru ITEM-1978: the refusal goes to its run alone, so the node counts
    /// it too.
    #[tokio::test]
    async fn a_step_the_node_cannot_place_is_counted_by_its_cause() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let scrape = recorder.handle();
        let _recorder = metrics::set_default_local_recorder(&recorder);
        let node = node(Arc::new(CiRuns));
        // Sixteen subnets, two for each run.
        for _ in 0..8 {
            place(&node.networks, uuid::Uuid::new_v4()).await.unwrap();
        }
        assert!(!scrape.render().contains("aegis_run_network_failures_total"));

        place(&node.networks, uuid::Uuid::new_v4())
            .await
            .unwrap_err();
        let scrape = scrape.render();
        assert!(
            scrape.contains("aegis_run_network_failures_total{cause=\"pool_spent\"} 1"),
            "{scrape}"
        );
    }

    /// Take every address of `run`'s step network.
    async fn fill(networks: &RunStepNetworks, run: uuid::Uuid) -> Vec<RunEndpoint> {
        let mut placed = Vec::new();
        for _ in 0..ADDRESSES {
            placed.push(place(networks, run).await.expect("an address is free"));
        }
        placed
    }

    #[tokio::test]
    async fn fifteen_steps_on_twelve_addresses_all_run_twelve_at_a_time_and_none_is_refused() {
        let node = node(Arc::new(CiRuns));
        let run = uuid::Uuid::new_v4();
        let running = Arc::new(AtomicUsize::new(0));
        let most = Arc::new(AtomicUsize::new(0));
        let steps: Vec<_> = (0..15)
            .map(|_| {
                let (networks, running, most) =
                    (node.networks.clone(), running.clone(), most.clone());
                tokio::spawn(async move {
                    let endpoint = place(&networks, run).await?;
                    let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                    most.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    running.fetch_sub(1, Ordering::SeqCst);
                    networks.release_step(run, &endpoint).await;
                    Ok::<_, String>(())
                })
            })
            .collect();
        let mut refused = Vec::new();
        for step in steps {
            if let Err(sentence) = step.await.unwrap() {
                refused.push(sentence);
            }
        }
        assert_eq!(refused, Vec::<String>::new(), "a step was refused");
        assert_eq!(most.load(Ordering::SeqCst), ADDRESSES);
    }

    /// AEGIS ADR-174 D5: each image build of a run has an address of its own
    /// on the step network, so none waits for another to end.
    #[tokio::test]
    async fn two_builds_of_one_run_are_placed_side_by_side_each_at_its_own_address() {
        let node = node(Arc::new(CiRuns));
        let run = uuid::Uuid::new_v4();
        let mut placed = Vec::new();
        for state in ["APP_IMAGE", "PGBOUNCER_IMAGE"] {
            let (tenant, state) = (TenantId::consumer(), StateName::new(state).unwrap());
            let deny = NetworkPolicy::deny_all();
            let placing = node.networks.place_build(run, &tenant, &state, &deny);
            let endpoint = tokio::time::timeout(Duration::from_secs(5), placing)
                .await
                .expect("a build does not wait for another's end")
                .expect("an address is free");
            placed.push(endpoint);
        }
        assert_ne!(placed[0].address, placed[1].address);
        assert_eq!(placed[0].network, placed[1].network);
        node.networks.release_build(run, &placed[0]).await;
        let step = place(&node.networks, run).await.unwrap();
        assert_eq!(step.address, placed[0].address, "a build's end frees it");
    }

    #[tokio::test]
    async fn waiting_steps_are_placed_in_the_order_they_came() {
        let node = node(Arc::new(CiRuns));
        let run = uuid::Uuid::new_v4();
        let placed = fill(&node.networks, run).await;
        let (tell, mut told) = tokio::sync::mpsc::unbounded_channel();
        for step in 0..3 {
            let (networks, tell) = (node.networks.clone(), tell.clone());
            tokio::spawn(async move {
                let endpoint = place(&networks, run).await;
                let _ = tell.send((step, endpoint));
            });
            // The step is waiting before the next one comes.
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        for (step, endpoint) in placed.iter().take(3).enumerate() {
            node.networks.release_step(run, endpoint).await;
            let (came, answer) = told.recv().await.unwrap();
            assert_eq!(came, step);
            assert_eq!(
                answer.expect("the step is placed").address,
                endpoint.address
            );
        }
    }

    #[tokio::test]
    async fn a_step_no_address_comes_free_for_fails_with_a_sentence_naming_the_capacity() {
        let node = node(Arc::new(CiRuns));
        let run = uuid::Uuid::new_v4();
        let _placed = fill(&node.networks, run).await;
        tokio::time::pause();
        // CiRuns' state declares no timeout: it has the default 3600 s, and
        // the wait ends 60 s before it.
        let sentence = place(&node.networks, run)
            .await
            .expect_err("no address comes free");
        assert!(
            sentence.contains("all 12 container addresses") && sentence.contains("within 3540s"),
            "{sentence}"
        );
    }

    #[tokio::test]
    async fn a_step_waits_for_an_address_within_its_states_own_timeout() {
        let node = node(Arc::new(HundredSecondStates));
        let run = uuid::Uuid::new_v4();
        let _placed = fill(&node.networks, run).await;
        tokio::time::pause();
        let sentence = place(&node.networks, run)
            .await
            .expect_err("no address comes free");
        assert!(sentence.contains("within 90s"), "{sentence}");
    }

    #[tokio::test]
    async fn a_step_waiting_when_its_run_ends_is_refused_and_another_run_never_waits() {
        let node = node(Arc::new(CiRuns));
        let run = uuid::Uuid::new_v4();
        let _placed = fill(&node.networks, run).await;
        let waiting = {
            let networks = node.networks.clone();
            tokio::spawn(async move { place(&networks, run).await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        place(&node.networks, uuid::Uuid::new_v4())
            .await
            .expect("another run has its own addresses");
        node.layer.end_run(run).await;
        let sentence = waiting
            .await
            .unwrap()
            .expect_err("the run ended before an address came free");
        assert!(sentence.contains("the run ended"), "{sentence}");
    }
}

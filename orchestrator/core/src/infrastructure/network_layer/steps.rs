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
use crate::application::state_services::{ServiceNetworks, ServicePlace, StatePeers};
use crate::domain::network_decision::{AnyPublicHostGrant, NetworkCeiling};
use crate::domain::network_event::{NetworkEventContext, NetworkSummary};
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
    /// The secrets of open steps, as `<STATE>/<VARIABLE>`, that the
    /// registration of the run's version had acknowledged when the run
    /// started (AEGIS ADR-169, Update of 2026-12-24, item 7). None by
    /// default.
    async fn acknowledged_open_secrets(
        &self,
        _tenant_id: &TenantId,
        _run: uuid::Uuid,
    ) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }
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
    /// The names of the services that `state` declares in the workflow the
    /// run was started with. None by default.
    async fn state_services(
        &self,
        _tenant_id: &TenantId,
        _run: uuid::Uuid,
        _state: &StateName,
    ) -> Result<Vec<String>, String> {
        Ok(Vec::new())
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
        // Before any secret of the step is read; the layer asks again where
        // it binds the container.
        self.layer.check_open(&bounded)?;
        self.layer
            .check_termination(tenant_id, run, &bounded)
            .await?;
        Ok(bounded)
    }

    /// Refuse a step of `state` that names, in a peer rule, a service of its
    /// state that is not among `running`: the step would run without it. A
    /// rule for a service the state does not declare is its workflow's, for
    /// another state.
    async fn refuse_without_services(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        state: &StateName,
        declared: &NetworkPolicy,
        running: &HashMap<String, std::net::IpAddr>,
    ) -> Result<(), String> {
        let missing: Vec<&String> = declared
            .peers
            .iter()
            .map(|peer| &peer.service)
            .filter(|service| !running.contains_key(service.as_str()))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let services = self.contexts.state_services(tenant_id, run, state).await?;
        match missing.into_iter().find(|name| services.contains(*name)) {
            Some(service) => Err(format!(
                "service {service} of state {state} is not running on this server, so the step was not run without it: the server was restarted and could not take the service up again, or the step was sent to another server than its services. Run the workflow again"
            )),
            None => Ok(()),
        }
    }

    /// What a service of `state` is bound to: `declared` as its run's context
    /// bounds it, no egress when it declares none (D6), and `peers`.
    async fn service_binding(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        state: &StateName,
        (service, declared): (&str, Option<&NetworkPolicy>),
        peers: HashMap<String, std::net::IpAddr>,
    ) -> Result<ContainerBinding, String> {
        let declared = declared.cloned().unwrap_or_else(NetworkPolicy::deny_all);
        refuse_termination(&declared, "a service")?;
        Ok(ContainerBinding {
            policy: self.effective(tenant_id, run, &declared).await?,
            context: NetworkEventContext {
                tenant_id: tenant_id.as_str().to_string(),
                execution_id: run,
                state_name: Some(state.as_str().to_string()),
                container_role: format!("service {service}"),
                workload_identity: None,
            },
            peers,
        })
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
        let peers = self.peers.of(run, state);
        self.refuse_without_services(run, tenant_id, state, declared, &peers)
            .await?;
        Ok(ContainerBinding {
            policy: self.effective(tenant_id, run, declared).await?,
            context: NetworkEventContext {
                tenant_id: tenant_id.as_str().to_string(),
                execution_id: run,
                state_name: Some(state.as_str().to_string()),
                container_role: "step".to_string(),
                workload_identity: None,
            },
            peers,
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

    async fn open_step_secrets(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        declared: &NetworkPolicy,
    ) -> Result<Option<Vec<String>>, String> {
        if !self
            .effective(tenant_id, run, declared)
            .await?
            .admits_any_public_host()
        {
            return Ok(None);
        }
        self.contexts
            .acknowledged_open_secrets(tenant_id, run)
            .await
            .map(Some)
    }

    async fn release_step(&self, run: uuid::Uuid, endpoint: &RunEndpoint) {
        self.layer.release(run, endpoint.address).await;
    }

    async fn run_ca(&self, run: uuid::Uuid, endpoint: &RunEndpoint) -> Option<String> {
        self.layer.run_ca(run, endpoint.address).await
    }

    async fn step_summary(&self, run: uuid::Uuid, endpoint: &RunEndpoint) -> NetworkSummary {
        self.layer.summary(run, endpoint.address).await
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
        let named = (service.name.as_str(), service.network.as_ref());
        let binding = self
            .service_binding(run, tenant_id, state, named, peers)
            .await?;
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

    async fn adopt_service(
        &self,
        place: &ServicePlace,
        peers: HashMap<String, std::net::IpAddr>,
    ) -> Result<(), String> {
        let named = (place.service.as_str(), place.network.as_ref());
        let binding = self
            .service_binding(place.run, &place.tenant_id, &place.state, named, peers)
            .await?;
        self.layer
            .adopt_service(place.run, place.endpoint.address, binding)
            .await
            .map_err(|e| e.to_string())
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

    /// No workflow version is a harness child's, so it has none.
    async fn acknowledged_open_secrets(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
    ) -> Result<Vec<String>, String> {
        self.runs.acknowledged_open_secrets(tenant_id, run).await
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

    /// A harness child has no services.
    async fn state_services(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        state: &StateName,
    ) -> Result<Vec<String>, String> {
        match self.harness(tenant_id, run).await? {
            Some(_) => Ok(Vec::new()),
            None => self.runs.state_services(tenant_id, run, state).await,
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

    /// The workflow the run `run` was started with.
    async fn workflow_of(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
    ) -> Result<crate::domain::workflow::Workflow, String> {
        let (workflow_id, _) = self.context_of(tenant_id, run).await?;
        self.workflows
            .find_by_id_for_tenant(tenant_id, crate::domain::workflow::WorkflowId(workflow_id))
            .await
            .map_err(|e| format!("the run's workflow could not be read: {e}"))?
            .ok_or_else(|| format!("the workflow of run {run} has no record"))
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

    async fn acknowledged_open_secrets(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
    ) -> Result<Vec<String>, String> {
        let Some(pool) = &self.grants else {
            return Ok(Vec::new());
        };
        let kept: Option<Vec<String>> = sqlx::query_scalar(
            "SELECT acknowledged_open_secrets FROM workflow_executions WHERE id = $1 AND tenant_id = $2",
        )
        .bind(run)
        .bind(tenant_id.as_str())
        .fetch_optional(pool)
        .await
        .map_err(|e| format!("what the run's workflow acknowledged could not be read: {e}"))?;
        Ok(kept.unwrap_or_default())
    }

    async fn state_timeout(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        state: &StateName,
    ) -> Result<Option<Duration>, String> {
        let workflow = self.workflow_of(tenant_id, run).await?;
        Ok(workflow.get_state(state).and_then(|state| state.timeout))
    }

    async fn state_services(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        state: &StateName,
    ) -> Result<Vec<String>, String> {
        let workflow = self.workflow_of(tenant_id, run).await?;
        let services = workflow.get_state(state).map(|state| &state.services);
        Ok(services
            .into_iter()
            .flatten()
            .map(|service| service.name.clone())
            .collect())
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

    /// The container addresses of a run's /26 step network.
    const ADDRESSES: usize = 60;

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
        node_of(contexts, HashMap::new(), InternalHosts::default())
    }

    fn node_of(
        contexts: Arc<dyn RunContexts>,
        ceilings: HashMap<String, NetworkCeiling>,
        internal: InternalHosts,
    ) -> Node {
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
            internal,
            Arc::new(NoEvents),
        ));
        let networks = Arc::new(RunStepNetworks::new(
            layer.clone(),
            PresetCatalog::default(),
            ceilings,
            contexts,
        ));
        Node {
            layer,
            networks,
            _run_root: run_root,
        }
    }

    /// Every run is in the `ci` context, its workflow granted any public
    /// host there.
    struct GrantedRuns;

    #[async_trait::async_trait]
    impl RunContexts for GrantedRuns {
        async fn context_of(
            &self,
            tenant_id: &TenantId,
            run: uuid::Uuid,
        ) -> Result<(uuid::Uuid, String), String> {
            CiRuns.context_of(tenant_id, run).await
        }

        async fn any_public_host_grant(
            &self,
            _: &str,
            _: uuid::Uuid,
        ) -> Result<AnyPublicHostGrant, String> {
            Ok(AnyPublicHostGrant::Granted)
        }
    }

    /// AEGIS ADR-169, Update of 2026-12-24, items 4 and 5, where a step is
    /// placed: whatever opened the context, and whenever the workflow was
    /// stored.
    #[tokio::test]
    async fn a_step_open_to_any_host_needs_the_nodes_own_addresses_and_a_web_port() {
        async fn effective(
            contexts: Arc<dyn RunContexts>,
            allow: bool,
            own: &[&str],
            ports: &str,
        ) -> Result<NetworkPolicy, String> {
            let ceiling: NetworkCeiling = serde_yaml::from_str(&format!(
                "max_egress: any\nallow_any_public_host: {allow}\n"
            ))
            .unwrap();
            let node = node_of(
                contexts,
                HashMap::from([("ci".to_string(), ceiling)]),
                InternalHosts::default().with_own_addresses(own.iter().map(|a| a.parse().unwrap())),
            );
            let declared: NetworkPolicy = serde_yaml::from_str(&format!(
                "egress:\n  - any_public_host: true\n    ports: {ports}\n"
            ))
            .unwrap();
            node.networks
                .effective(&TenantId::consumer(), uuid::Uuid::new_v4(), &declared)
                .await
        }
        let own = ["192.0.2.1"];

        let by_context = effective(Arc::new(CiRuns), true, &[], "[443]").await;
        let by_grant = effective(Arc::new(GrantedRuns), false, &[], "[443]").await;
        for refused in [by_context, by_grant] {
            let e = refused.unwrap_err();
            assert!(e.contains("spec.network_layer.own_addresses"), "{e}");
        }
        effective(Arc::new(CiRuns), true, &own, "[443, 80]")
            .await
            .expect("the context is open and the node names its addresses");
        effective(Arc::new(GrantedRuns), false, &own, "[443]")
            .await
            .expect("the workflow is granted and the node names its addresses");
        let e = effective(Arc::new(CiRuns), true, &own, "[443, 22]")
            .await
            .unwrap_err();
        assert!(e.contains("443 and 80, not 22"), "{e}");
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

    /// A sidecar whose first start the engine refuses.
    #[derive(Default)]
    struct SecondTimeSidecars {
        starts: AtomicUsize,
        held: HeldSidecars,
    }

    #[async_trait::async_trait]
    impl SidecarRuntime for SecondTimeSidecars {
        async fn start(
            &self,
            run: uuid::Uuid,
            image: &str,
            user: &str,
            run_dir: &std::path::Path,
            steps: &RunNetwork,
            services: &RunNetwork,
        ) -> Result<String, RunNetworkError> {
            if self.starts.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(RunNetworkError::Runtime("no sidecar yet".to_string()));
            }
            self.held
                .start(run, image, user, run_dir, steps, services)
                .await
        }

        async fn remove(&self, id: &str) -> Result<(), RunNetworkError> {
            self.held.remove(id).await
        }
    }

    /// A run whose sidecar did not start leaves no directory, so its next
    /// step tries again. Before, the sockets the first try left were still
    /// there and every later try of the run failed with "Address already in
    /// use", whatever had been wrong the first time.
    #[tokio::test]
    async fn a_run_whose_sidecar_did_not_start_may_start_again() {
        let run_root = tempfile::tempdir().unwrap();
        let networks = RunStepNetworks::new(
            Arc::new(RunNetworkLayer::new(
                Arc::new(NamedNetworks),
                Some(Arc::new(SecondTimeSidecars::default())),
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
        );
        let run = uuid::Uuid::new_v4();
        let refused = place(&networks, run).await.unwrap_err();
        assert!(refused.contains("no sidecar yet"), "{refused}");
        let left = std::fs::read_dir(run_root.path()).unwrap().count();
        assert_eq!(left, 0, "the run's directory was left behind");
        place(&networks, run).await.expect("the second try starts");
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

    /// [`KeptNetworks`], and who has joined each network and not left it.
    #[derive(Default)]
    struct JoinedNetworks {
        kept: KeptNetworks,
        joined: parking_lot::Mutex<Vec<(String, String)>>,
        /// The network the engine does not remove now.
        stuck: parking_lot::Mutex<Option<String>>,
        /// Whether the engine does not say now which networks it holds.
        silent: parking_lot::Mutex<bool>,
    }

    impl JoinedNetworks {
        fn has(&self, network: &str, member: &str) -> bool {
            self.joined
                .lock()
                .iter()
                .any(|(n, m)| n == network && m == member)
        }
    }

    #[async_trait::async_trait]
    impl RunNetworkProvider for JoinedNetworks {
        async fn create(
            &self,
            execution_id: uuid::Uuid,
            kind: RunNetworkKind,
            subnet: Option<Subnet>,
        ) -> Result<RunNetwork, RunNetworkError> {
            self.kept.create(execution_id, kind, subnet).await
        }

        async fn existing(
            &self,
            execution_id: uuid::Uuid,
            kind: RunNetworkKind,
        ) -> Result<Option<RunNetwork>, RunNetworkError> {
            self.kept.existing(execution_id, kind).await
        }

        async fn left(&self) -> Result<Vec<RunNetwork>, RunNetworkError> {
            if *self.silent.lock() {
                return Err(RunNetworkError::Runtime("no answer".to_string()));
            }
            self.kept.left().await
        }

        async fn destroy(&self, network: &RunNetwork) -> Result<(), RunNetworkError> {
            if self.stuck.lock().as_ref() == Some(&network.name) {
                return Err(RunNetworkError::Runtime("in use".to_string()));
            }
            self.kept.destroy(network).await
        }

        async fn connect(
            &self,
            network: &RunNetwork,
            container: &str,
            _: Option<Ipv4Addr>,
        ) -> Result<(), RunNetworkError> {
            self.joined
                .lock()
                .push((network.name.clone(), container.to_string()));
            Ok(())
        }

        async fn disconnect(
            &self,
            network: &RunNetwork,
            container: &str,
        ) -> Result<(), RunNetworkError> {
            self.joined
                .lock()
                .retain(|(n, m)| n != &network.name || m != container);
            Ok(())
        }
    }

    /// The layer of one process on `engine`, whose pool holds sixteen /28s.
    fn layer_on(engine: &Arc<JoinedNetworks>, run_root: &tempfile::TempDir) -> RunNetworkLayer {
        RunNetworkLayer::new(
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
        )
    }

    fn deny_all(run: uuid::Uuid) -> ContainerBinding {
        ContainerBinding {
            policy: NetworkPolicy::deny_all(),
            context: NetworkEventContext {
                tenant_id: TenantId::consumer().as_str().to_string(),
                execution_id: run,
                state_name: None,
                container_role: "service db".to_string(),
                workload_identity: None,
            },
            peers: HashMap::new(),
        }
    }

    async fn place_a_service(
        layer: &RunNetworkLayer,
        run: uuid::Uuid,
    ) -> crate::infrastructure::network_layer::run::Placement {
        let binding = deny_all(run);
        layer
            .place(run, RunNetworkKind::Services, binding, Duration::ZERO)
            .await
            .expect("the service is placed")
    }

    /// ADR-169, Update of 2026-12-23, "services separated" (zaru ITEM-1858):
    /// each service is on a network of its own, whose only other member is
    /// the network layer, so no service opens another's port directly.
    #[tokio::test]
    async fn each_service_of_a_run_is_on_a_network_of_its_own() {
        let engine = Arc::new(JoinedNetworks::default());
        let run_root = tempfile::tempdir().unwrap();
        let layer = layer_on(&engine, &run_root);
        let run = uuid::Uuid::new_v4();
        let first = place_a_service(&layer, run).await;
        let second = place_a_service(&layer, run).await;
        let third = place_a_service(&layer, run).await;

        for (a, b) in [(&first, &second), (&first, &third), (&second, &third)] {
            assert_ne!(a.network, b.network, "two services share a network");
            assert_ne!(a.address, b.address);
            assert_ne!(a.nal_address, b.nal_address);
        }
        // The sidecar starts on the first; it joins each network after it.
        for later in [&second, &third] {
            assert!(
                engine.has(&later.network, "sidecar"),
                "the network layer is not on {}",
                later.network
            );
        }

        // A service's network serves the next one once it has ended.
        layer.release(run, second.address).await;
        let next = place_a_service(&layer, run).await;
        assert_eq!(next.network, second.network);
    }

    /// The pool holds sixteen /28s and eight runs of three services take 56,
    /// so each run gives all of its own back at its end.
    #[tokio::test]
    async fn a_runs_end_gives_every_service_network_back() {
        let engine = Arc::new(JoinedNetworks::default());
        let run_root = tempfile::tempdir().unwrap();
        let layer = layer_on(&engine, &run_root);
        for _ in 0..8 {
            let run = uuid::Uuid::new_v4();
            for _ in 0..3 {
                place_a_service(&layer, run).await;
            }
            layer.end_run(run).await;
            assert!(engine.kept.0.lock().is_empty(), "a network was left");
            assert!(engine.joined.lock().is_empty(), "a network was not left");
        }
    }

    #[tokio::test]
    async fn a_run_is_named_while_it_has_networks_here() {
        let engine = Arc::new(JoinedNetworks::default());
        let run_root = tempfile::tempdir().unwrap();
        let layer = layer_on(&engine, &run_root);
        assert!(layer.held_runs().await.is_empty());
        let run = uuid::Uuid::new_v4();
        place_a_service(&layer, run).await;
        assert_eq!(layer.held_runs().await, vec![run]);
        layer.end_run(run).await;
        assert!(layer.held_runs().await.is_empty());
    }

    /// zaru ITEM-1946: a run that ended while no core was up here is found by
    /// its record, which is asked only for the runs named here. Before, what
    /// it left stayed until its steps' own time limits.
    #[tokio::test]
    async fn a_run_the_last_process_left_is_named_until_its_networks_are_gone() {
        let engine = Arc::new(JoinedNetworks::default());
        let run_root = tempfile::tempdir().unwrap();
        let run = uuid::Uuid::new_v4();
        place_a_service(&layer_on(&engine, &run_root), run).await;

        let restarted = layer_on(&engine, &run_root);
        restarted.claim_left().await.unwrap();
        assert_eq!(restarted.held_runs().await, vec![run]);
        restarted.end_run(run).await;
        assert!(restarted.held_runs().await.is_empty());
        assert!(engine.kept.0.lock().is_empty(), "a network was left");
    }

    /// aegis-architecture ITEM-666: the network layer joins the networks of
    /// the services the last process left running, each stays alone on its
    /// own, and one that ends frees its network for the next.
    #[tokio::test]
    async fn a_service_still_running_after_a_restart_is_bound_where_it_was() {
        let engine = Arc::new(JoinedNetworks::default());
        let run_root = tempfile::tempdir().unwrap();
        let run = uuid::Uuid::new_v4();
        let last = layer_on(&engine, &run_root);
        let first = place_a_service(&last, run).await;
        let second = place_a_service(&last, run).await;
        // Its sidecar goes with it.
        engine.joined.lock().clear();

        let restarted = layer_on(&engine, &run_root);
        restarted.claim_left().await.unwrap();
        for service in [&first, &second] {
            restarted
                .adopt_service(run, service.address, deny_all(run))
                .await
                .unwrap();
        }
        assert!(
            engine.has(&second.network, "sidecar"),
            "the network layer is not on the second service's network"
        );
        let third = place_a_service(&restarted, run).await;
        assert_ne!(third.network, first.network);
        assert_ne!(third.network, second.network);

        restarted.release(run, second.address).await;
        let next = place_a_service(&restarted, run).await;
        assert_eq!(next.network, second.network);

        let nowhere = Ipv4Addr::new(10, 200, 0, 250);
        restarted
            .adopt_service(run, nowhere, deny_all(run))
            .await
            .expect_err("it is on none of the run's service networks");

        restarted.end_run(run).await;
        assert!(engine.kept.0.lock().is_empty(), "a network was left");
    }

    /// Every run's state TEST declares the service postgres, and no other
    /// state declares one.
    struct PostgresInTest;

    #[async_trait::async_trait]
    impl RunContexts for PostgresInTest {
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

        async fn state_services(
            &self,
            _: &TenantId,
            _: uuid::Uuid,
            state: &StateName,
        ) -> Result<Vec<String>, String> {
            Ok(match state.as_str() {
                "TEST" => vec!["postgres".to_string()],
                _ => Vec::new(),
            })
        }
    }

    /// aegis-architecture ITEM-666: a step whose service is gone does not run
    /// without it. A state that declares no service may still have the peer
    /// rule, from its workflow's `spec.network`, and its step runs.
    #[tokio::test]
    async fn a_step_whose_service_is_gone_is_refused_and_told_of_the_restart() {
        let node = node(Arc::new(PostgresInTest));
        let declared: NetworkPolicy =
            serde_yaml::from_str("peers:\n  - service: postgres\n    ports: [5432]\n").unwrap();
        let place = |state: &'static str| {
            let (networks, declared) = (&node.networks, &declared);
            async move {
                let state = StateName::new(state).unwrap();
                let run = uuid::Uuid::new_v4();
                networks
                    .place_step(run, &TenantId::consumer(), &state, declared)
                    .await
            }
        };
        let refused = place("TEST").await.unwrap_err();
        assert!(
            refused.contains("service postgres of state TEST") && refused.contains("restarted"),
            "{refused}"
        );
        place("LINT").await.expect("it declares no service");
    }

    /// A service the last process started may still run on its network. This
    /// process did not place it, so it puts no other there, and the run's end
    /// removes every network of both.
    #[tokio::test]
    async fn after_a_restart_no_service_joins_a_network_of_the_last_process() {
        let engine = Arc::new(JoinedNetworks::default());
        let run_root = tempfile::tempdir().unwrap();
        let run = uuid::Uuid::new_v4();
        let last = layer_on(&engine, &run_root);
        let step = last
            .place(run, RunNetworkKind::Steps, deny_all(run), Duration::ZERO)
            .await
            .unwrap();
        let left = [
            place_a_service(&last, run).await.network,
            place_a_service(&last, run).await.network,
        ];

        let restarted = layer_on(&engine, &run_root);
        restarted
            .adopt(run, RunNetworkKind::Steps, step.address, deny_all(run))
            .await
            .unwrap();
        let placed = place_a_service(&restarted, run).await;
        assert!(
            !left.contains(&placed.network),
            "placed beside a service of the last process, on {}",
            placed.network
        );

        restarted.end_run(run).await;
        assert!(engine.kept.0.lock().is_empty(), "a network was left");
    }

    /// zaru ITEM-1858 beside ITEM-1946: a run whose networks were found at
    /// start comes back with a service. It is on none of them, and the run's
    /// end removes them all and gives their subnets back.
    #[tokio::test]
    async fn a_run_found_at_start_puts_no_service_on_a_network_it_left() {
        let engine = Arc::new(JoinedNetworks::default());
        let run_root = tempfile::tempdir().unwrap();
        let run = uuid::Uuid::new_v4();
        let last = layer_on(&engine, &run_root);
        let left = [
            place_a_service(&last, run).await.network,
            place_a_service(&last, run).await.network,
        ];

        let restarted = layer_on(&engine, &run_root);
        assert_eq!(restarted.claim_left().await.unwrap(), 1);
        let placed = place_a_service(&restarted, run).await;
        assert!(
            !left.contains(&placed.network),
            "placed beside a service of the last process, on {}",
            placed.network
        );

        restarted.end_run(run).await;
        assert!(engine.kept.0.lock().is_empty(), "a network was left");
        // The whole pool, sixteen /28s: four for steps, one for each service.
        let next = uuid::Uuid::new_v4();
        for _ in 0..12 {
            place_a_service(&restarted, next).await;
        }
    }

    /// zaru ITEM-1946: an engine that did not answer at start is asked again
    /// before a run is given networks. Before, the subnets a dead core's runs
    /// still had were handed out again, and every later run was refused.
    #[tokio::test]
    async fn networks_not_read_at_start_are_read_before_a_run_is_given_its_own() {
        let engine = Arc::new(JoinedNetworks::default());
        let run_root = tempfile::tempdir().unwrap();
        let interrupted = uuid::Uuid::new_v4();
        let left = place_a_service(&layer_on(&engine, &run_root), interrupted).await;

        let restarted = layer_on(&engine, &run_root);
        *engine.silent.lock() = true;
        assert!(restarted.claim_left().await.is_err());
        let next = uuid::Uuid::new_v4();
        let refused = restarted
            .place(
                next,
                RunNetworkKind::Services,
                deny_all(next),
                Duration::ZERO,
            )
            .await;
        assert!(refused.is_err(), "the engine still does not answer");

        *engine.silent.lock() = false;
        let placed = place_a_service(&restarted, next).await;
        assert_ne!(placed.nal_address, left.nal_address);
        assert_eq!(restarted.left_runs(), vec![interrupted]);

        restarted.end_left(interrupted).await;
        restarted.end_run(next).await;
        assert!(engine.kept.0.lock().is_empty(), "a network was left");
    }

    /// zaru ITEM-1858 beside ITEM-1946: a further service network the engine
    /// does not remove at the run's end stays left, to be tried again.
    #[tokio::test]
    async fn a_service_network_that_is_not_removed_stays_left() {
        let engine = Arc::new(JoinedNetworks::default());
        let run_root = tempfile::tempdir().unwrap();
        let layer = layer_on(&engine, &run_root);
        let run = uuid::Uuid::new_v4();
        place_a_service(&layer, run).await;
        let second = place_a_service(&layer, run).await;
        *engine.stuck.lock() = Some(second.network);

        layer.end_run(run).await;
        assert_eq!(layer.left_runs(), vec![run]);

        *engine.stuck.lock() = None;
        layer.end_left(run).await;
        assert!(layer.left_runs().is_empty());
        assert!(engine.kept.0.lock().is_empty(), "a network was left");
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
        // The pool has room for the step networks of four runs, and the
        // service networks of the first three are in the place of the fourth.
        for _ in 0..3 {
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
    async fn more_steps_than_addresses_all_run_in_turn_and_none_is_refused() {
        let node = node(Arc::new(CiRuns));
        let run = uuid::Uuid::new_v4();
        let running = Arc::new(AtomicUsize::new(0));
        let most = Arc::new(AtomicUsize::new(0));
        // Three more steps than the run's step network has addresses.
        let steps: Vec<_> = (0..ADDRESSES + 3)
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
            sentence.contains("all 60 container addresses") && sentence.contains("within 3540s"),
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

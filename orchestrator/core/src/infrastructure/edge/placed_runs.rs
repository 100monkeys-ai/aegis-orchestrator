// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Where the containers of a run are: on the run's edge host, or on this node
//! (ADR-117, Updates of 2026-12-23 and 2026-12-30; DEC-117 clauses 10 and 16;
//! zaru ITEM-907).
//!
//! [`PlacedNetworks`] stands before a node's run networks and [`PlacedRunner`]
//! before its container engine. A run whose record names an edge host is
//! served there or refused: a server that does not hold it, as after a
//! restart, never runs it on its own engine.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use parking_lot::Mutex;
use uuid::Uuid;

use super::edge_runs::{run_of_network, EdgeRuns};
use crate::application::run_container_step::StepNetworks;
use crate::application::state_services::{ServiceNetworks, ServicePlace};
use crate::domain::execution::ExecutionId;
use crate::domain::network_policy::NetworkPolicy;
use crate::domain::repository::{RepositoryError, WorkflowExecutionRepository};
use crate::domain::runtime::{
    ContainerStepConfig, ContainerStepError, ContainerStepResult, ContainerStepRunner, LeftStep,
    RunEndpoint, StepCall,
};
use crate::domain::tenant::TenantId;
use crate::domain::workflow::{ContainerService, StateName};

/// The runs on edge hosts that this node holds. The node's networks and its
/// step runner are made before them; until they are set it holds none.
#[derive(Clone, Default)]
pub struct EdgeRunsHere(Arc<OnceLock<Arc<EdgeRuns>>>);

impl EdgeRunsHere {
    /// Set once; a second time is refused.
    pub fn set(&self, runs: Arc<EdgeRuns>) -> Result<(), Arc<EdgeRuns>> {
        self.0.set(runs)
    }

    pub fn get(&self) -> Option<&Arc<EdgeRuns>> {
        self.0.get()
    }
}

/// Networks for a run's steps and for its services.
pub trait RunNetworks: StepNetworks + ServiceNetworks {}

impl<T: StepNetworks + ServiceNetworks> RunNetworks for T {}

/// Makes the networks of the runs on one edge host.
pub type NetworksOfHost = Box<dyn Fn(Uuid) -> Result<Arc<dyn RunNetworks>, String> + Send + Sync>;

/// The networks of each run, on its edge host or on this node.
pub struct PlacedNetworks {
    hosted: Arc<dyn RunNetworks>,
    executions: Arc<dyn WorkflowExecutionRepository>,
    here: EdgeRunsHere,
    make: NetworksOfHost,
    /// Each host's own, while it has a run here: a slow host holds up no
    /// other's runs.
    hosts: Mutex<HashMap<Uuid, Arc<dyn RunNetworks>>>,
}

impl PlacedNetworks {
    pub fn new(
        hosted: Arc<dyn RunNetworks>,
        executions: Arc<dyn WorkflowExecutionRepository>,
        here: EdgeRunsHere,
        make: NetworksOfHost,
    ) -> Self {
        Self {
            hosted,
            executions,
            here,
            make,
            hosts: Mutex::default(),
        }
    }

    fn on_host(&self, edge: Uuid) -> Result<Arc<dyn RunNetworks>, String> {
        let mut hosts = self.hosts.lock();
        if let Some(networks) = hosts.get(&edge) {
            return Ok(networks.clone());
        }
        let networks = (self.make)(edge)?;
        hosts.insert(edge, networks.clone());
        Ok(networks)
    }

    /// The networks a container of `run` is to be placed on.
    async fn of(&self, tenant: &TenantId, run: Uuid) -> Result<Arc<dyn RunNetworks>, String> {
        if let Some(edge) = self.edge_host(run) {
            return self.on_host(edge);
        }
        let record = self
            .executions
            .find_by_id_for_tenant(tenant, ExecutionId(run))
            .await
            .map_err(|e| {
                tracing::warn!(execution_id = %run, error = %e, "where a run is placed could not be read");
                "where the run is placed could not be read, so the container was not started"
                    .to_string()
            })?;
        match record.and_then(|record| record.edge_id) {
            None => Ok(self.hosted.clone()),
            Some(edge) => Err(format!(
                "the run is on edge host {edge}, and this server does not hold it: the run has ended, or the server that held it has restarted; it is not run hosted instead"
            )),
        }
    }

    /// The runs on edge hosts that this node holds. [`StepNetworks::end_run`]
    /// ends each.
    pub fn runs_on_hosts(&self) -> Vec<Uuid> {
        self.here.get().map(|runs| runs.held()).unwrap_or_default()
    }

    /// The networks a container of `run` was placed on.
    fn given_by(&self, run: Uuid) -> Arc<dyn RunNetworks> {
        self.edge_host(run)
            .and_then(|edge| self.hosts.lock().get(&edge).cloned())
            .unwrap_or_else(|| self.hosted.clone())
    }
}

#[async_trait]
impl StepNetworks for PlacedNetworks {
    async fn place_step(
        &self,
        run: Uuid,
        tenant_id: &TenantId,
        state: &StateName,
        declared: &NetworkPolicy,
    ) -> Result<RunEndpoint, String> {
        let networks = self.of(tenant_id, run).await?;
        networks.place_step(run, tenant_id, state, declared).await
    }

    fn edge_host(&self, run: Uuid) -> Option<Uuid> {
        self.here.get()?.edge_of(run)
    }

    async fn open_step_secrets(
        &self,
        run: Uuid,
        tenant_id: &TenantId,
        declared: &NetworkPolicy,
    ) -> Result<Option<Vec<String>>, String> {
        let networks = self.of(tenant_id, run).await?;
        networks.open_step_secrets(run, tenant_id, declared).await
    }

    async fn release_step(&self, run: Uuid, endpoint: &RunEndpoint) {
        self.given_by(run).release_step(run, endpoint).await;
    }

    async fn run_ca(&self, run: Uuid, endpoint: &RunEndpoint) -> Option<String> {
        self.given_by(run).run_ca(run, endpoint).await
    }

    async fn step_summary(
        &self,
        run: Uuid,
        endpoint: &RunEndpoint,
    ) -> crate::domain::network_event::NetworkSummary {
        self.given_by(run).step_summary(run, endpoint).await
    }

    async fn place_build(
        &self,
        run: Uuid,
        tenant_id: &TenantId,
        state: &StateName,
        declared: &NetworkPolicy,
    ) -> Result<RunEndpoint, String> {
        let networks = self.of(tenant_id, run).await?;
        if self.edge_host(run).is_some() {
            return Err("an image is not built on an edge host".to_string());
        }
        networks.place_build(run, tenant_id, state, declared).await
    }

    async fn release_build(&self, run: Uuid, endpoint: &RunEndpoint) {
        self.given_by(run).release_build(run, endpoint).await;
    }

    async fn adopt_step(
        &self,
        run: Uuid,
        tenant_id: &TenantId,
        state: &StateName,
        declared: &NetworkPolicy,
        endpoint: &RunEndpoint,
    ) -> Result<(), String> {
        let networks = self.of(tenant_id, run).await?;
        networks
            .adopt_step(run, tenant_id, state, declared, endpoint)
            .await
    }

    async fn end_run(&self, run: Uuid) {
        let edge = self.edge_host(run);
        self.given_by(run).end_run(run).await;
        let Some(runs) = self.here.get() else {
            return;
        };
        // A run none of whose steps was placed has no network to end it.
        runs.end(run);
        if let Some(edge) = edge {
            // Looked at under the lock: the next run on the host is held
            // before it asks for its networks.
            let mut hosts = self.hosts.lock();
            if !runs.any_on(edge) {
                hosts.remove(&edge);
            }
        }
    }

    // What a process that has since died left is on this node's own engine.

    async fn left_runs(&self) -> Vec<Uuid> {
        self.hosted.left_runs().await
    }

    async fn hold_left(&self, run: Uuid, addresses: &[Ipv4Addr]) -> Result<(), String> {
        self.hosted.hold_left(run, addresses).await
    }

    async fn end_left(&self, run: Uuid) {
        self.hosted.end_left(run).await;
    }
}

#[async_trait]
impl ServiceNetworks for PlacedNetworks {
    async fn place_service(
        &self,
        run: Uuid,
        tenant_id: &TenantId,
        state: &StateName,
        service: &ContainerService,
        peers: HashMap<String, IpAddr>,
    ) -> Result<RunEndpoint, String> {
        let networks = self.of(tenant_id, run).await?;
        networks
            .place_service(run, tenant_id, state, service, peers)
            .await
    }

    /// What a process that has since died left is on this node's own engine.
    async fn adopt_service(
        &self,
        place: &ServicePlace,
        peers: HashMap<String, IpAddr>,
    ) -> Result<(), String> {
        self.hosted.adopt_service(place, peers).await
    }

    async fn release_service(&self, run: Uuid, endpoint: &RunEndpoint) {
        self.given_by(run).release_service(run, endpoint).await;
    }

    async fn accepts(&self, run: Uuid, address: SocketAddr) -> Result<(), String> {
        self.given_by(run).accepts(run, address).await
    }
}

/// Runs a container step where its run's networks are.
pub struct PlacedRunner {
    hosted: Arc<dyn ContainerStepRunner>,
    executions: Arc<dyn WorkflowExecutionRepository>,
    here: EdgeRunsHere,
}

impl PlacedRunner {
    pub fn new(
        hosted: Arc<dyn ContainerStepRunner>,
        executions: Arc<dyn WorkflowExecutionRepository>,
        here: EdgeRunsHere,
    ) -> Self {
        Self {
            hosted,
            executions,
            here,
        }
    }

    /// The runs that hold the network `config`'s container is on, where it is
    /// an edge host's; `None` for a container of this node. A container of an
    /// edge host's run that is no longer held here is refused.
    async fn edge_runs_of(
        &self,
        config: &ContainerStepConfig,
    ) -> Result<Option<&Arc<EdgeRuns>>, ContainerStepError> {
        let held = self.here.get().filter(|runs| runs.holds(config));
        if held.is_some() {
            return Ok(held);
        }
        let network = config.run_endpoint.as_ref().map(|on| on.network.as_str());
        let Some(run) = network.and_then(run_of_network) else {
            return Ok(None);
        };
        match self.recorded_edge(config.tenant_id.as_ref(), run).await {
            Ok(None) => Ok(None),
            Ok(Some(edge)) => Err(ContainerStepError::DockerError(format!(
                "the run is on edge host {edge} and is no longer held here, so the step was not run; it is not run hosted instead"
            ))),
            Err(e) => {
                tracing::warn!(execution_id = %run, error = %e, "where a step's run is placed could not be read");
                Err(ContainerStepError::DockerError(
                    "where the step's run is placed could not be read, so the step was not run"
                        .to_string(),
                ))
            }
        }
    }

    /// The edge host on `run`'s record. A step that names no tenant is read
    /// under the run's own.
    async fn recorded_edge(
        &self,
        tenant: Option<&TenantId>,
        run: Uuid,
    ) -> Result<Option<Uuid>, RepositoryError> {
        let run = ExecutionId(run);
        let tenant = match tenant {
            Some(tenant) => Some(tenant.clone()),
            None => self.executions.find_tenant_id_by_execution(run).await?,
        };
        let Some(tenant) = tenant else {
            return Ok(None);
        };
        let record = self.executions.find_by_id_for_tenant(&tenant, run).await?;
        Ok(record.and_then(|record| record.edge_id))
    }
}

#[async_trait]
impl ContainerStepRunner for PlacedRunner {
    async fn run_step(
        &self,
        config: ContainerStepConfig,
    ) -> Result<ContainerStepResult, ContainerStepError> {
        match self.edge_runs_of(&config).await? {
            Some(runs) => runs.run_step(config).await,
            None => self.hosted.run_step(config).await,
        }
    }

    async fn run_step_mounted_as(
        &self,
        config: ContainerStepConfig,
        mounts: ExecutionId,
    ) -> Result<ContainerStepResult, ContainerStepError> {
        match self.edge_runs_of(&config).await? {
            Some(runs) => runs.run_step(config).await,
            None => self.hosted.run_step_mounted_as(config, mounts).await,
        }
    }

    async fn run_step_called(
        &self,
        config: ContainerStepConfig,
        mounts: ExecutionId,
        call: Option<StepCall<'_>>,
    ) -> Result<ContainerStepResult, ContainerStepError> {
        match self.edge_runs_of(&config).await? {
            Some(runs) => runs.run_step_called(config, mounts, call).await,
            None => self.hosted.run_step_called(config, mounts, call).await,
        }
    }

    async fn find_step(&self, execution_id: ExecutionId) -> Option<String> {
        if let Some(runs) = self.here.get() {
            if let Some(step) = runs.find_step(execution_id).await {
                return Some(step);
            }
        }
        self.hosted.find_step(execution_id).await
    }

    async fn resume_step(
        &self,
        container: &str,
        config: ContainerStepConfig,
    ) -> Result<ContainerStepResult, ContainerStepError> {
        self.hosted.resume_step(container, config).await
    }

    async fn remove_step(&self, container: &str) {
        // An edge host's step is named by a UUID, an engine's container by a
        // longer id.
        match (Uuid::try_parse(container), self.here.get()) {
            (Ok(_), Some(runs)) => runs.remove_step(container).await,
            _ => self.hosted.remove_step(container).await,
        }
    }

    async fn left_steps(&self, run: Uuid) -> Vec<LeftStep> {
        self.hosted.left_steps(run).await
    }

    async fn env_of_left(
        &self,
        left: &LeftStep,
    ) -> Result<std::collections::HashMap<String, String>, ContainerStepError> {
        self.hosted.env_of_left(left).await
    }

    async fn take_over_step(
        &self,
        left: &LeftStep,
        config: ContainerStepConfig,
    ) -> Result<ContainerStepResult, ContainerStepError> {
        self.hosted.take_over_step(left, config).await
    }

    async fn remove_left(&self, left: &LeftStep) {
        self.hosted.remove_left(left).await;
    }
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0

//! A container state's services (AEGIS ADR-169, Update of 2026-12-19, where a
//! service is declared).
//!
//! The worker asks for a state's services before the state's steps and asks
//! to stop them when the state ends, whatever its outcome. Each service is a
//! container on the run's service network. The state's steps start once
//! every declared port of every service accepts a TCP connection from the
//! network layer. A step reaches a service only through the network layer,
//! under a `network.peers` rule: the services' addresses are the state's
//! peers, which [`StatePeers`] hands to each step's binding. A service that
//! names peers of its own starts once every service before it is ready, and
//! reaches them the same way. A run's services still running when the run
//! ends are removed with it.
//!
//! A service outlives the process that started it. The next one takes up the
//! services of the runs that go on ([`StateServicesUseCase::take_up_left`]),
//! so that a step sent again after a restart still has them.

use crate::application::held_runs::RunRecords;
use crate::domain::network_policy::NetworkPolicy;
use crate::domain::runtime::{ContainerResources, RunEndpoint};
use crate::domain::tenant::TenantId;
use crate::domain::workflow::{ContainerService, StateName};
use crate::domain::workspace_secrets::{openings, scrub_lines, SecretValues};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};

/// How long a state's services have to open their ports, at most.
pub const SERVICES_READY_WITHIN: Duration = Duration::from_secs(600);

/// How often a service's ports are tried while it starts.
const READINESS_POLL: Duration = Duration::from_millis(500);

/// Whose a service is, where it is and what it may reach: what its container
/// says of it to a process that did not start it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServicePlace {
    pub run: uuid::Uuid,
    pub tenant_id: TenantId,
    pub state: StateName,
    /// Its peer name.
    pub service: String,
    /// Its own policy, as its state declares it.
    pub network: Option<NetworkPolicy>,
    pub endpoint: RunEndpoint,
}

/// A service's container that a process that has since died started, as the
/// engine still holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeftService {
    /// The engine's id of the container.
    pub container: String,
    pub running: bool,
    /// `None` when the container does not say.
    pub place: Option<ServicePlace>,
}

/// What became of the services the last process left.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LeftSettled {
    pub taken_up: usize,
    pub removed: usize,
}

/// A service's container, as an engine starts, inspects and removes it.
#[async_trait::async_trait]
pub trait ServiceContainers: Send + Sync {
    /// Start `service` of `state` in run `execution_id` at `endpoint`; the
    /// container's id. `secrets` are the values of the references its env
    /// names, which stand in it as they are written.
    async fn start_service(
        &self,
        execution_id: uuid::Uuid,
        tenant_id: &TenantId,
        state: &StateName,
        service: &ContainerService,
        endpoint: &RunEndpoint,
        secrets: &SecretValues,
    ) -> Result<String, String>;
    /// Why the container is no longer running, or `None` while it runs. The
    /// `secrets` it was started with are taken out of its output before that
    /// is cut, so that no half of one is left.
    async fn exited(&self, container_id: &str, secrets: &SecretValues) -> Option<String>;
    /// Remove the container, running or not.
    async fn remove_service(&self, container_id: &str);
    /// Every service container the engine holds. Asked at start, before any
    /// run, when a process that has since died started them all. By default,
    /// none.
    async fn left_services(&self) -> Result<Vec<LeftService>, String> {
        Ok(Vec::new())
    }
}

/// The size each service of a state names, read from the run's own manifest:
/// the worker's request does not carry it.
#[async_trait::async_trait]
pub trait ServiceResources: Send + Sync {
    /// By service name, every service of the state; one that is absent is not
    /// the state's, and does not start.
    async fn of_state(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        state: &StateName,
    ) -> Result<HashMap<String, ContainerResources>, String>;
}

/// Where the `((secret.PATH#FIELD))` references of a service's env are read:
/// the run's own workspace, under the rules a step's are read by (AEGIS
/// ADR-169, Update of 2026-12-24, item 7).
#[async_trait::async_trait]
pub trait ServiceSecrets: Send + Sync {
    /// The value of each reference in the env of `service` of `state`; the
    /// refusal is a sentence that names a reference and never a value.
    async fn of_service(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        state: &StateName,
        service: &ContainerService,
    ) -> Result<SecretValues, String>;
}

/// Which runs, in which of their states, may have an image pulled with their
/// workspace's registry credentials (aegis-architecture ITEM-590).
#[async_trait::async_trait]
pub trait RegistryCredentialUse: Send + Sync {
    /// Refuse `state` of `run` of `tenant_id` the registry credentials
    /// `named`, as the manifest writes them, when it may not use them; the
    /// refusal is a sentence.
    async fn may_use(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        state: &StateName,
        named: &str,
    ) -> Result<(), String>;
}

/// A service's place on the run's service network.
#[async_trait::async_trait]
pub trait ServiceNetworks: Send + Sync {
    /// Place `service` on run `run`'s service network, bound to its own
    /// policy as the run's context bounds it. `peers` are the state's services
    /// before it, which its `peers` rules name.
    async fn place_service(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        state: &StateName,
        service: &ContainerService,
        peers: HashMap<String, IpAddr>,
    ) -> Result<RunEndpoint, String>;
    /// Bind the service still running at `place` after this process
    /// restarted, as [`Self::place_service`] bound it, with `peers` as its
    /// state's services. By default, refused.
    async fn adopt_service(
        &self,
        _place: &ServicePlace,
        _peers: HashMap<String, IpAddr>,
    ) -> Result<(), String> {
        Err("this node's run networks do not outlive its process".to_string())
    }
    /// Give the service's address back.
    async fn release_service(&self, run: uuid::Uuid, endpoint: &RunEndpoint);
    /// Whether `address` accepts a TCP connection from the network layer.
    async fn accepts(&self, run: uuid::Uuid, address: SocketAddr) -> Result<(), String>;
}

/// Each running state's services, by peer name, at their addresses on the
/// run's service network: what a step of the state may reach under its
/// `peers` rules.
#[derive(Default)]
pub struct StatePeers {
    peers: parking_lot::RwLock<HashMap<(uuid::Uuid, String), HashMap<String, IpAddr>>>,
}

impl StatePeers {
    pub fn new() -> Self {
        Self::default()
    }

    /// The peers of `state` in run `run`: none when it runs no services.
    pub fn of(&self, run: uuid::Uuid, state: &StateName) -> HashMap<String, IpAddr> {
        self.peers
            .read()
            .get(&(run, state.as_str().to_string()))
            .cloned()
            .unwrap_or_default()
    }

    fn set(&self, run: uuid::Uuid, state: &StateName, peers: HashMap<String, IpAddr>) {
        self.peers
            .write()
            .insert((run, state.as_str().to_string()), peers);
    }

    fn clear(&self, run: uuid::Uuid, state: &StateName) {
        self.peers
            .write()
            .remove(&(run, state.as_str().to_string()));
    }
}

/// A service the use case started, as it is answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartedService {
    pub name: String,
    pub address: Ipv4Addr,
}

/// One state's services while they start and run, `None` before and after.
/// Its lock is held while they start, so only that state waits.
type StateSlot = Arc<tokio::sync::Mutex<Option<Vec<RunningService>>>>;

struct RunningService {
    name: String,
    container_id: Option<String>,
    endpoint: RunEndpoint,
    /// What its env was given, taken out of what is told of its end.
    secrets: SecretValues,
    /// The tenant the state's services were started in; only a stop in
    /// that tenant removes them (ITEM-73).
    tenant_id: TenantId,
    /// Started by a process that has since died.
    left: bool,
}

/// The started services by peer name, at their addresses.
fn addresses(started: &[RunningService]) -> HashMap<String, IpAddr> {
    started
        .iter()
        .map(|s| (s.name.clone(), IpAddr::V4(s.endpoint.address)))
        .collect()
}

/// Starts and removes container states' services.
pub struct StateServicesUseCase {
    containers: Arc<dyn ServiceContainers>,
    networks: parking_lot::RwLock<Option<Arc<dyn ServiceNetworks>>>,
    /// Unset: every service counts as one that names no size.
    resources: std::sync::OnceLock<Arc<dyn ServiceResources>>,
    /// Unset: no service of a team's run is pulled with registry credentials.
    credential_use: std::sync::OnceLock<Arc<dyn RegistryCredentialUse>>,
    /// Unset: a service whose env names a secret is refused.
    secrets: std::sync::OnceLock<Arc<dyn ServiceSecrets>>,
    peers: Arc<StatePeers>,
    runs: std::sync::OnceLock<Arc<dyn crate::domain::proposed_run::ProposedRuns>>,
    ready_within: Duration,
    running: tokio::sync::Mutex<HashMap<(uuid::Uuid, String), StateSlot>>,
    /// This node's image store, which says which run built an unpushed
    /// image (aegis-architecture ITEM-287). Unset: a service naming an image
    /// only the store holds is refused.
    local_images: parking_lot::RwLock<Option<Arc<dyn crate::domain::image_build::LocalImages>>>,
}

impl StateServicesUseCase {
    pub fn new(containers: Arc<dyn ServiceContainers>, peers: Arc<StatePeers>) -> Self {
        Self {
            containers,
            networks: parking_lot::RwLock::new(None),
            resources: std::sync::OnceLock::new(),
            credential_use: std::sync::OnceLock::new(),
            secrets: std::sync::OnceLock::new(),
            peers,
            runs: std::sync::OnceLock::new(),
            ready_within: SERVICES_READY_WITHIN,
            running: tokio::sync::Mutex::new(HashMap::new()),
            local_images: parking_lot::RwLock::new(None),
        }
    }

    /// Read which run built each unpushed image from `images`, this node's
    /// store (aegis-architecture ITEM-287).
    pub fn set_local_images(&self, images: Arc<dyn crate::domain::image_build::LocalImages>) {
        *self.local_images.write() = Some(images);
    }

    /// The node's run network layer; with none, every service is refused,
    /// as every step is (ADR-169 D8).
    pub fn set_service_networks(&self, networks: Arc<dyn ServiceNetworks>) {
        *self.networks.write() = Some(networks);
    }

    /// Read the services' sizes from `resources`. Wired once at startup.
    pub fn set_service_resources(&self, resources: Arc<dyn ServiceResources>) {
        let _ = self.resources.set(resources);
    }

    /// Read the secrets the services' env names from `secrets`. Wired once at
    /// startup; a second call is ignored.
    pub fn set_service_secrets(&self, secrets: Arc<dyn ServiceSecrets>) {
        let _ = self.secrets.set(secrets);
    }

    /// The secrets the env of `service` names; nothing is asked for one that
    /// names none.
    async fn secrets_of(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        state: &StateName,
        service: &ContainerService,
    ) -> Result<SecretValues, String> {
        if service.env.values().all(|value| openings(value) == 0) {
            return Ok(SecretValues::new());
        }
        match self.secrets.get() {
            Some(secrets) => secrets.of_service(tenant_id, run, state, service).await,
            None => Err("this node has no secret store for a step's ((secret.…))".to_string()),
        }
    }

    /// Which runs read no vault: a service of one that names registry
    /// credentials is refused, as a step is (Carbon Forge ADR-0217, Update of
    /// 2026-12-23, C1). Wired once at startup; a second call is ignored.
    pub fn set_proposed_runs(&self, runs: Arc<dyn crate::domain::proposed_run::ProposedRuns>) {
        let _ = self.runs.set(runs);
    }

    /// Hold a service that names registry credentials to the rule a step is
    /// held to. Wired once at startup; a second call is ignored.
    pub fn set_credential_use(&self, credential_use: Arc<dyn RegistryCredentialUse>) {
        let _ = self.credential_use.set(credential_use);
    }

    /// The peers every step's binding reads.
    pub fn peers(&self) -> Arc<StatePeers> {
        self.peers.clone()
    }

    #[cfg(test)]
    fn with_ready_within(mut self, ready_within: Duration) -> Self {
        self.ready_within = ready_within;
        self
    }

    /// Settle the services the last process left on this node's engine. Those
    /// of a run that goes on are its state's again: its steps reach them and
    /// its end removes them. The others are removed: those of a run on record
    /// as ended, those that do not say whose they are, and those whose place
    /// on the run's networks cannot be taken up. With no `records`, no run
    /// outlived the process; with no network layer, no service can be reached.
    ///
    /// Called once at start, after [`Self::set_service_networks`] and before
    /// any service is started.
    pub async fn take_up_left(&self, records: Option<&dyn RunRecords>) -> LeftSettled {
        let mut settled = LeftSettled::default();
        let left = match self.containers.left_services().await {
            Ok(left) => left,
            Err(e) => {
                warn!(error = %e, "the services the last process left could not be listed");
                return settled;
            }
        };
        let runs: Vec<uuid::Uuid> = left
            .iter()
            .filter_map(|service| service.place.as_ref().map(|place| place.run))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let networks = self.networks.read().clone();
        let goes_on: HashSet<uuid::Uuid> = match (records, &networks) {
            (Some(records), Some(_)) if !runs.is_empty() => {
                let ended = records.ended(&runs).await.unwrap_or_else(|e| {
                    // The comparison with the runs' records ends them later.
                    warn!(error = %e, "which runs have ended could not be read; their services are kept");
                    Vec::new()
                });
                runs.into_iter()
                    .filter(|run| !ended.contains(run))
                    .collect()
            }
            _ => HashSet::new(),
        };
        type OfState = Vec<(String, bool, ServicePlace)>;
        let mut states: HashMap<(uuid::Uuid, String), OfState> = HashMap::new();
        for service in left {
            match service.place {
                Some(place) if goes_on.contains(&place.run) => states
                    .entry((place.run, place.state.as_str().to_string()))
                    .or_default()
                    .push((service.container, service.running, place)),
                _ => {
                    self.containers.remove_service(&service.container).await;
                    settled.removed += 1;
                }
            }
        }
        let Some(networks) = networks else {
            return settled;
        };
        for (key, services) in states {
            let run = key.0;
            // A rule of a service names only those declared before it, so it
            // may be told of every one.
            let peers: HashMap<String, IpAddr> = services
                .iter()
                .filter(|(_, running, _)| *running)
                .map(|(_, _, place)| (place.service.clone(), IpAddr::V4(place.endpoint.address)))
                .collect();
            let state = services[0].2.state.clone();
            let mut reachable = HashMap::new();
            let mut taken = Vec::new();
            for (container, running, place) in services {
                if running {
                    if let Err(e) = networks.adopt_service(&place, peers.clone()).await {
                        warn!(execution_id = %run, state = %state, service = %place.service, error = %e, "a service left by the last process could not be taken up and is removed");
                        self.containers.remove_service(&container).await;
                        settled.removed += 1;
                        continue;
                    }
                    let address = IpAddr::V4(place.endpoint.address);
                    reachable.insert(place.service.clone(), address);
                } else {
                    warn!(execution_id = %run, state = %state, service = %place.service, "a service ended while no server watched it");
                }
                taken.push(RunningService {
                    name: place.service,
                    container_id: Some(container),
                    endpoint: place.endpoint,
                    // Only a service that is starting has its end told.
                    secrets: SecretValues::new(),
                    tenant_id: place.tenant_id,
                    left: true,
                });
            }
            if taken.is_empty() {
                continue;
            }
            settled.taken_up += taken.len();
            info!(execution_id = %run, state = %state, services = taken.len(), "a state's services left by the last process are taken up");
            self.peers.set(run, &state, reachable);
            self.running
                .lock()
                .await
                .insert(key, Arc::new(tokio::sync::Mutex::new(Some(taken))));
        }
        settled
    }

    /// Start `services` of `state` in run `run` and answer once every
    /// declared port of every one accepts a TCP connection from the network
    /// layer. Asked again while they run, answers the same and starts nothing;
    /// asked for a tenant other than the one they run in, it refuses. Asked
    /// again after a restart, the answer to the first start was lost and no
    /// step has used what it started: that is removed, and they start anew.
    /// A service that does not start, exits or does not open its ports in
    /// time fails the state with `service <name> of state <STATE> did not
    /// start: <reason>`, and every service of the state is removed.
    pub async fn start(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        state: &StateName,
        services: &[ContainerService],
    ) -> Result<Vec<StartedService>, String> {
        let key = (run, state.as_str().to_string());
        let networks = self.networks.read().clone().ok_or_else(|| {
            "this node has no network layer (spec.network_layer), so it runs no service".to_string()
        })?;
        let slot = self
            .running
            .lock()
            .await
            .entry(key.clone())
            .or_default()
            .clone();
        let mut held = slot.lock().await;
        if let Some(started) = held.as_ref() {
            if started.iter().any(|s| s.tenant_id != *tenant_id) {
                return Err(format!(
                    "state {state} of run {run} has no services in this tenant"
                ));
            }
            if !started.iter().any(|s| s.left) {
                return Ok(started
                    .iter()
                    .map(|s| StartedService {
                        name: s.name.clone(),
                        address: s.endpoint.address,
                    })
                    .collect());
            }
        }
        if let Some(left) = held.take() {
            info!(execution_id = %run, state = %state, services = left.len(), "a state's start is sent again after a restart; what the first one started is removed");
            self.peers.clear(run, state);
            self.remove(run, left, networks.as_ref()).await;
        }
        let did_not_start = |name: &str, reason: String| {
            format!("service {name} of state {state} did not start: {reason}")
        };
        if let Some(service) = services.iter().find(|s| s.registry_credentials.is_some()) {
            if let Some(runs) = self.runs.get() {
                crate::application::run_container_step::may_read_the_vault(
                    runs.as_ref(),
                    tenant_id,
                    run,
                )
                .await
                .map_err(|e| did_not_start(&service.name, e))?;
            }
        }

        // Every service's image is named in full, as a step's is, before any
        // starts. One only this node's store holds starts only for the run
        // that built it (aegis-architecture ITEM-287).
        let local_images = self.local_images.read().clone();
        let mut images = Vec::with_capacity(services.len());
        for service in services {
            let image = crate::domain::step_image::of_this_node()
                .admit_in_run(local_images.as_deref(), &service.image, tenant_id, run)
                .await
                .map_err(|e| did_not_start(&service.name, e))?;
            images.push(image);
        }

        for service in services {
            let Some(named) = service.registry_credentials.as_deref() else {
                continue;
            };
            let may_use = match self.credential_use.get() {
                Some(credential_use) => credential_use.may_use(tenant_id, run, state, named).await,
                None if tenant_id.is_team() => Err(
                    "this node cannot read who started the run, so a team's registry_credentials are not used"
                        .to_string(),
                ),
                None => Ok(()),
            };
            may_use.map_err(|e| did_not_start(&service.name, e))?;
        }

        let mut left = self.ready_within;
        let sizes = match self.resources.get() {
            Some(resources) => {
                let sizes = resources.of_state(tenant_id, run, state).await?;
                if let Some(other) = services.iter().find(|s| !sizes.contains_key(&s.name)) {
                    return Err(did_not_start(
                        &other.name,
                        "the run's workflow was changed and no longer has it".to_string(),
                    ));
                }
                sizes
            }
            None => HashMap::new(),
        };
        let services: Vec<ContainerService> = services
            .iter()
            .zip(images)
            .map(|(service, image)| ContainerService {
                image,
                resources: sizes.get(&service.name).cloned(),
                ..service.clone()
            })
            .collect();
        let services = services.as_slice();

        // Every service's secrets are read before any starts, so one that may
        // not be read starts none.
        let mut secrets = Vec::with_capacity(services.len());
        for service in services {
            let read = self.secrets_of(run, tenant_id, state, service).await;
            secrets.push(read.map_err(|e| did_not_start(&service.name, e))?);
        }

        let mut started: Vec<RunningService> = Vec::new();
        let outcome: Result<(), String> = async {
            for (service, secrets) in services.iter().zip(secrets) {
                let names_peers = service
                    .network
                    .as_ref()
                    .is_some_and(|policy| !policy.peers.is_empty());
                let peers = if names_peers {
                    let before = &services[..started.len()];
                    self.wait_until_ready(
                        run,
                        before,
                        &started,
                        networks.as_ref(),
                        &did_not_start,
                        &mut left,
                    )
                    .await?;
                    addresses(&started)
                } else {
                    HashMap::new()
                };
                let endpoint = networks
                    .place_service(run, tenant_id, state, service, peers)
                    .await
                    .map_err(|e| did_not_start(&service.name, e))?;
                started.push(RunningService {
                    name: service.name.clone(),
                    container_id: None,
                    endpoint: endpoint.clone(),
                    secrets,
                    tenant_id: tenant_id.clone(),
                    left: false,
                });
                let placed = started.last_mut().expect("just pushed");
                let secrets = &placed.secrets;
                let id = self
                    .containers
                    .start_service(run, tenant_id, state, service, &endpoint, secrets)
                    .await
                    .map_err(|e| did_not_start(&service.name, scrub_lines(&e, secrets)))?;
                placed.container_id = Some(id);
            }
            self.wait_until_ready(
                run,
                services,
                &started,
                networks.as_ref(),
                &did_not_start,
                &mut left,
            )
            .await
        }
        .await;

        if let Err(error) = outcome {
            warn!(execution_id = %run, state = %state, error = %error, "a state's services did not start");
            self.remove(run, started, networks.as_ref()).await;
            drop(held);
            self.forget_if_empty(&key, slot).await;
            return Err(error);
        }
        let answered = started
            .iter()
            .map(|s| StartedService {
                name: s.name.clone(),
                address: s.endpoint.address,
            })
            .collect();
        self.peers.set(run, state, addresses(&started));
        info!(execution_id = %run, state = %state, services = started.len(), "a state's services are ready");
        *held = Some(started);
        Ok(answered)
    }

    /// Drop the entry of a state with no service running, unless another
    /// call holds it. Under the map's lock no call can take it up meanwhile.
    async fn forget_if_empty(&self, key: &(uuid::Uuid, String), slot: StateSlot) {
        let mut running = self.running.lock().await;
        // The map's own and this one.
        let unshared = Arc::strong_count(&slot) == 2;
        if unshared && slot.try_lock().is_ok_and(|held| held.is_none()) {
            running.remove(key);
        }
    }

    /// Wait for every port of `services`, for no longer than `left`, which is
    /// what remains of the state's one bound and is lessened by the wait.
    async fn wait_until_ready(
        &self,
        run: uuid::Uuid,
        services: &[ContainerService],
        started: &[RunningService],
        networks: &dyn ServiceNetworks,
        did_not_start: &(dyn Fn(&str, String) -> String + Sync),
        left: &mut Duration,
    ) -> Result<(), String> {
        let began = tokio::time::Instant::now();
        let deadline = began + *left;
        let mut waiting: Vec<(usize, u16)> = services
            .iter()
            .enumerate()
            .flat_map(|(i, s)| s.ports.iter().map(move |p| (i, *p)))
            .collect();
        let mut last_refusal: HashMap<usize, String> = HashMap::new();
        loop {
            let mut still = Vec::new();
            for (i, port) in waiting {
                let address = SocketAddr::new(IpAddr::V4(started[i].endpoint.address), port);
                match networks.accepts(run, address).await {
                    Ok(()) => {}
                    Err(e) => {
                        last_refusal.insert(i, format!("port {port}: {e}"));
                        still.push((i, port));
                    }
                }
            }
            if still.is_empty() {
                *left = left.saturating_sub(began.elapsed());
                return Ok(());
            }
            for (i, _) in &still {
                let service = &started[*i];
                let id = service.container_id.as_deref().unwrap_or_default();
                if let Some(reason) = self.containers.exited(id, &service.secrets).await {
                    return Err(did_not_start(&services[*i].name, reason));
                }
            }
            if tokio::time::Instant::now() >= deadline {
                let (i, port) = still[0];
                let detail = last_refusal
                    .remove(&i)
                    .unwrap_or_else(|| format!("port {port} is not open"));
                return Err(did_not_start(
                    &services[i].name,
                    format!(
                        "port {port} did not accept a connection within {}s ({detail})",
                        self.ready_within.as_secs()
                    ),
                ));
            }
            waiting = still;
            tokio::time::sleep(READINESS_POLL).await;
        }
    }

    /// Remove the services of `state` in run `run`, acting in `tenant_id`;
    /// how many were removed. A state with none running is a no-op, and so
    /// is one whose services were started in another tenant: they, their
    /// addresses and their peers are kept (ITEM-73).
    pub async fn stop(&self, run: uuid::Uuid, tenant_id: &TenantId, state: &StateName) -> usize {
        self.remove_state(run, Some(tenant_id), state).await
    }

    /// Remove the services of `state` in run `run`; with `owner`, only when
    /// every one of them was started in that tenant.
    async fn remove_state(
        &self,
        run: uuid::Uuid,
        owner: Option<&TenantId>,
        state: &StateName,
    ) -> usize {
        let key = (run, state.as_str().to_string());
        let slot = self.running.lock().await.get(&key).cloned();
        let mut started = None;
        if let Some(slot) = slot {
            let mut held = slot.lock().await;
            if let (Some(owner), Some(running)) = (owner, held.as_ref()) {
                if running.iter().any(|s| &s.tenant_id != owner) {
                    warn!(execution_id = %run, state = %state, "a stop in a tenant other than the state's removed nothing");
                    return 0;
                }
            }
            started = held.take();
            drop(held);
            self.forget_if_empty(&key, slot).await;
        }
        self.peers.clear(run, state);
        let Some(started) = started else {
            return 0;
        };
        let count = started.len();
        let networks = self.networks.read().clone();
        match networks {
            Some(networks) => self.remove(run, started, networks.as_ref()).await,
            None => {
                for service in started {
                    if let Some(id) = service.container_id {
                        self.containers.remove_service(&id).await;
                    }
                }
            }
        }
        info!(execution_id = %run, state = %state, removed = count, "a state's services are removed");
        count
    }

    /// Remove every service of run `run` still running, at the run's end.
    pub async fn stop_run(&self, run: uuid::Uuid) -> usize {
        let states: Vec<String> = self
            .running
            .lock()
            .await
            .keys()
            .filter(|(r, _)| *r == run)
            .map(|(_, state)| state.clone())
            .collect();
        let mut removed = 0;
        for state in states {
            if let Ok(state) = StateName::new(&state) {
                removed += self.remove_state(run, None, &state).await;
            }
        }
        removed
    }

    async fn remove(
        &self,
        run: uuid::Uuid,
        started: Vec<RunningService>,
        networks: &dyn ServiceNetworks,
    ) {
        for service in started {
            if let Some(id) = &service.container_id {
                self.containers.remove_service(id).await;
            }
            networks.release_service(run, &service.endpoint).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::network_policy::{NetworkPolicy, PeerRule};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// The env and the secrets a service was started with.
    type Given = (HashMap<String, String>, SecretValues);

    #[derive(Default)]
    struct FakeContainers {
        started: parking_lot::Mutex<Vec<String>>,
        removed: parking_lot::Mutex<Vec<String>>,
        /// Services whose container exits with this reason.
        exits: HashMap<String, String>,
        /// Services whose container refuses to start.
        refuses: Vec<String>,
        /// The memory each started service names, by its name.
        memory: parking_lot::Mutex<HashMap<String, Option<String>>>,
        /// What each started service was given, by its name.
        given: parking_lot::Mutex<HashMap<String, Given>>,
        /// What the last process left on the engine.
        left: Vec<LeftService>,
    }

    /// Reads this value for each secret a service names, or refuses so.
    struct Vault(Result<String, &'static str>);

    #[async_trait::async_trait]
    impl ServiceSecrets for Vault {
        async fn of_service(
            &self,
            _: &TenantId,
            _: uuid::Uuid,
            _: &StateName,
            service: &ContainerService,
        ) -> Result<SecretValues, String> {
            let value = self.0.clone()?;
            let mut values = SecretValues::new();
            for text in service.env.values() {
                for (_, reference) in crate::domain::workspace_secrets::references(text)? {
                    values.insert(reference, value.clone());
                }
            }
            Ok(values)
        }
    }

    /// [`postgres`] whose password is a secret of its run's workspace.
    fn postgres_with_a_secret() -> ContainerService {
        let named = "((secret.db/main#password))".to_string();
        ContainerService {
            env: HashMap::from([("POSTGRES_PASSWORD".to_string(), named)]),
            ..postgres()
        }
    }

    /// AEGIS ADR-169, Update of 2026-12-24, item 7: the engine is given the
    /// value of each secret a service names, beside the env that names it.
    #[tokio::test]
    async fn a_service_starts_with_the_secrets_its_env_names() {
        let value = uuid::Uuid::new_v4().to_string();
        let containers = Arc::new(FakeContainers::default());
        let services = use_case(
            containers.clone(),
            Arc::new(FakeNetworks::new(vec![], vec![])),
        );
        services.set_service_secrets(Arc::new(Vault(Ok(value.clone()))));
        services
            .start(
                uuid::Uuid::new_v4(),
                &TenantId::consumer(),
                &test_state(),
                &[postgres_with_a_secret(), redis()],
            )
            .await
            .expect("the services start");
        let given = containers.given.lock();
        let (env, secrets) = &given["postgres"];
        assert_eq!(env["POSTGRES_PASSWORD"], "((secret.db/main#password))");
        assert!(secrets.values().eq([&value]));
        assert!(given["redis"].1.is_empty(), "it names none");
    }

    /// A service whose run may not read its secret fails the state in the
    /// sentence a step gets, and so does one on a node with no secret store.
    /// No service of the state is given a place.
    #[tokio::test]
    async fn a_service_that_may_not_read_its_secret_is_refused_before_any_starts() {
        use crate::domain::proposed_run::PROPOSED_RUN_READS_NO_VAULT;
        for (vault, sentence) in [
            (
                Some(Vault(Err(PROPOSED_RUN_READS_NO_VAULT))),
                PROPOSED_RUN_READS_NO_VAULT,
            ),
            (None, "this node has no secret store"),
        ] {
            let containers = Arc::new(FakeContainers::default());
            let networks = Arc::new(FakeNetworks::new(vec![], vec![]));
            let services = use_case(containers.clone(), networks.clone());
            if let Some(vault) = vault {
                services.set_service_secrets(Arc::new(vault));
            }
            let refused = services
                .start(
                    uuid::Uuid::new_v4(),
                    &TenantId::consumer(),
                    &test_state(),
                    &[redis(), postgres_with_a_secret()],
                )
                .await
                .expect_err("refused");
            let expected = format!("service postgres of state TEST did not start: {sentence}");
            assert!(refused.starts_with(&expected), "{refused}");
            assert!(containers.started.lock().is_empty());
            assert!(networks.placed.lock().is_empty());
        }
    }

    /// What is told of a service that did not start or that ended early names
    /// its secret and never holds the value.
    #[tokio::test]
    async fn a_services_failure_is_told_without_its_secrets() {
        let value = uuid::Uuid::new_v4().to_string();
        let ended = FakeContainers {
            exits: HashMap::from([("postgres".to_string(), format!("no role {value}"))]),
            ..Default::default()
        };
        let refused = FakeContainers {
            refuses: vec!["postgres".to_string()],
            ..Default::default()
        };
        for containers in [ended, refused] {
            let services = use_case(
                Arc::new(containers),
                Arc::new(FakeNetworks::new(vec![5432], vec![])),
            );
            services.set_service_secrets(Arc::new(Vault(Ok(value.clone()))));
            let told = services
                .start(
                    uuid::Uuid::new_v4(),
                    &TenantId::consumer(),
                    &test_state(),
                    &[postgres_with_a_secret()],
                )
                .await
                .expect_err("the state fails");
            assert!(told.contains("[secret db/main#password]"), "{told}");
            assert!(!told.contains(&value), "{told}");
        }
    }

    /// The manifest gives postgres a size and redis none.
    struct PostgresIsSized;

    #[async_trait::async_trait]
    impl ServiceResources for PostgresIsSized {
        async fn of_state(
            &self,
            _: &TenantId,
            _: uuid::Uuid,
            _: &StateName,
        ) -> Result<HashMap<String, ContainerResources>, String> {
            let sized = |cpu, memory: Option<&str>| ContainerResources {
                cpu,
                memory: memory.map(str::to_string),
                timeout: None,
            };
            Ok(HashMap::from([
                ("postgres".to_string(), sized(Some(500), Some("1Gi"))),
                ("redis".to_string(), sized(None, None)),
            ]))
        }
    }

    /// The worker does not send a service's size, so it is read from the
    /// run's manifest (AEGIS ADR-152, Update `steps-by-size-2026-12-23`).
    #[tokio::test]
    async fn a_service_starts_with_the_size_its_manifest_names() {
        let containers = Arc::new(FakeContainers::default());
        let use_case = use_case(
            containers.clone(),
            Arc::new(FakeNetworks::new(vec![], vec![])),
        );
        use_case.set_service_resources(Arc::new(PostgresIsSized));
        use_case
            .start(
                uuid::Uuid::new_v4(),
                &TenantId::consumer(),
                &test_state(),
                &[postgres(), redis()],
            )
            .await
            .unwrap();
        let memory = containers.memory.lock();
        assert_eq!(memory["postgres"].as_deref(), Some("1Gi"));
        assert_eq!(memory["redis"], None, "the runner limits it to 2 GiB");
    }

    /// A service the manifest does not have was not counted in its state's
    /// room, so none of the state's services starts.
    #[tokio::test]
    async fn a_service_its_manifest_does_not_have_is_not_started() {
        let containers = Arc::new(FakeContainers::default());
        let use_case = use_case(
            containers.clone(),
            Arc::new(FakeNetworks::new(vec![], vec![])),
        );
        use_case.set_service_resources(Arc::new(PostgresIsSized));
        let other = ContainerService {
            name: "other".to_string(),
            ..redis()
        };
        let started = use_case
            .start(
                uuid::Uuid::new_v4(),
                &TenantId::consumer(),
                &test_state(),
                &[postgres(), other],
            )
            .await;
        assert!(started.is_err());
        assert!(containers.started.lock().is_empty());
    }

    #[async_trait::async_trait]
    impl ServiceContainers for FakeContainers {
        async fn start_service(
            &self,
            _: uuid::Uuid,
            _: &TenantId,
            _: &StateName,
            service: &ContainerService,
            _: &RunEndpoint,
            secrets: &SecretValues,
        ) -> Result<String, String> {
            if self.refuses.contains(&service.name) {
                let env: String = secrets.values().map(|v| format!(" with {v}")).collect();
                return Err(format!("image {} could not be pulled{env}", service.image));
            }
            let given = (service.env.clone(), secrets.clone());
            self.given.lock().insert(service.name.clone(), given);
            self.started.lock().push(service.name.clone());
            self.memory.lock().insert(
                service.name.clone(),
                service.resources.as_ref().and_then(|r| r.memory.clone()),
            );
            Ok(format!("ctr-{}", service.name))
        }
        async fn exited(&self, id: &str, secrets: &SecretValues) -> Option<String> {
            let why = self.exits.get(id.trim_start_matches("ctr-"))?;
            Some(scrub_lines(why, secrets))
        }
        async fn remove_service(&self, id: &str) {
            self.removed.lock().push(id.to_string());
        }
        async fn left_services(&self) -> Result<Vec<LeftService>, String> {
            Ok(self.left.clone())
        }
    }

    type Placed = (String, HashMap<String, IpAddr>, usize);

    struct FakeNetworks {
        next: AtomicUsize,
        released: parking_lot::Mutex<Vec<Ipv4Addr>>,
        /// Ports that never open.
        closed: Vec<u16>,
        probes: AtomicUsize,
        /// Ports that open on the second try.
        slow: Vec<u16>,
        /// Ports that open only this long after the first try of any.
        opens_after: HashMap<u16, Duration>,
        first_try: parking_lot::Mutex<Option<tokio::time::Instant>>,
        /// The peers each service was placed with, and how many ports had
        /// been tried by then.
        placed: parking_lot::Mutex<Vec<Placed>>,
        /// The services taken up, by name, with the peers each was bound to.
        adopted: parking_lot::Mutex<HashMap<String, HashMap<String, IpAddr>>>,
        /// Services whose place cannot be taken up.
        lost: Vec<String>,
    }

    impl FakeNetworks {
        fn new(closed: Vec<u16>, slow: Vec<u16>) -> Self {
            Self {
                next: AtomicUsize::new(2),
                released: parking_lot::Mutex::new(Vec::new()),
                closed,
                probes: AtomicUsize::new(0),
                slow,
                opens_after: HashMap::new(),
                first_try: parking_lot::Mutex::new(None),
                placed: parking_lot::Mutex::new(Vec::new()),
                adopted: parking_lot::Mutex::new(HashMap::new()),
                lost: Vec::new(),
            }
        }
    }

    #[async_trait::async_trait]
    impl ServiceNetworks for FakeNetworks {
        async fn place_service(
            &self,
            run: uuid::Uuid,
            _: &TenantId,
            _: &StateName,
            service: &ContainerService,
            peers: HashMap<String, IpAddr>,
        ) -> Result<RunEndpoint, String> {
            self.placed.lock().push((
                service.name.clone(),
                peers,
                self.probes.load(Ordering::SeqCst),
            ));
            let host = self.next.fetch_add(1, Ordering::SeqCst) as u8;
            Ok(RunEndpoint {
                network: format!("aegis-svc-{run}"),
                address: Ipv4Addr::new(10, 1, 0, host),
                nal_address: Ipv4Addr::new(10, 1, 0, 1),
            })
        }
        async fn release_service(&self, _: uuid::Uuid, endpoint: &RunEndpoint) {
            self.released.lock().push(endpoint.address);
        }
        async fn adopt_service(
            &self,
            place: &ServicePlace,
            peers: HashMap<String, IpAddr>,
        ) -> Result<(), String> {
            if self.lost.contains(&place.service) {
                return Err("its network is gone".to_string());
            }
            self.adopted.lock().insert(place.service.clone(), peers);
            Ok(())
        }
        async fn accepts(&self, _: uuid::Uuid, address: SocketAddr) -> Result<(), String> {
            let n = self.probes.fetch_add(1, Ordering::SeqCst);
            let first = *self
                .first_try
                .lock()
                .get_or_insert_with(tokio::time::Instant::now);
            if let Some(after) = self.opens_after.get(&address.port()) {
                if first.elapsed() < *after {
                    return Err("connection refused".to_string());
                }
            }
            if self.closed.contains(&address.port()) {
                return Err("connection refused".to_string());
            }
            if self.slow.contains(&address.port()) && n == 0 {
                return Err("connection refused".to_string());
            }
            Ok(())
        }
    }

    fn postgres() -> ContainerService {
        ContainerService {
            name: "postgres".to_string(),
            image: "postgres:17".to_string(),
            env: HashMap::from([("POSTGRES_PASSWORD".to_string(), "test".to_string())]),
            command: vec![],
            ports: vec![5432],
            registry_credentials: None,
            network: None,
            resources: None,
        }
    }

    fn redis() -> ContainerService {
        ContainerService {
            name: "redis".to_string(),
            image: "redis:7".to_string(),
            env: HashMap::new(),
            command: vec![],
            ports: vec![6379],
            registry_credentials: None,
            network: None,
            resources: None,
        }
    }

    fn use_case(
        containers: Arc<FakeContainers>,
        networks: Arc<FakeNetworks>,
    ) -> StateServicesUseCase {
        let use_case = StateServicesUseCase::new(containers, Arc::new(StatePeers::new()))
            .with_ready_within(Duration::from_millis(1200));
        use_case.set_service_networks(networks);
        use_case
    }

    fn test_state() -> StateName {
        StateName::new("TEST").expect("state name")
    }

    /// Wait until `containers` has started `count` services.
    async fn until_started(containers: &FakeContainers, count: usize) {
        while containers.started.lock().len() < count {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// A state asked to stop while its services start loses them once they
    /// have: the stop waits for its own state's start.
    #[tokio::test]
    async fn a_stop_during_a_states_own_start_removes_what_it_started() {
        let containers = Arc::new(FakeContainers::default());
        let networks = Arc::new(FakeNetworks::new(vec![], vec![5432]));
        let services = Arc::new(use_case(containers.clone(), networks));
        let run = uuid::Uuid::new_v4();
        let starting = {
            let services = services.clone();
            tokio::spawn(async move {
                services
                    .start(run, &TenantId::consumer(), &test_state(), &[postgres()])
                    .await
            })
        };
        until_started(&containers, 1).await;

        assert_eq!(services.stop_run(run).await, 1);
        starting.await.unwrap().expect("the services had started");
        assert_eq!(*containers.removed.lock(), ["ctr-postgres"]);
        assert!(services.peers().of(run, &test_state()).is_empty());
    }

    #[tokio::test]
    async fn a_states_services_start_and_become_its_steps_peers() {
        let containers = Arc::new(FakeContainers::default());
        let networks = Arc::new(FakeNetworks::new(vec![], vec![5432]));
        let services = use_case(containers.clone(), networks.clone());
        let run = uuid::Uuid::new_v4();

        let started = services
            .start(
                run,
                &TenantId::consumer(),
                &test_state(),
                &[postgres(), redis()],
            )
            .await
            .expect("the services start");

        assert_eq!(
            started,
            vec![
                StartedService {
                    name: "postgres".into(),
                    address: Ipv4Addr::new(10, 1, 0, 2)
                },
                StartedService {
                    name: "redis".into(),
                    address: Ipv4Addr::new(10, 1, 0, 3)
                },
            ]
        );
        let peers = services.peers().of(run, &test_state());
        assert_eq!(
            peers.get("postgres"),
            Some(&IpAddr::V4(Ipv4Addr::new(10, 1, 0, 2)))
        );
        assert_eq!(
            peers.get("redis"),
            Some(&IpAddr::V4(Ipv4Addr::new(10, 1, 0, 3)))
        );
        assert!(services
            .peers()
            .of(run, &StateName::new("OTHER").unwrap())
            .is_empty());

        let again = services
            .start(
                run,
                &TenantId::consumer(),
                &test_state(),
                &[postgres(), redis()],
            )
            .await
            .expect("asked again");
        assert_eq!(again, started);
        assert_eq!(
            containers.started.lock().len(),
            2,
            "nothing more is started"
        );
    }

    /// A pooler in front of the state's database.
    fn pgbouncer() -> ContainerService {
        ContainerService {
            name: "pgbouncer".to_string(),
            image: "pgbouncer:1".to_string(),
            env: HashMap::from([("DB_HOST".to_string(), "postgres".to_string())]),
            command: vec![],
            ports: vec![6432],
            registry_credentials: None,
            network: Some(NetworkPolicy {
                peers: vec![PeerRule {
                    service: "postgres".to_string(),
                    ports: vec![5432],
                }],
                ..NetworkPolicy::deny_all()
            }),
            resources: None,
        }
    }

    /// zaru ITEM-1719: a service that names a peer is placed with the services
    /// before it as its peers, once every port of theirs is open.
    #[tokio::test]
    async fn a_service_with_a_peer_starts_once_the_services_before_it_are_ready() {
        let containers = Arc::new(FakeContainers::default());
        let networks = Arc::new(FakeNetworks::new(vec![], vec![5432]));
        let services = use_case(containers.clone(), networks.clone());

        services
            .start(
                uuid::Uuid::new_v4(),
                &TenantId::consumer(),
                &test_state(),
                &[postgres(), pgbouncer()],
            )
            .await
            .expect("the services start");

        let placed = networks.placed.lock();
        assert_eq!(placed[0], ("postgres".to_string(), HashMap::new(), 0));
        assert_eq!(
            placed[1],
            (
                "pgbouncer".to_string(),
                HashMap::from([(
                    "postgres".to_string(),
                    IpAddr::V4(Ipv4Addr::new(10, 1, 0, 2))
                )]),
                2
            ),
            "postgres opened its port on the second try, before pgbouncer was placed"
        );
    }

    /// aegis-architecture ITEM-590: on a node that cannot read who started a
    /// run, a team's service names no registry credentials; one that names
    /// none starts.
    #[tokio::test]
    async fn a_teams_service_with_registry_credentials_needs_its_runs_starter() {
        let team = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let networks = Arc::new(FakeNetworks::new(vec![], vec![]));
        let services = use_case(Arc::new(FakeContainers::default()), networks.clone());
        let private = ContainerService {
            registry_credentials: Some("secret:kv/cicd/ghcr".to_string()),
            ..postgres()
        };
        let refused = services
            .start(
                uuid::Uuid::new_v4(),
                &team,
                &test_state(),
                &[redis(), private],
            )
            .await
            .expect_err("refused");
        assert!(refused.contains("service postgres"), "{refused}");
        assert!(networks.placed.lock().is_empty(), "no service has a place");
        services
            .start(uuid::Uuid::new_v4(), &team, &test_state(), &[postgres()])
            .await
            .expect("a service that names none starts");
    }

    /// Answers what the test says for a run that names registry credentials.
    struct Use(Result<(), &'static str>);

    #[async_trait::async_trait]
    impl RegistryCredentialUse for Use {
        async fn may_use(
            &self,
            _: &TenantId,
            _: uuid::Uuid,
            _: &StateName,
            _: &str,
        ) -> Result<(), String> {
            self.0.map_err(str::to_string)
        }
    }

    /// A service that names registry credentials starts only in a run that
    /// may use them; its refusal is the rule's own.
    #[tokio::test]
    async fn a_service_is_held_to_the_rule_on_registry_credentials() {
        let team = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        for answer in [Ok(()), Err("not this run")] {
            let containers = Arc::new(FakeContainers::default());
            let services = use_case(
                containers.clone(),
                Arc::new(FakeNetworks::new(vec![], vec![])),
            );
            services.set_credential_use(Arc::new(Use(answer)));
            let private = ContainerService {
                registry_credentials: Some("secret:kv/cicd/ghcr".to_string()),
                ..postgres()
            };
            let started = services
                .start(uuid::Uuid::new_v4(), &team, &test_state(), &[private])
                .await;
            match answer {
                Ok(()) => assert!(started.is_ok(), "{started:?}"),
                Err(refusal) => {
                    assert!(started.unwrap_err().contains(refusal));
                    assert!(containers.started.lock().is_empty());
                }
            }
        }
    }

    /// A node's rule on registry credentials, as its steps are held to it:
    /// every run may read its workspace's secrets, `app/production` is read
    /// only in the environment production, `DEPLOY` has entered it and `HELD`
    /// has not entered its own.
    struct Node;

    #[async_trait::async_trait]
    impl crate::domain::runtime::ContainerStepRunner for Node {
        async fn run_step(
            &self,
            _: crate::domain::runtime::ContainerStepConfig,
        ) -> Result<
            crate::domain::runtime::ContainerStepResult,
            crate::domain::runtime::ContainerStepError,
        > {
            unreachable!("no step runs here")
        }
    }

    #[async_trait::async_trait]
    impl crate::domain::proposed_run::ProposedRuns for Node {
        async fn vault_refusal(
            &self,
            _: &TenantId,
            _: uuid::Uuid,
        ) -> anyhow::Result<Option<&'static str>> {
            Ok(None)
        }
    }

    #[async_trait::async_trait]
    impl crate::domain::workspace_secrets::SecretReaders for Node {
        async fn read_refusal(
            &self,
            _: &TenantId,
            _: uuid::Uuid,
        ) -> anyhow::Result<Option<&'static str>> {
            Ok(None)
        }
    }

    #[async_trait::async_trait]
    impl crate::application::deploy_environment_service::StateEnvironments for Node {
        async fn admitted(
            &self,
            _: &TenantId,
            _: uuid::Uuid,
            state: &str,
        ) -> Result<Option<String>, String> {
            match state {
                "DEPLOY" => Ok(Some("production".to_string())),
                "HELD" => Err("not entered".to_string()),
                _ => Ok(None),
            }
        }

        async fn check_scopes(
            &self,
            _: &TenantId,
            entered: Option<&str>,
            paths: &[String],
        ) -> Result<(), String> {
            if entered != Some("production") && paths.iter().any(|p| p == "app/production") {
                return Err("read only in the environment production".to_string());
            }
            Ok(())
        }

        async fn check_run_scope(
            &self,
            _: &TenantId,
            _: uuid::Uuid,
            _: &str,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    /// aegis-architecture ITEM-590: every service's registry credentials
    /// follow the state's deploy environment as a step's do, and none of the
    /// state's services starts when one may not use its own.
    #[tokio::test]
    async fn a_services_registry_credentials_follow_the_states_environment() {
        use crate::application::run_container_step::RunContainerStepUseCase;
        use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
        let team = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        for (state, refusal) in [
            ("TEST", Some("read only in the environment production")),
            ("HELD", Some("not entered")),
            ("DEPLOY", None),
        ] {
            let store = Arc::new(SecretsManager::from_store(
                Arc::new(TestSecretStore::new()),
                Arc::new(crate::infrastructure::event_bus::EventBus::new(8)),
            ));
            let steps =
                RunContainerStepUseCase::new(Arc::new(Node)).with_secrets(store, Arc::new(Node));
            steps.set_secret_readers(Arc::new(Node));
            steps.set_state_environments(Arc::new(Node));
            let networks = Arc::new(FakeNetworks::new(vec![], vec![]));
            let services = use_case(Arc::new(FakeContainers::default()), networks.clone());
            services.set_credential_use(Arc::new(steps));
            let shared = ContainerService {
                registry_credentials: Some("secret:kv/cicd/ghcr".to_string()),
                ..redis()
            };
            let scoped = ContainerService {
                registry_credentials: Some("secret:kv/secrets/app/production".to_string()),
                ..postgres()
            };
            let started = services
                .start(
                    uuid::Uuid::new_v4(),
                    &team,
                    &StateName::new(state).unwrap(),
                    &[shared, scoped],
                )
                .await;
            match refusal {
                Some(refusal) => {
                    let refused = started.expect_err(state);
                    assert!(refused.contains(refusal), "{state}: {refused}");
                    assert!(networks.placed.lock().is_empty(), "{state}");
                }
                None => assert!(started.is_ok(), "{state}: {started:?}"),
            }
        }
    }

    /// A service that names no peer is given none and waits for none.
    #[tokio::test]
    async fn a_service_with_no_peer_is_placed_with_none_at_once() {
        let networks = Arc::new(FakeNetworks::new(vec![], vec![]));
        let services = use_case(Arc::new(FakeContainers::default()), networks.clone());

        services
            .start(
                uuid::Uuid::new_v4(),
                &TenantId::consumer(),
                &test_state(),
                &[postgres(), redis()],
            )
            .await
            .expect("the services start");

        let placed = networks.placed.lock();
        assert_eq!(placed[1], ("redis".to_string(), HashMap::new(), 0));
    }

    /// However many of a state's services name peers, the state waits for
    /// ports no longer than its one bound.
    #[tokio::test]
    async fn a_states_services_share_one_bound() {
        let mut networks = FakeNetworks::new(vec![6432], vec![]);
        networks
            .opens_after
            .insert(5432, Duration::from_millis(900));
        let services = use_case(Arc::new(FakeContainers::default()), Arc::new(networks));

        let began = tokio::time::Instant::now();
        services
            .start(
                uuid::Uuid::new_v4(),
                &TenantId::consumer(),
                &test_state(),
                &[postgres(), pgbouncer()],
            )
            .await
            .expect_err("pgbouncer never opens its port");

        let waited = began.elapsed();
        assert!(
            waited < Duration::from_millis(2000),
            "900 ms of the 1200 ms were spent on postgres, yet it waited {waited:?}"
        );
    }

    /// One state waiting for its ports holds up no other run's services.
    #[tokio::test]
    async fn a_slow_state_holds_up_no_other_runs_services() {
        let services = use_case(
            Arc::new(FakeContainers::default()),
            Arc::new(FakeNetworks::new(vec![5432], vec![])),
        );
        let (tenant, state) = (TenantId::consumer(), test_state());
        let (databases, caches) = ([postgres()], [redis()]);
        let other = uuid::Uuid::new_v4();

        let (slow, quick) = tokio::join!(
            services.start(uuid::Uuid::new_v4(), &tenant, &state, &databases),
            tokio::time::timeout(Duration::from_millis(600), async {
                services
                    .start(other, &tenant, &state, &caches)
                    .await
                    .expect("the other run's services start");
                services.stop(other, &tenant, &state).await
            })
        );

        assert!(slow.is_err(), "postgres never opens its port");
        assert_eq!(quick.expect("it did not wait for the slow state"), 1);
        assert!(
            services.running.lock().await.is_empty(),
            "a state with no services running keeps no entry"
        );
    }

    #[tokio::test]
    async fn the_services_are_removed_when_the_state_ends() {
        let containers = Arc::new(FakeContainers::default());
        let networks = Arc::new(FakeNetworks::new(vec![], vec![]));
        let services = use_case(containers.clone(), networks.clone());
        let run = uuid::Uuid::new_v4();
        services
            .start(
                run,
                &TenantId::consumer(),
                &test_state(),
                &[postgres(), redis()],
            )
            .await
            .expect("the services start");

        assert_eq!(
            services
                .stop(run, &TenantId::consumer(), &test_state())
                .await,
            2
        );

        assert_eq!(
            *containers.removed.lock(),
            vec!["ctr-postgres", "ctr-redis"]
        );
        assert_eq!(networks.released.lock().len(), 2);
        assert!(services.peers().of(run, &test_state()).is_empty());
        assert_eq!(
            services
                .stop(run, &TenantId::consumer(), &test_state())
                .await,
            0,
            "a second stop is a no-op"
        );
    }

    /// ITEM-73: a stop names the tenant it acts in, and a state started in
    /// another tenant keeps its services: nothing is removed or released,
    /// its peers stay, and its own tenant's stop still removes them.
    #[tokio::test]
    async fn a_stop_in_another_tenant_removes_nothing() {
        let containers = Arc::new(FakeContainers::default());
        let networks = Arc::new(FakeNetworks::new(vec![], vec![]));
        let services = use_case(containers.clone(), networks.clone());
        let run = uuid::Uuid::new_v4();
        let owner = TenantId::from_realm_slug("tenant-b").expect("tenant slug");
        services
            .start(run, &owner, &test_state(), &[postgres(), redis()])
            .await
            .expect("the services start");

        let other = TenantId::from_realm_slug("tenant-a").expect("tenant slug");
        assert_eq!(services.stop(run, &other, &test_state()).await, 0);
        assert!(containers.removed.lock().is_empty());
        assert!(networks.released.lock().is_empty());
        assert!(!services.peers().of(run, &test_state()).is_empty());

        assert_eq!(services.stop(run, &owner, &test_state()).await, 2);
        assert!(services.peers().of(run, &test_state()).is_empty());
    }

    /// A start names the tenant it acts in: a state that runs in another
    /// answers it no address, nothing is started or removed, and its own
    /// tenant is still answered its services.
    #[tokio::test]
    async fn a_start_in_another_tenant_is_refused_and_told_no_address() {
        let containers = Arc::new(FakeContainers::default());
        let networks = Arc::new(FakeNetworks::new(vec![], vec![]));
        let services = use_case(containers.clone(), networks.clone());
        let run = uuid::Uuid::new_v4();
        let owner = TenantId::from_realm_slug("tenant-b").expect("tenant slug");
        let started = services
            .start(run, &owner, &test_state(), &[postgres(), redis()])
            .await
            .expect("the services start");

        let other = TenantId::from_realm_slug("tenant-a").expect("tenant slug");
        let error = services
            .start(run, &other, &test_state(), &[postgres(), redis()])
            .await
            .expect_err("another tenant's start is refused");
        assert!(!error.contains("10.1.0."), "it names no address: {error}");
        assert_eq!(containers.started.lock().len(), 2);
        assert!(containers.removed.lock().is_empty());

        let again = services
            .start(run, &owner, &test_state(), &[postgres(), redis()])
            .await
            .expect("its own tenant is answered");
        assert_eq!(again, started);
    }

    #[tokio::test]
    async fn a_service_that_exits_fails_the_state_and_every_service_is_removed() {
        let containers = Arc::new(FakeContainers {
            exits: HashMap::from([("redis".to_string(), "exited with code 1".to_string())]),
            ..Default::default()
        });
        let networks = Arc::new(FakeNetworks::new(vec![6379], vec![]));
        let services = use_case(containers.clone(), networks.clone());
        let run = uuid::Uuid::new_v4();

        let error = services
            .start(
                run,
                &TenantId::consumer(),
                &test_state(),
                &[postgres(), redis()],
            )
            .await
            .expect_err("the state fails");

        assert_eq!(
            error,
            "service redis of state TEST did not start: exited with code 1"
        );
        assert_eq!(
            *containers.removed.lock(),
            vec!["ctr-postgres", "ctr-redis"]
        );
        assert_eq!(networks.released.lock().len(), 2);
        assert!(services.peers().of(run, &test_state()).is_empty());
    }

    #[tokio::test]
    async fn a_port_that_never_opens_fails_the_state_at_the_bound() {
        let containers = Arc::new(FakeContainers::default());
        let networks = Arc::new(FakeNetworks::new(vec![5432], vec![]));
        let services = use_case(containers.clone(), networks.clone());
        let run = uuid::Uuid::new_v4();

        let error = services
            .start(run, &TenantId::consumer(), &test_state(), &[postgres()])
            .await
            .expect_err("the state fails");

        assert!(
            error.starts_with(
                "service postgres of state TEST did not start: port 5432 did not accept a connection within 1s"
            ),
            "{error}"
        );
        assert_eq!(*containers.removed.lock(), vec!["ctr-postgres"]);
    }

    /// A service's image is named in full, as a step's is, and every one is
    /// checked before any service starts.
    #[tokio::test]
    async fn a_services_image_is_named_in_full_or_no_service_starts() {
        for image in ["a3f", "222222222222", "sha256:a3f", "dir:/srv/app"] {
            let containers = Arc::new(FakeContainers::default());
            let services = use_case(
                containers.clone(),
                Arc::new(FakeNetworks::new(vec![], vec![])),
            );
            let other = ContainerService {
                image: image.to_string(),
                ..redis()
            };
            let error = services
                .start(
                    uuid::Uuid::new_v4(),
                    &TenantId::consumer(),
                    &test_state(),
                    &[postgres(), other],
                )
                .await
                .expect_err("the service is refused");
            assert!(
                error.starts_with("service redis of state TEST did not start: image "),
                "{image}: {error}"
            );
            assert!(containers.started.lock().is_empty(), "{image}");
        }
    }

    #[tokio::test]
    async fn a_service_names_an_image_under_a_kept_path_only_for_its_own_workspace() {
        use crate::domain::step_image::tests::{hold_this_process, OWN};
        hold_this_process();
        let kept = ContainerService {
            image: "registry.kept.test/base/app:1".to_string(),
            ..redis()
        };
        for (tenant, starts) in [
            (TenantId::consumer(), false),
            (TenantId::new(OWN).unwrap(), true),
        ] {
            let containers = Arc::new(FakeContainers::default());
            let services = use_case(
                containers.clone(),
                Arc::new(FakeNetworks::new(vec![], vec![])),
            );
            let run = uuid::Uuid::new_v4();
            let started = services
                .start(run, &tenant, &test_state(), std::slice::from_ref(&kept))
                .await;
            assert_eq!(started.is_ok(), starts, "{tenant}: {started:?}");
            assert_eq!(containers.started.lock().is_empty(), !starts, "{tenant}");
        }
    }

    #[tokio::test]
    async fn a_service_that_does_not_start_removes_the_ones_before_it() {
        let containers = Arc::new(FakeContainers {
            refuses: vec!["redis".to_string()],
            ..Default::default()
        });
        let networks = Arc::new(FakeNetworks::new(vec![], vec![]));
        let services = use_case(containers.clone(), networks.clone());
        let run = uuid::Uuid::new_v4();

        let error = services
            .start(
                run,
                &TenantId::consumer(),
                &test_state(),
                &[postgres(), redis()],
            )
            .await
            .expect_err("the state fails");

        assert_eq!(
            error,
            "service redis of state TEST did not start: image docker.io/library/redis:7 could not be pulled"
        );
        assert_eq!(*containers.removed.lock(), vec!["ctr-postgres"]);
        assert_eq!(
            networks.released.lock().len(),
            2,
            "both addresses are given back"
        );
    }

    #[tokio::test]
    async fn a_cancelled_runs_services_are_removed_at_its_end() {
        let containers = Arc::new(FakeContainers::default());
        let networks = Arc::new(FakeNetworks::new(vec![], vec![]));
        let services = use_case(containers.clone(), networks.clone());
        let run = uuid::Uuid::new_v4();
        let other = uuid::Uuid::new_v4();
        services
            .start(run, &TenantId::consumer(), &test_state(), &[postgres()])
            .await
            .expect("starts");
        services
            .start(
                run,
                &TenantId::consumer(),
                &StateName::new("LINT").unwrap(),
                &[redis()],
            )
            .await
            .expect("starts");
        services
            .start(other, &TenantId::consumer(), &test_state(), &[postgres()])
            .await
            .expect("starts");

        assert_eq!(services.stop_run(run).await, 2);

        let mut removed = containers.removed.lock().clone();
        removed.sort();
        assert_eq!(removed, vec!["ctr-postgres", "ctr-redis"]);
        assert_eq!(
            services.peers().of(other, &test_state()).len(),
            1,
            "another run's are kept"
        );
    }

    /// The runs on record as ended.
    struct Ended(Vec<uuid::Uuid>);

    #[async_trait::async_trait]
    impl RunRecords for Ended {
        async fn ended(&self, runs: &[uuid::Uuid]) -> anyhow::Result<Vec<uuid::Uuid>> {
            Ok(runs
                .iter()
                .copied()
                .filter(|run| self.0.contains(run))
                .collect())
        }
    }

    /// The service `service` of the state TEST in `run`, as the last process
    /// left it at `10.1.0.<host>`.
    fn left(run: uuid::Uuid, service: &str, host: u8) -> LeftService {
        LeftService {
            container: format!("left-{service}-{host}"),
            running: true,
            place: Some(ServicePlace {
                run,
                tenant_id: TenantId::consumer(),
                state: test_state(),
                service: service.to_string(),
                network: None,
                endpoint: RunEndpoint {
                    network: format!("aegis-svc-{run}"),
                    address: Ipv4Addr::new(10, 1, 0, host),
                    nal_address: Ipv4Addr::new(10, 1, 0, 1),
                },
            }),
        }
    }

    /// aegis-architecture ITEM-666: the services of a run that goes on are
    /// its state's again after a restart, for its steps and for its end.
    /// Before, all of them were removed, and a step sent again ran without
    /// its database.
    #[tokio::test]
    async fn after_a_restart_a_run_that_goes_on_keeps_its_services() {
        let (run, over) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let unsaid = LeftService {
            container: "left-unsaid".to_string(),
            running: true,
            place: None,
        };
        let containers = Arc::new(FakeContainers {
            left: vec![
                left(run, "postgres", 3),
                left(over, "postgres", 4),
                left(run, "redis", 5),
                unsaid,
            ],
            ..Default::default()
        });
        let networks = Arc::new(FakeNetworks::new(vec![], vec![]));
        let services = use_case(containers.clone(), networks.clone());

        let settled = services.take_up_left(Some(&Ended(vec![over]))).await;

        assert_eq!((settled.taken_up, settled.removed), (2, 2));
        assert_eq!(
            *containers.removed.lock(),
            ["left-postgres-4", "left-unsaid"],
            "those of the run that ended, and those that do not say whose they are"
        );
        let both = HashMap::from([
            (
                "postgres".to_string(),
                IpAddr::V4(Ipv4Addr::new(10, 1, 0, 3)),
            ),
            ("redis".to_string(), IpAddr::V4(Ipv4Addr::new(10, 1, 0, 5))),
        ]);
        assert_eq!(services.peers().of(run, &test_state()), both);
        assert!(services.peers().of(over, &test_state()).is_empty());
        assert_eq!(networks.adopted.lock()["redis"], both);

        let stopped = services
            .stop(run, &TenantId::consumer(), &test_state())
            .await;
        assert_eq!(stopped, 2, "the state's end removes them");
        assert_eq!(containers.removed.lock().len(), 4);
        assert!(services.peers().of(run, &test_state()).is_empty());
    }

    /// A server with no database lost its runs' records with its process, and
    /// one with no network layer runs no service: neither keeps any.
    #[tokio::test]
    async fn after_a_restart_no_service_of_an_unknown_run_is_kept() {
        let containers = Arc::new(FakeContainers {
            left: vec![left(uuid::Uuid::new_v4(), "postgres", 3)],
            ..Default::default()
        });
        let networks = Arc::new(FakeNetworks::new(vec![], vec![]));
        let settled = use_case(containers.clone(), networks)
            .take_up_left(None)
            .await;
        assert_eq!((settled.taken_up, settled.removed), (0, 1));

        let unplaced = StateServicesUseCase::new(containers.clone(), Arc::new(StatePeers::new()));
        let settled = unplaced.take_up_left(Some(&Ended(vec![]))).await;
        assert_eq!((settled.taken_up, settled.removed), (0, 1));
        assert_eq!(containers.removed.lock().len(), 2);
    }

    /// A service that ended meanwhile, or whose place is gone, is no peer of
    /// its state's steps. The first is removed with its state, the second at
    /// once.
    #[tokio::test]
    async fn a_left_service_that_cannot_be_reached_is_no_peer() {
        let run = uuid::Uuid::new_v4();
        let ended = LeftService {
            running: false,
            ..left(run, "redis", 4)
        };
        let containers = Arc::new(FakeContainers {
            left: vec![left(run, "postgres", 3), ended, left(run, "mail", 5)],
            ..Default::default()
        });
        let networks = Arc::new(FakeNetworks {
            lost: vec!["mail".to_string()],
            ..FakeNetworks::new(vec![], vec![])
        });
        let services = use_case(containers.clone(), networks);

        services.take_up_left(Some(&Ended(vec![]))).await;

        let peers = services.peers().of(run, &test_state());
        assert_eq!(peers.keys().collect::<Vec<_>>(), ["postgres"]);
        assert_eq!(*containers.removed.lock(), ["left-mail-5"]);
        services.stop_run(run).await;
        assert_eq!(containers.removed.lock().len(), 3);
    }

    /// A start asked for after the restart is one whose answer was lost, so
    /// no step has used what it started, and some of it may be missing: it
    /// is removed and the state's services start anew.
    #[tokio::test]
    async fn a_start_sent_again_after_a_restart_starts_anew() {
        let run = uuid::Uuid::new_v4();
        let containers = Arc::new(FakeContainers {
            left: vec![left(run, "postgres", 30)],
            ..Default::default()
        });
        let networks = Arc::new(FakeNetworks::new(vec![], vec![]));
        let services = use_case(containers.clone(), networks.clone());
        services.take_up_left(Some(&Ended(vec![]))).await;

        let other = TenantId::from_realm_slug("tenant-a").expect("tenant slug");
        services
            .start(run, &other, &test_state(), &[postgres(), redis()])
            .await
            .expect_err("another tenant's start is refused");
        assert!(containers.removed.lock().is_empty());

        let tenant = TenantId::consumer();
        let both = [postgres(), redis()];
        let started = services
            .start(run, &tenant, &test_state(), &both)
            .await
            .expect("the services start");
        assert_eq!(*containers.removed.lock(), ["left-postgres-30"]);
        assert_eq!(*containers.started.lock(), ["postgres", "redis"]);
        assert_eq!(
            services.peers().of(run, &test_state())["postgres"],
            IpAddr::V4(started[0].address)
        );
        let again = services.start(run, &tenant, &test_state(), &both).await;
        assert_eq!(again, Ok(started), "these are this process's own");
        assert_eq!(containers.started.lock().len(), 2);
    }

    /// A run that carries a lane's code, as the record would say.
    struct OnALane;

    #[async_trait::async_trait]
    impl crate::domain::proposed_run::ProposedRuns for OnALane {
        async fn vault_refusal(
            &self,
            _: &TenantId,
            _: uuid::Uuid,
        ) -> anyhow::Result<Option<&'static str>> {
            Ok(Some(crate::domain::proposed_run::LANE_RUN_READS_NO_VAULT))
        }
    }

    /// A service's image is pulled with no vault credential
    /// in a run that reads no vault; one that names none starts.
    #[tokio::test]
    async fn a_lane_runs_service_is_pulled_with_no_vault_credential() {
        let containers = Arc::new(FakeContainers::default());
        let networks = Arc::new(FakeNetworks::new(vec![], vec![]));
        let services = use_case(containers.clone(), networks.clone());
        services.set_proposed_runs(Arc::new(OnALane));
        let mut private = postgres();
        private.registry_credentials = Some("secret:ci/registry".to_string());
        let refused = services
            .start(
                uuid::Uuid::new_v4(),
                &TenantId::consumer(),
                &test_state(),
                &[redis(), private],
            )
            .await
            .expect_err("refused");
        assert!(refused.contains("service postgres"), "{refused}");
        assert!(refused.contains("carries a lane's code"), "{refused}");
        assert_eq!(
            networks.next.load(Ordering::SeqCst),
            2,
            "no service was given a place"
        );
        services
            .start(
                uuid::Uuid::new_v4(),
                &TenantId::consumer(),
                &test_state(),
                &[postgres()],
            )
            .await
            .expect("a service that names no credential starts");
    }

    #[tokio::test]
    async fn a_node_with_no_network_layer_runs_no_service() {
        let services = StateServicesUseCase::new(
            Arc::new(FakeContainers::default()),
            Arc::new(StatePeers::new()),
        );
        let error = services
            .start(
                uuid::Uuid::new_v4(),
                &TenantId::consumer(),
                &test_state(),
                &[postgres()],
            )
            .await
            .expect_err("refused");
        assert!(error.contains("no network layer"), "{error}");
    }
}

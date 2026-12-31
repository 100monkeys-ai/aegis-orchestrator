// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The network layer of a node's runs (AEGIS ADR-169 D6, D8, and the
//! Update of 2026-12-19, item 1).
//!
//! At a run's first container the layer creates its two internal networks,
//! the step network in a /26 of the node's pool and the service network in a
//! /28, and attaches the network layer to both at the subnet's second host:
//!
//! - on a containerised orchestrator its own container (or its pod's infra
//!   container) joins them, and the frontends listen in-process on its two
//!   addresses;
//! - on a host-process orchestrator a sidecar, `aegis nal-forward` in the
//!   orchestrator's own image, joins them and forwards each connection to
//!   the core over the run directory's Unix sockets.
//!
//! Each container is then given an address on its network and bound to its
//! policy before it starts, and unbound at its end. A step that finds every
//! address of its run's step network taken on this node waits its turn for
//! one, first come first served. An image build has one address, as a step
//! has, and its `RUN` containers share it (AEGIS ADR-174 D5).
//!
//! A service network holds one service at a time (Update of 2026-12-23,
//! services separated; zaru ITEM-1858). A service that finds the run's
//! service networks taken is given a further one, which the network layer
//! joins then, and which serves a later service once this one has ended. At
//! the run's end the layer detaches, removes every network of the run and
//! gives their subnets back.

use super::forwarder::{self, Listen, CONN_SOCKET, CONTROL_SOCKET, DIAL_SOCKET};
use super::nal::{ContainerBinding, Dialer, DirectDialer, Resolver, RunNal, Upstream};
use super::terminate::{NodeTermination, RunTermination};
use crate::domain::network_decision::InternalHosts;
use crate::domain::network_event::{NetworkEventSink, NetworkSummary};
use crate::domain::network_layer::{
    RunNetwork, RunNetworkError, RunNetworkKind, RunNetworkProvider, Subnet, SubnetPool,
};
use crate::domain::network_policy::NetworkPolicy;
use parking_lot::Mutex;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, UdpSocket, UnixListener, UnixStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use tracing::{info, warn};

/// How the network layer joins a run's networks (D8, Amended 2026-12-19).
#[derive(Debug, Clone)]
pub enum NalAttachment {
    /// The orchestrator's own container, or its pod's infra container,
    /// joins each run network; the frontends listen in-process.
    Container { container: String },
    /// A sidecar of `image` joins each run's networks as `user` and
    /// forwards to the core through a run directory under `run_root`.
    Sidecar {
        image: String,
        user: String,
        run_root: PathBuf,
    },
}

/// The sidecar's container, as a runtime starts and removes it.
#[async_trait::async_trait]
pub trait SidecarRuntime: Send + Sync {
    /// Start the sidecar of `execution` on `steps` and `services` at each
    /// network's network-layer address, with `run_dir` mounted; its id.
    async fn start(
        &self,
        execution_id: uuid::Uuid,
        image: &str,
        user: &str,
        run_dir: &std::path::Path,
        steps: &RunNetwork,
        services: &RunNetwork,
    ) -> Result<String, RunNetworkError>;
    /// Remove the sidecar.
    async fn remove(&self, id: &str) -> Result<(), RunNetworkError>;
}

/// Where a container of a run is placed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    /// The run network's runtime name, the container's only network.
    pub network: String,
    /// The container's address on it.
    pub address: Ipv4Addr,
    /// The network layer's address on it: the container's DNS server and
    /// proxy.
    pub nal_address: Ipv4Addr,
}

impl Placement {
    /// The proxy URL a container's `HTTP_PROXY` and `HTTPS_PROXY` name.
    pub fn proxy_url(&self) -> String {
        format!("http://{}:{}", self.nal_address, super::nal::PROXY_PORT)
    }

    /// The environment every container of a run is given, so a client that
    /// reads it sends through the network layer's proxy (D9).
    pub fn proxy_env(&self) -> Vec<(String, String)> {
        let url = self.proxy_url();
        ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"]
            .into_iter()
            .map(|k| (k.to_string(), url.clone()))
            .chain(
                ["NO_PROXY", "no_proxy"]
                    .into_iter()
                    .map(|k| (k.to_string(), String::new())),
            )
            .collect()
    }
}

/// The node's run network layer.
pub struct RunNetworkLayer {
    provider: Arc<dyn RunNetworkProvider>,
    sidecars: Option<Arc<dyn SidecarRuntime>>,
    attachment: NalAttachment,
    pool: SubnetPool,
    resolver: Arc<dyn Resolver>,
    internal: InternalHosts,
    sink: Arc<dyn NetworkEventSink>,
    /// How the node terminates TLS (D3). Unset, a `tls: terminate` rule is
    /// refused.
    termination: std::sync::OnceLock<NodeTermination>,
    /// The orchestrator's own REST listener, whose dispatch endpoint agents
    /// are served (D9).
    dispatch: std::sync::OnceLock<SocketAddr>,
    runs: tokio::sync::Mutex<HashMap<uuid::Uuid, Arc<Run>>>,
    /// The networks a process that has since died left, by run, until their
    /// run comes back or they are removed (zaru ITEM-1946). Their subnets are
    /// held in `pool`.
    left: Mutex<HashMap<uuid::Uuid, Vec<RunNetwork>>>,
    /// Set once the engine has said which networks were left.
    left_read: tokio::sync::OnceCell<()>,
}

struct Run {
    steps: RunNetwork,
    /// The first service network.
    services: RunNetwork,
    further_services: tokio::sync::Mutex<FurtherServices>,
    nal: RunNal,
    /// Each placed container's address, a step's with its hold on one of
    /// `step_addresses`.
    in_use: Mutex<BTreeMap<Ipv4Addr, Option<OwnedSemaphorePermit>>>,
    /// One permit per container address of the step network, given out in
    /// the order they are asked for. Closed when the run ends.
    step_addresses: Arc<Semaphore>,
    /// The ports listened on, each at a network-layer address of the run; at
    /// the unspecified one for a sidecar, which listens on all of its own.
    listening: tokio::sync::Mutex<BTreeSet<(Ipv4Addr, Listen)>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    control: Option<tokio::sync::Mutex<UnixStream>>,
    sidecar: Option<String>,
    run_dir: Option<PathBuf>,
}

/// A run's service networks past its first.
#[derive(Default)]
struct FurtherServices {
    /// Made by this process, the network layer on each.
    made: Vec<RunNetwork>,
    /// Made by a process that has since died. A service of its own may still
    /// be on one, so none is given another; they are removed with the run.
    left: Vec<RunNetwork>,
}

impl FurtherServices {
    /// The kind of the next one to make.
    fn next(&self) -> RunNetworkKind {
        RunNetworkKind::FurtherServices((self.made.len() + self.left.len()) as u32 + 2)
    }
}

impl Run {
    /// The run's step network, or its first service network.
    fn network(&self, kind: RunNetworkKind) -> &RunNetwork {
        match kind {
            RunNetworkKind::Steps => &self.steps,
            RunNetworkKind::Services | RunNetworkKind::FurtherServices(_) => &self.services,
        }
    }

    /// Whether a container is placed on `network`.
    fn is_taken(&self, network: &RunNetwork) -> bool {
        let in_use = self.in_use.lock();
        network
            .subnet
            .is_some_and(|subnet| in_use.keys().any(|address| subnet.contains(*address)))
    }

    /// The network layer's address on each network of the run it is on.
    async fn nal_addresses(&self) -> Vec<Ipv4Addr> {
        let further = self.further_services.lock().await;
        [&self.steps, &self.services]
            .into_iter()
            .chain(&further.made)
            .filter_map(|network| network.subnet)
            .map(|subnet| subnet.nal_address())
            .collect()
    }

    fn subnet(&self, kind: RunNetworkKind) -> Subnet {
        self.network(kind)
            .subnet
            .expect("a run network is made in a subnet of the pool")
    }
}

/// The directory of a run whose sidecar has not started yet. Dropped so, the
/// directory is removed.
struct UnfinishedRunDir(Option<PathBuf>);

impl Drop for UnfinishedRunDir {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// [`Dialer`] of a node with a sidecar: an address of a run network through
/// the sidecar, which is on this run's networks alone, anything else straight
/// from the host.
struct SidecarDialer {
    dial_socket: PathBuf,
    run_networks: Subnet,
}

#[async_trait::async_trait]
impl Dialer for SidecarDialer {
    async fn dial(&self, address: SocketAddr) -> io::Result<Box<dyn Upstream>> {
        match address.ip() {
            IpAddr::V4(v4) if self.run_networks.contains(v4) => Ok(Box::new(
                forwarder::dial_through(&self.dial_socket, address).await?,
            )),
            _ => DirectDialer.dial(address).await,
        }
    }
}

impl RunNetworkLayer {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        provider: Arc<dyn RunNetworkProvider>,
        sidecars: Option<Arc<dyn SidecarRuntime>>,
        attachment: NalAttachment,
        pool: SubnetPool,
        resolver: Arc<dyn Resolver>,
        internal: InternalHosts,
        sink: Arc<dyn NetworkEventSink>,
    ) -> Self {
        Self {
            provider,
            sidecars,
            attachment,
            pool,
            resolver,
            internal,
            sink,
            termination: std::sync::OnceLock::new(),
            dispatch: std::sync::OnceLock::new(),
            runs: tokio::sync::Mutex::new(HashMap::new()),
            left: Mutex::new(HashMap::new()),
            left_read: tokio::sync::OnceCell::new(),
        }
    }

    /// Serve agents the dispatch endpoint of the orchestrator that listens at
    /// `address`. Wired once at startup, before any run; a second call is
    /// ignored.
    pub fn set_dispatch(&self, address: SocketAddr) {
        let _ = self.dispatch.set(address);
    }

    /// Whether the layer binds a container to `policy`, where a rule of it is
    /// for any public host: the node names the public addresses of its own
    /// servers, and the rule takes no port but 443 and 80 (AEGIS ADR-169,
    /// Update of 2026-12-24, items 1 and 5). Asked wherever a container is
    /// bound, whatever its caller asked before.
    pub fn check_open(&self, policy: &NetworkPolicy) -> Result<(), String> {
        if policy.admits_any_public_host() && !self.internal.names_own_addresses() {
            return Err(
                "a rule for any public host is refused on this node: spec.network_layer.own_addresses names no public address of its operator's servers"
                    .to_string(),
            );
        }
        policy.any_public_host_refusal().map_or(Ok(()), Err)
    }

    /// Whether `execution_id` has networks this process made or took up.
    pub async fn has_run(&self, execution_id: uuid::Uuid) -> bool {
        self.runs.lock().await.contains_key(&execution_id)
    }

    /// Whether no container of `execution_id` is placed on its step network,
    /// as for a run with no networks.
    pub async fn vacant(&self, execution_id: uuid::Uuid) -> bool {
        let runs = self.runs.lock().await;
        runs.get(&execution_id)
            .is_none_or(|run| !run.is_taken(&run.steps))
    }

    /// Keep every run network a dead process left out of other runs' way:
    /// its subnet is given to no other. The engine is asked until it has
    /// answered once: at start, and else before the first run has a network,
    /// so none this process made is taken for a left one. Answers how many
    /// runs' networks are left.
    pub async fn claim_left(&self) -> Result<usize, RunNetworkError> {
        self.left_read.get_or_try_init(|| self.read_left()).await?;
        Ok(self.left.lock().len())
    }

    async fn read_left(&self) -> Result<(), RunNetworkError> {
        let networks = self.provider.left().await?;
        let mut left = self.left.lock();
        for network in networks {
            if let Some(subnet) = network.subnet {
                self.pool.claim(subnet);
            }
            left.entry(network.execution_id).or_default().push(network);
        }
        Ok(())
    }

    /// The runs whose networks a dead process left and that have not come
    /// back.
    pub fn left_runs(&self) -> Vec<uuid::Uuid> {
        self.left.lock().keys().copied().collect()
    }

    /// The runs that have networks here: those this process made or took up,
    /// and those left.
    pub async fn held_runs(&self) -> Vec<uuid::Uuid> {
        let mut runs: BTreeSet<uuid::Uuid> = self.runs.lock().await.keys().copied().collect();
        runs.extend(self.left_runs());
        runs.into_iter().collect()
    }

    fn is_left(&self, execution_id: uuid::Uuid) -> bool {
        self.left.lock().contains_key(&execution_id)
    }

    /// Give `addresses`, which containers a dead process started for
    /// `execution_id` still have, to no other step of it.
    pub async fn hold_left(
        &self,
        execution_id: uuid::Uuid,
        addresses: &[Ipv4Addr],
    ) -> Result<(), RunNetworkError> {
        let run = self.run(execution_id).await?;
        let mut in_use = run.in_use.lock();
        for address in addresses {
            in_use
                .entry(*address)
                .or_insert_with(|| run.step_addresses.clone().try_acquire_owned().ok());
        }
        Ok(())
    }

    /// Remove the networks a dead process left for `execution_id`, unless
    /// the run has come back.
    pub async fn end_left(&self, execution_id: uuid::Uuid) {
        let _runs = self.runs.lock().await;
        self.remove_left(execution_id).await;
    }

    /// [`Self::end_left`], with `runs` locked by the caller. A network the
    /// engine does not remove stays left, its subnet held, to be tried again.
    async fn remove_left(&self, execution_id: uuid::Uuid) {
        let networks = self.left.lock().remove(&execution_id).unwrap_or_default();
        if networks.is_empty() {
            return;
        }
        if let Some(sidecars) = &self.sidecars {
            let _ = sidecars
                .remove(&super::EngineSidecars::name_for(execution_id))
                .await;
        }
        if let NalAttachment::Sidecar { run_root, .. } = &self.attachment {
            let _ = std::fs::remove_dir_all(run_root.join(execution_id.simple().to_string()));
        }
        for network in networks {
            match self.provider.destroy(&network).await {
                Ok(()) => {
                    if let Some(subnet) = network.subnet {
                        self.pool.release(subnet);
                    }
                    info!(execution_id = %execution_id, network = %network.name, "a run network left by the last process is removed");
                }
                Err(e) => {
                    warn!(execution_id = %execution_id, network = %network.name, error = %e, "a run network left by the last process was not removed");
                    self.left
                        .lock()
                        .entry(execution_id)
                        .or_default()
                        .push(network);
                }
            }
        }
    }

    /// Terminate TLS for the node's runs with `termination` (D3). Wired once
    /// at startup, before any run; a second call is ignored.
    pub fn set_termination(&self, termination: NodeTermination) {
        let _ = self.termination.set(termination);
    }

    /// Whether the layer can serve every `tls: terminate` rule of `policy`
    /// for `execution_id`, its secrets readable now. The refusal names the
    /// rule it cannot serve.
    pub async fn check_termination(
        &self,
        tenant_id: &crate::domain::tenant::TenantId,
        execution_id: uuid::Uuid,
        policy: &NetworkPolicy,
    ) -> Result<(), String> {
        let Some(rule) = policy.terminate_rule() else {
            return Ok(());
        };
        match self.termination.get() {
            Some(node) => node.check(tenant_id, execution_id, policy).await,
            None => Err(format!(
                "egress rule {rule} cannot be served: this node's network layer does not terminate TLS"
            )),
        }
    }

    /// `execution_id`'s CA certificate, in PEM, for its container at
    /// `address`; none for a container none of whose rules terminates TLS.
    pub async fn run_ca(&self, execution_id: uuid::Uuid, address: Ipv4Addr) -> Option<String> {
        let run = self.runs.lock().await.get(&execution_id).cloned()?;
        run.nal.run_ca_for(IpAddr::V4(address))
    }

    /// What the network layer carried and refused for `execution_id`'s
    /// container at `address` since it was bound (D11); nothing for one it
    /// does not hold.
    pub async fn summary(&self, execution_id: uuid::Uuid, address: Ipv4Addr) -> NetworkSummary {
        let run = self.runs.lock().await.get(&execution_id).cloned();
        run.and_then(|run| run.nal.summary_of(IpAddr::V4(address)))
            .unwrap_or_default()
    }

    /// Place a container of `execution_id` on its `kind` network, bound to
    /// `binding` before it starts; the run's networks are made at its first.
    ///
    /// A step waits up to `wait` for an address when the run's other steps
    /// on this node hold them all. A service does not wait: it is given a
    /// service network that holds no other, a further one made for it when
    /// the run's others are taken.
    ///
    /// A container this node cannot place is counted and logged here, since
    /// the refusal itself goes to its run alone.
    pub async fn place(
        &self,
        execution_id: uuid::Uuid,
        kind: RunNetworkKind,
        binding: ContainerBinding,
        wait: Duration,
    ) -> Result<Placement, RunNetworkError> {
        let placed = self
            .place_bound(execution_id, kind, binding, wait, false)
            .await;
        if let Err(error) = &placed {
            crate::application::container_step_metrics::run_network_failed(execution_id, error);
        }
        placed
    }

    /// Place an agent of `execution_id` on its step network, as
    /// [`Self::place`] places a step, and serve it the orchestrator's
    /// dispatch endpoint. Only a sidecar attachment takes agents (AEGIS
    /// ADR-169, Update of 2026-12-23, agents on the run network, item 1).
    pub async fn place_agent(
        &self,
        execution_id: uuid::Uuid,
        binding: ContainerBinding,
        wait: Duration,
    ) -> Result<Placement, RunNetworkError> {
        if matches!(self.attachment, NalAttachment::Container { .. }) {
            return Err(RunNetworkError::Refused(
                "an agent starts only on a node whose network layer is a sidecar: spec.network_layer.attach.sidecar is not configured"
                    .to_string(),
            ));
        }
        let placed = self
            .place_bound(execution_id, RunNetworkKind::Steps, binding, wait, true)
            .await;
        if let Err(error) = &placed {
            crate::application::container_step_metrics::run_network_failed(execution_id, error);
        }
        placed
    }

    async fn place_bound(
        &self,
        execution_id: uuid::Uuid,
        kind: RunNetworkKind,
        binding: ContainerBinding,
        wait: Duration,
        agent: bool,
    ) -> Result<Placement, RunNetworkError> {
        self.check_open(&binding.policy)
            .map_err(RunNetworkError::Refused)?;
        let run = self.run(execution_id).await?;
        let hold = match kind {
            RunNetworkKind::Steps => Some(Self::step_address(execution_id, &run, wait).await?),
            RunNetworkKind::Services | RunNetworkKind::FurtherServices(_) => None,
        };
        // Held until the address is taken, so two services placed at once are
        // not given one network.
        let mut further = match kind {
            RunNetworkKind::Steps => None,
            RunNetworkKind::Services | RunNetworkKind::FurtherServices(_) => {
                Some(run.further_services.lock().await)
            }
        };
        let network = match &mut further {
            Some(further) => self.service_network(execution_id, &run, further).await?,
            None => run.steps.clone(),
        };
        let subnet = network
            .subnet
            .expect("a run network is made in a subnet of the pool");
        let address = {
            let mut in_use = run.in_use.lock();
            let address = subnet
                .container_addresses()
                .find(|a| !in_use.contains_key(a))
                .ok_or_else(|| {
                    RunNetworkError::Runtime(format!(
                        "run network {} has no address left for another container",
                        network.name
                    ))
                })?;
            in_use.insert(address, hold);
            address
        };
        drop(further);
        let nal_address = subnet.nal_address();
        run.nal
            .bind_container_at(IpAddr::V4(address), binding, nal_address);
        if agent {
            run.nal.serve_dispatch(IpAddr::V4(address));
        }
        if let Err(e) = self.listen(&run).await {
            self.release(execution_id, address).await;
            return Err(e);
        }
        Ok(Placement {
            network: network.name,
            address,
            nal_address,
        })
    }

    /// A service network of the run that holds no service, made and joined by
    /// the network layer when every other is taken.
    async fn service_network(
        &self,
        execution_id: uuid::Uuid,
        run: &Run,
        further: &mut FurtherServices,
    ) -> Result<RunNetwork, RunNetworkError> {
        let free = std::iter::once(&run.services)
            .chain(&further.made)
            .find(|network| !run.is_taken(network));
        if let Some(network) = free {
            return Ok(network.clone());
        }
        // The run ended while this service waited for its turn here.
        if run.step_addresses.is_closed() {
            return Err(RunNetworkError::RunEnded(run.services.name.clone()));
        }
        let member = self.member(run).ok_or(RunNetworkError::NotBuilt)?;
        let network = self.network(execution_id, further.next()).await?;
        let address = network.subnet.map(|subnet| subnet.nal_address());
        if let Err(e) = self.provider.connect(&network, member, address).await {
            self.undo(&[&network]).await;
            return Err(e);
        }
        further.made.push(network.clone());
        Ok(network)
    }

    /// The container that is the network layer on `run`'s networks.
    fn member<'a>(&'a self, run: &'a Run) -> Option<&'a str> {
        match &self.attachment {
            NalAttachment::Container { container } => Some(container),
            NalAttachment::Sidecar { .. } => run.sidecar.as_deref(),
        }
    }

    /// Remove `run`'s service networks past its first, the network layer
    /// leaving each before.
    async fn end_further_services(&self, execution_id: uuid::Uuid, run: &Run) {
        let further = std::mem::take(&mut *run.further_services.lock().await);
        for network in further.made.iter().chain(&further.left) {
            if let Some(member) = self.member(run) {
                // It is not on one a process before this one made.
                let _ = self.provider.disconnect(network, member).await;
            }
            if let Err(e) = self.provider.destroy(network).await {
                // As the run's first two: its subnet stays held.
                warn!(network = %network.name, error = %e, "a run network was not removed");
                self.left
                    .lock()
                    .entry(execution_id)
                    .or_default()
                    .push(network.clone());
                continue;
            }
            if let Some(subnet) = network.subnet {
                self.pool.release(subnet);
            }
        }
    }

    /// A hold on one of the run's step addresses on this node, waiting up to
    /// `wait` behind the steps that asked before.
    async fn step_address(
        execution_id: uuid::Uuid,
        run: &Run,
        wait: Duration,
    ) -> Result<OwnedSemaphorePermit, RunNetworkError> {
        let network = &run.steps.name;
        if run.step_addresses.available_permits() == 0 {
            info!(
                execution_id = %execution_id,
                network = %network,
                wait_secs = wait.as_secs(),
                "a step waits for an address on its run's step network"
            );
        }
        match tokio::time::timeout(wait, run.step_addresses.clone().acquire_owned()).await {
            Ok(Ok(hold)) => Ok(hold),
            Ok(Err(_)) => Err(RunNetworkError::RunEnded(network.clone())),
            Err(_) => Err(RunNetworkError::NoAddressFree {
                network: network.clone(),
                addresses: run
                    .subnet(RunNetworkKind::Steps)
                    .container_addresses()
                    .count(),
                waited_secs: wait.as_secs(),
            }),
        }
    }

    /// Bind the container still running at `address` on `execution_id`'s
    /// `kind` network after this process restarted, as [`Self::place`] bound
    /// it (AEGIS ADR-172 D1). The run's networks are the ones the last
    /// process made; the network layer joins them again.
    pub async fn adopt(
        &self,
        execution_id: uuid::Uuid,
        kind: RunNetworkKind,
        address: Ipv4Addr,
        binding: ContainerBinding,
    ) -> Result<(), RunNetworkError> {
        self.check_open(&binding.policy)
            .map_err(RunNetworkError::Refused)?;
        let run = self.taken_up(execution_id).await?;
        let subnet = run.subnet(kind);
        if !subnet.container_addresses().any(|a| a == address) {
            return Err(RunNetworkError::Runtime(format!(
                "{address} is not a container's address on run network {}",
                run.network(kind).name
            )));
        }
        // It holds one of the step network's addresses, as when placed.
        let hold = match kind {
            RunNetworkKind::Steps => run.step_addresses.clone().try_acquire_owned().ok(),
            RunNetworkKind::Services | RunNetworkKind::FurtherServices(_) => None,
        };
        run.in_use.lock().insert(address, hold);
        run.nal
            .bind_container_at(IpAddr::V4(address), binding, subnet.nal_address());
        if let Err(e) = self.listen(&run).await {
            self.release(execution_id, address).await;
            return Err(e);
        }
        Ok(())
    }

    /// [`Self::adopt`] for the service still running at `address`. The network
    /// layer joins the service's network again, where that is not the run's
    /// first; once the service has ended, it serves a later one.
    pub async fn adopt_service(
        &self,
        execution_id: uuid::Uuid,
        address: Ipv4Addr,
        binding: ContainerBinding,
    ) -> Result<(), RunNetworkError> {
        self.check_open(&binding.policy)
            .map_err(RunNetworkError::Refused)?;
        let run = self.taken_up(execution_id).await?;
        let holds = |network: &RunNetwork| {
            network
                .subnet
                .is_some_and(|subnet| subnet.container_addresses().any(|a| a == address))
        };
        // Held until the address is taken, as where a service is placed.
        let mut further = run.further_services.lock().await;
        let network = if holds(&run.services) {
            run.services.clone()
        } else if let Some(at) = further.made.iter().position(holds) {
            further.made[at].clone()
        } else if let Some(at) = further.left.iter().position(holds) {
            let network = further.left[at].clone();
            let member = self.member(&run).ok_or(RunNetworkError::NotBuilt)?;
            let nal_address = network.subnet.map(|subnet| subnet.nal_address());
            // What the last process attached may be on it still.
            let _ = self.provider.disconnect(&network, member).await;
            self.provider.connect(&network, member, nal_address).await?;
            further.left.remove(at);
            further.made.push(network.clone());
            network
        } else {
            return Err(RunNetworkError::Runtime(format!(
                "{address} is not a container's address on a service network of run {execution_id}"
            )));
        };
        run.in_use.lock().insert(address, None);
        drop(further);
        let subnet = network
            .subnet
            .expect("a network that holds an address has a subnet");
        run.nal
            .bind_container_at(IpAddr::V4(address), binding, subnet.nal_address());
        if let Err(e) = self.listen(&run).await {
            self.release(execution_id, address).await;
            return Err(e);
        }
        Ok(())
    }

    /// The run of `execution_id` this process has, or the one the last
    /// process left, taken up now.
    async fn taken_up(&self, execution_id: uuid::Uuid) -> Result<Arc<Run>, RunNetworkError> {
        let mut runs = self.runs.lock().await;
        if let Some(run) = runs.get(&execution_id) {
            return Ok(run.clone());
        }
        self.claim_left().await?;
        let run = Arc::new(self.adopt_run(execution_id).await?);
        runs.insert(execution_id, run.clone());
        Ok(run)
    }

    /// The address of the network layer on `execution_id`'s `kind` network,
    /// where the run has its networks.
    pub async fn nal_address(
        &self,
        execution_id: uuid::Uuid,
        kind: RunNetworkKind,
    ) -> Option<Ipv4Addr> {
        let runs = self.runs.lock().await;
        runs.get(&execution_id)
            .map(|run| run.subnet(kind).nal_address())
    }

    /// Whether `address`, on one of `execution_id`'s networks, accepts a TCP
    /// connection from the network layer. A run with no networks does not.
    pub async fn probe(&self, execution_id: uuid::Uuid, address: SocketAddr) -> io::Result<()> {
        let run = self.runs.lock().await.get(&execution_id).cloned();
        match run {
            Some(run) => run.nal.probe(address).await,
            None => Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("run {execution_id} has no networks"),
            )),
        }
    }

    /// Unbind the container at `address` of `execution_id`, at its end. A
    /// step's address goes to the step that has waited longest for one.
    pub async fn release(&self, execution_id: uuid::Uuid, address: Ipv4Addr) {
        let runs = self.runs.lock().await;
        if let Some(run) = runs.get(&execution_id) {
            run.nal.unbind_container(IpAddr::V4(address));
            run.in_use.lock().remove(&address);
        }
    }

    /// End `execution_id`'s networks: detach the network layer, remove every
    /// network and give their subnets back. A step still waiting for an
    /// address is refused. A run with none is a no-op.
    pub async fn end_run(&self, execution_id: uuid::Uuid) {
        let ended = self.runs.lock().await.remove(&execution_id);
        let Some(run) = ended else {
            self.end_left(execution_id).await;
            return;
        };
        run.step_addresses.close();
        for task in run.tasks.lock().drain(..) {
            task.abort();
        }
        self.end_further_services(execution_id, &run).await;
        match (&self.attachment, &run.sidecar) {
            (NalAttachment::Container { container }, _) => {
                for network in [&run.steps, &run.services] {
                    if let Err(e) = self.provider.disconnect(network, container).await {
                        warn!(network = %network.name, error = %e, "the network layer did not detach from a run network");
                    }
                }
            }
            (NalAttachment::Sidecar { .. }, Some(id)) => {
                if let Some(sidecars) = &self.sidecars {
                    if let Err(e) = sidecars.remove(id).await {
                        warn!(sidecar = %id, error = %e, "the network layer's sidecar was not removed");
                    }
                }
            }
            (NalAttachment::Sidecar { .. }, None) => {}
        }
        for network in [&run.steps, &run.services] {
            if let Err(e) = self.provider.destroy(network).await {
                // The engine still holds its subnet, so no other run is
                // given it; the sweep removes the network later.
                warn!(network = %network.name, error = %e, "a run network was not removed");
                self.left
                    .lock()
                    .entry(execution_id)
                    .or_default()
                    .push(network.clone());
                continue;
            }
            if let Some(subnet) = network.subnet {
                self.pool.release(subnet);
            }
        }
        if let Some(dir) = &run.run_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
        info!(execution_id = %execution_id, "the run's networks are removed");
    }

    async fn run(&self, execution_id: uuid::Uuid) -> Result<Arc<Run>, RunNetworkError> {
        let mut runs = self.runs.lock().await;
        if let Some(run) = runs.get(&execution_id) {
            return Ok(run.clone());
        }
        self.claim_left().await?;
        // A run that comes back after a restart is on the networks it had; a
        // run whose old networks cannot be used is given new ones.
        let run = if self.is_left(execution_id) {
            match self.adopt_run(execution_id).await {
                Ok(run) => run,
                Err(e) => {
                    warn!(execution_id = %execution_id, error = %e, "a run's networks could not be taken up again; it is given new ones");
                    self.remove_left(execution_id).await;
                    self.start_run(execution_id).await?
                }
            }
        } else {
            self.start_run(execution_id).await?
        };
        let run = Arc::new(run);
        runs.insert(execution_id, run.clone());
        Ok(run)
    }

    async fn network(
        &self,
        execution_id: uuid::Uuid,
        kind: RunNetworkKind,
    ) -> Result<RunNetwork, RunNetworkError> {
        let subnet = self
            .pool
            .allocate(kind)
            .ok_or(RunNetworkError::PoolSpent)?;
        match self.provider.create(execution_id, kind, Some(subnet)).await {
            Ok(network) => Ok(network),
            Err(e) => {
                self.pool.release(subnet);
                Err(e)
            }
        }
    }

    async fn start_run(&self, execution_id: uuid::Uuid) -> Result<Run, RunNetworkError> {
        let steps = self.network(execution_id, RunNetworkKind::Steps).await?;
        let services = match self.network(execution_id, RunNetworkKind::Services).await {
            Ok(services) => services,
            Err(e) => {
                self.undo(&[&steps]).await;
                return Err(e);
            }
        };
        self.attach_run(execution_id, steps, services).await
    }

    /// The run of `execution_id` on the networks a process that has since
    /// died made: their subnets are claimed from the pool and what that
    /// process attached to them is detached.
    async fn adopt_run(&self, execution_id: uuid::Uuid) -> Result<Run, RunNetworkError> {
        let steps = self
            .existing_network(execution_id, RunNetworkKind::Steps)
            .await?;
        let services = match self
            .existing_network(execution_id, RunNetworkKind::Services)
            .await
        {
            Ok(services) => services,
            Err(e) => {
                // One found at start stays held until it is removed.
                if let Some(subnet) = steps.subnet.filter(|_| !self.is_left(execution_id)) {
                    self.pool.release(subnet);
                }
                return Err(e);
            }
        };
        // What the last process attached may be gone already.
        match &self.attachment {
            NalAttachment::Container { container } => {
                for network in [&steps, &services] {
                    let _ = self.provider.disconnect(network, container).await;
                }
            }
            NalAttachment::Sidecar { run_root, .. } => {
                if let Some(sidecars) = &self.sidecars {
                    let name = super::EngineSidecars::name_for(execution_id);
                    let _ = sidecars.remove(&name).await;
                }
                let _ = std::fs::remove_dir_all(run_root.join(execution_id.simple().to_string()));
            }
        }
        // Taken up or, on a failure, removed; one the engine does not remove
        // is left again.
        let taken_up = [steps.name.clone(), services.name.clone()];
        let further: Vec<RunNetwork> = self
            .left
            .lock()
            .remove(&execution_id)
            .unwrap_or_default()
            .into_iter()
            .filter(|network| !taken_up.contains(&network.name))
            .collect();
        match self.attach_run(execution_id, steps, services).await {
            Ok(run) => {
                self.adopt_service_networks(execution_id, &run, further)
                    .await;
                Ok(run)
            }
            Err(e) => {
                // The run's further service networks are on the engine still.
                if !further.is_empty() {
                    self.left
                        .lock()
                        .entry(execution_id)
                        .or_default()
                        .extend(further);
                }
                Err(e)
            }
        }
    }

    /// Keep every service network the last process made from a new service,
    /// one of its own perhaps still running there, and for the run's end to
    /// remove. `found` are those past the first that were found at start,
    /// their subnets claimed then.
    async fn adopt_service_networks(
        &self,
        execution_id: uuid::Uuid,
        run: &Run,
        mut found: Vec<RunNetwork>,
    ) {
        let first = run
            .services
            .subnet
            .and_then(|subnet| subnet.container_addresses().next());
        if let Some(address) = first {
            run.in_use.lock().insert(address, None);
        }
        let mut further = run.further_services.lock().await;
        loop {
            let kind = further.next();
            let network = match self.provider.existing(execution_id, kind).await {
                Ok(Some(network)) => network,
                Ok(None) => break,
                Err(e) => {
                    warn!(execution_id = %execution_id, error = %e, "the run's service networks could not be read");
                    break;
                }
            };
            let claimed = found.iter().any(|other| other.name == network.name);
            found.retain(|other| other.name != network.name);
            if !claimed && !network.subnet.is_some_and(|s| self.pool.claim(s)) {
                warn!(network = %network.name, "a run network of the last process is not in a free subnet of the pool");
                break;
            }
            further.left.push(network);
        }
        further.left.append(&mut found);
    }

    /// `kind`'s network of `execution_id` as the runtime still holds it, its
    /// subnet claimed from the pool.
    async fn existing_network(
        &self,
        execution_id: uuid::Uuid,
        kind: RunNetworkKind,
    ) -> Result<RunNetwork, RunNetworkError> {
        let network = self
            .provider
            .existing(execution_id, kind)
            .await?
            .ok_or_else(|| {
                RunNetworkError::Runtime(format!(
                    "run network {} is gone",
                    RunNetwork::name_of(kind, execution_id)
                ))
            })?;
        // One found at start was claimed then.
        let claimed = self.is_left(execution_id);
        if !network
            .subnet
            .is_some_and(|subnet| claimed || self.pool.claim(subnet))
        {
            return Err(RunNetworkError::Runtime(format!(
                "run network {} is not in a free subnet of spec.network_layer.subnet_pool",
                network.name
            )));
        }
        Ok(network)
    }

    /// Attach the network layer to a run's two networks. On a failure both
    /// are removed.
    async fn attach_run(
        &self,
        execution_id: uuid::Uuid,
        steps: RunNetwork,
        services: RunNetwork,
    ) -> Result<Run, RunNetworkError> {
        let steps_subnet = steps.subnet.expect("made in a subnet");
        let started = match &self.attachment {
            NalAttachment::Container { container } => {
                let mut joined = Vec::new();
                let mut failed = None;
                for network in [&steps, &services] {
                    let address = network.subnet.map(|s| s.nal_address());
                    match self.provider.connect(network, container, address).await {
                        Ok(()) => joined.push(network),
                        Err(e) => {
                            failed = Some(e);
                            break;
                        }
                    }
                }
                match failed {
                    None => Ok((
                        RunNal::new(
                            steps_subnet.nal_address(),
                            self.resolver.clone(),
                            Arc::new(DirectDialer),
                            self.internal.clone(),
                            self.sink.clone(),
                        ),
                        None,
                        None,
                        None,
                    )),
                    Some(e) => {
                        for network in joined {
                            let _ = self.provider.disconnect(network, container).await;
                        }
                        Err(e)
                    }
                }
            }
            NalAttachment::Sidecar {
                image,
                user,
                run_root,
            } => self
                .start_sidecar(execution_id, image, user, run_root, &steps, &services)
                .await
                .map(|(nal, control, id, dir)| (nal, Some(control), Some(id), Some(dir))),
        };
        let (nal, control, sidecar, run_dir) = match started {
            Ok(started) => started,
            Err(e) => {
                self.undo(&[&steps, &services]).await;
                return Err(e);
            }
        };
        if let Some(address) = self.dispatch.get() {
            nal.set_dispatch(*address);
        }
        // The run's CA is made with the run, and goes with it (D3). Without
        // one, a terminate rule's step is refused before its container.
        if let Some(node) = self.termination.get() {
            match RunTermination::mint(execution_id, node.clone()) {
                Ok(termination) => nal.set_termination(termination),
                Err(e) => warn!(execution_id = %execution_id, error = %e, "the run has no CA"),
            }
        }
        info!(
            execution_id = %execution_id,
            steps = %steps.name,
            services = %services.name,
            "the run's networks are made and the network layer attached"
        );
        let step_addresses = steps_subnet.container_addresses().count();
        Ok(Run {
            steps,
            services,
            further_services: tokio::sync::Mutex::default(),
            nal,
            in_use: Mutex::new(BTreeMap::new()),
            step_addresses: Arc::new(Semaphore::new(step_addresses)),
            listening: tokio::sync::Mutex::new(BTreeSet::new()),
            tasks: Mutex::new(Vec::new()),
            control: control.map(tokio::sync::Mutex::new),
            sidecar,
            run_dir,
        })
    }

    async fn start_sidecar(
        &self,
        execution_id: uuid::Uuid,
        image: &str,
        user: &str,
        run_root: &std::path::Path,
        steps: &RunNetwork,
        services: &RunNetwork,
    ) -> Result<(RunNal, UnixStream, String, PathBuf), RunNetworkError> {
        let runtime_error = |what: &str, e: io::Error| {
            RunNetworkError::Runtime(format!("the network layer's run directory: {what}: {e}"))
        };
        let Some(sidecars) = &self.sidecars else {
            return Err(RunNetworkError::NotBuilt);
        };
        let dir = run_root.join(execution_id.simple().to_string());
        // Its sockets go with a start that fails: the run's next step makes
        // them again.
        let mut unfinished = UnfinishedRunDir(Some(dir.clone()));
        std::fs::create_dir_all(&dir).map_err(|e| runtime_error("create", e))?;
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                .map_err(|e| runtime_error("restrict", e))?;
        }
        let control = UnixListener::bind(dir.join(CONTROL_SOCKET))
            .map_err(|e| runtime_error("listen on control", e))?;
        let conn = UnixListener::bind(dir.join(CONN_SOCKET))
            .map_err(|e| runtime_error("listen on conn", e))?;
        {
            use std::os::unix::fs::PermissionsExt;
            for socket in [CONTROL_SOCKET, CONN_SOCKET] {
                std::fs::set_permissions(dir.join(socket), std::fs::Permissions::from_mode(0o600))
                    .map_err(|e| runtime_error("restrict a socket", e))?;
            }
        }
        let nal = RunNal::new(
            steps.subnet.expect("made in a subnet").nal_address(),
            self.resolver.clone(),
            Arc::new(SidecarDialer {
                dial_socket: dir.join(DIAL_SOCKET),
                run_networks: self.pool.range(),
            }),
            self.internal.clone(),
            self.sink.clone(),
        );
        let id = sidecars
            .start(execution_id, image, user, &dir, steps, services)
            .await?;
        let accepted =
            tokio::time::timeout(std::time::Duration::from_secs(30), control.accept()).await;
        let control = match accepted {
            Ok(Ok((stream, _))) => stream,
            Ok(Err(e)) => {
                let _ = sidecars.remove(&id).await;
                return Err(runtime_error("accept the sidecar", e));
            }
            Err(_) => {
                let _ = sidecars.remove(&id).await;
                return Err(RunNetworkError::Runtime(
                    "the network layer's sidecar did not connect within 30s".to_string(),
                ));
            }
        };
        let serving = nal.clone();
        tokio::spawn(async move {
            if let Err(e) = serving.serve_unix(conn).await {
                warn!(error = %e, "the network layer stopped serving its sidecar");
            }
        });
        unfinished.0 = None;
        Ok((nal, control, id, dir))
    }

    /// Remove `networks`. One the engine does not remove, as while a service
    /// of the last process is on it, stays left with its subnet held, to be
    /// tried again.
    async fn undo(&self, networks: &[&RunNetwork]) {
        for &network in networks {
            if let Err(e) = self.provider.destroy(network).await {
                warn!(network = %network.name, error = %e, "a run network was not removed");
                self.left
                    .lock()
                    .entry(network.execution_id)
                    .or_default()
                    .push(network.clone());
                continue;
            }
            if let Some(subnet) = network.subnet {
                self.pool.release(subnet);
            }
        }
    }

    /// Listen on every port the run's bound containers need, on each of the
    /// run's networks, where the layer does not listen yet.
    async fn listen(&self, run: &Run) -> Result<(), RunNetworkError> {
        let mut listening = run.listening.lock().await;
        let addresses = match &run.control {
            Some(_) => vec![Ipv4Addr::UNSPECIFIED],
            None => run.nal_addresses().await,
        };
        let wanted: BTreeSet<(Ipv4Addr, Listen)> = run
            .nal
            .listens()
            .into_iter()
            .flat_map(|listen| addresses.iter().map(move |address| (*address, listen)))
            .collect();
        for (address, listen) in wanted.difference(&listening.clone()) {
            match &run.control {
                Some(control) => {
                    control
                        .lock()
                        .await
                        .write_all(listen.line().as_bytes())
                        .await
                        .map_err(|e| {
                            RunNetworkError::Runtime(format!(
                                "the network layer's sidecar is gone: {e}"
                            ))
                        })?;
                }
                None => {
                    let task = self.listen_in_process(&run.nal, *address, *listen).await?;
                    run.tasks.lock().push(task);
                }
            }
            listening.insert((*address, *listen));
        }
        Ok(())
    }

    async fn listen_in_process(
        &self,
        nal: &RunNal,
        address: Ipv4Addr,
        listen: Listen,
    ) -> Result<JoinHandle<()>, RunNetworkError> {
        let refused = |port: u16, e: io::Error| {
            RunNetworkError::Runtime(format!(
                "the network layer cannot listen on {address}:{port}: {e}"
            ))
        };
        let nal = nal.clone();
        Ok(match listen {
            Listen::Tcp(port) => {
                let listener = TcpListener::bind((address, port))
                    .await
                    .map_err(|e| refused(port, e))?;
                tokio::spawn(async move {
                    let _ = nal.serve_tcp(listener).await;
                })
            }
            Listen::Udp(port) => {
                let socket = UdpSocket::bind((address, port))
                    .await
                    .map_err(|e| refused(port, e))?;
                tokio::spawn(async move {
                    let _ = nal.serve_dns_udp(socket).await;
                })
            }
        })
    }
}

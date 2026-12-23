// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The network layer of a node's runs (AEGIS ADR-169 D6, D8, and the
//! Update of 2026-12-19, item 1).
//!
//! At a run's first container the layer creates its two internal networks,
//! the step network and the service network, each in a /28 of the node's
//! pool, and attaches the network layer to both at the subnet's second
//! host:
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
//! has, and its `RUN` containers share it (AEGIS ADR-174 D5). At the run's
//! end the
//! layer detaches, removes both networks and gives their subnets back.

use super::forwarder::{self, Listen, CONN_SOCKET, CONTROL_SOCKET, DIAL_SOCKET};
use super::nal::{ContainerBinding, Dialer, DirectDialer, Resolver, RunNal, Upstream};
use super::terminate::{NodeTermination, RunTermination};
use crate::domain::network_decision::InternalHosts;
use crate::domain::network_event::NetworkEventSink;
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
    runs: tokio::sync::Mutex<HashMap<uuid::Uuid, Arc<Run>>>,
    /// The networks a process that has since died left, by run, until their
    /// run comes back or they are removed (zaru ITEM-1946). Their subnets are
    /// held in `pool`.
    left: Mutex<HashMap<uuid::Uuid, Vec<RunNetwork>>>,
}

struct Run {
    steps: RunNetwork,
    services: RunNetwork,
    nal: RunNal,
    /// Each placed container's address, a step's with its hold on one of
    /// `step_addresses`.
    in_use: Mutex<BTreeMap<Ipv4Addr, Option<OwnedSemaphorePermit>>>,
    /// One permit per container address of the step network, given out in
    /// the order they are asked for. Closed when the run ends.
    step_addresses: Arc<Semaphore>,
    listening: tokio::sync::Mutex<BTreeSet<Listen>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    control: Option<tokio::sync::Mutex<UnixStream>>,
    sidecar: Option<String>,
    run_dir: Option<PathBuf>,
}

impl Run {
    fn network(&self, kind: RunNetworkKind) -> &RunNetwork {
        match kind {
            RunNetworkKind::Steps => &self.steps,
            RunNetworkKind::Services => &self.services,
        }
    }

    fn subnet(&self, kind: RunNetworkKind) -> Subnet {
        self.network(kind)
            .subnet
            .expect("a run network is made in a subnet of the pool")
    }
}

/// [`Dialer`] of a host-process node: a peer on the run's service network
/// through the sidecar, anything else straight from the host.
struct SidecarDialer {
    dial_socket: PathBuf,
    services: Subnet,
}

#[async_trait::async_trait]
impl Dialer for SidecarDialer {
    async fn dial(&self, address: SocketAddr) -> io::Result<Box<dyn Upstream>> {
        match address.ip() {
            IpAddr::V4(v4) if self.services.contains(v4) => Ok(Box::new(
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
            runs: tokio::sync::Mutex::new(HashMap::new()),
            left: Mutex::new(HashMap::new()),
        }
    }

    /// Keep every run network the engine holds now out of other runs' way:
    /// its subnet is given to no other. Called once at start, before any run
    /// has a network. Answers how many runs left one.
    pub async fn claim_left(&self) -> Result<usize, RunNetworkError> {
        let networks = self.provider.left().await?;
        let _runs = self.runs.lock().await;
        let mut left = self.left.lock();
        for network in networks {
            if let Some(subnet) = network.subnet {
                self.pool.claim(subnet);
            }
            left.entry(network.execution_id).or_default().push(network);
        }
        Ok(left.len())
    }

    /// The runs whose networks a dead process left and that have not come
    /// back.
    pub fn left_runs(&self) -> Vec<uuid::Uuid> {
        self.left.lock().keys().copied().collect()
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

    /// Place a container of `execution_id` on its `kind` network, bound to
    /// `binding` before it starts; the run's networks are made at its first.
    ///
    /// A step waits up to `wait` for an address when the run's other steps
    /// on this node hold them all. A service does not wait: a state's
    /// services are placed together and held until it ends, so two states
    /// each waiting for the other's would never start.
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
        let placed = self.place_bound(execution_id, kind, binding, wait).await;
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
    ) -> Result<Placement, RunNetworkError> {
        let run = self.run(execution_id).await?;
        let hold = match kind {
            RunNetworkKind::Steps => Some(Self::step_address(execution_id, &run, wait).await?),
            RunNetworkKind::Services => None,
        };
        let subnet = run.subnet(kind);
        let address = {
            let mut in_use = run.in_use.lock();
            let address = subnet
                .container_addresses()
                .find(|a| !in_use.contains_key(a))
                .ok_or_else(|| {
                    RunNetworkError::Runtime(format!(
                        "run network {} has no address left for another container",
                        run.network(kind).name
                    ))
                })?;
            in_use.insert(address, hold);
            address
        };
        let nal_address = subnet.nal_address();
        run.nal
            .bind_container_at(IpAddr::V4(address), binding, nal_address);
        if let Err(e) = self.listen(&run).await {
            self.release(execution_id, address).await;
            return Err(e);
        }
        Ok(Placement {
            network: run.network(kind).name.clone(),
            address,
            nal_address,
        })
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
        let run = {
            let mut runs = self.runs.lock().await;
            match runs.get(&execution_id) {
                Some(run) => run.clone(),
                None => {
                    let run = Arc::new(self.adopt_run(execution_id).await?);
                    runs.insert(execution_id, run.clone());
                    run
                }
            }
        };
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
            RunNetworkKind::Services => None,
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

    /// End `execution_id`'s networks: detach the network layer, remove both
    /// networks and give their subnets back. A step still waiting for an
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
        let subnet = self.pool.allocate().ok_or(RunNetworkError::PoolSpent)?;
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
        // Taken up or, on a failure, removed: either way they are left no more.
        let run = self.attach_run(execution_id, steps, services).await;
        self.left.lock().remove(&execution_id);
        run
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
                services: services.subnet.expect("made in a subnet"),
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
        Ok((nal, control, id, dir))
    }

    async fn undo(&self, networks: &[&RunNetwork]) {
        for network in networks {
            let _ = self.provider.destroy(network).await;
            if let Some(subnet) = network.subnet {
                self.pool.release(subnet);
            }
        }
    }

    /// Listen on every port the run's bound containers need and the layer
    /// does not listen on yet.
    async fn listen(&self, run: &Run) -> Result<(), RunNetworkError> {
        let mut listening = run.listening.lock().await;
        let wanted = run.nal.listens();
        for listen in wanted.difference(&listening.clone()) {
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
                    for kind in [RunNetworkKind::Steps, RunNetworkKind::Services] {
                        let address = run.subnet(kind).nal_address();
                        let task = self.listen_in_process(&run.nal, address, *listen).await?;
                        run.tasks.lock().push(task);
                    }
                }
            }
            listening.insert(*listen);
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

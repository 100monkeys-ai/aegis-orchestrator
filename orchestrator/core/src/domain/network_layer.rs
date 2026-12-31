//! # The Network Abstraction Layer (AEGIS ADR-169)
//!
//! No AEGIS workload has its own way off its host. A run's containers
//! (agents, ContainerRun and ParallelContainerRun steps, git steps,
//! services) sit on networks of the run's own with no default route; the
//! orchestrator's network layer is the only member of them with a second
//! interface, and every connection out goes through it, under the policy
//! the manifest declares, deny by default, and is recorded as an event.
//!
//! Each run has two kinds of such networks (ADR-169, Update of 2026-12-19,
//! item 1): the step network, for its agent, step and git containers, and
//! its service networks, one for each service running at once (Update of
//! 2026-12-23, services separated). A step shares no network with a service,
//! nor a service with another, so the only way to a peer is the network
//! layer's peer rule.
//!
//! This module holds the run networks a container runtime creates for a
//! run, the subnets they are made in, and the runtime's port to them.

use std::collections::BTreeSet;
use std::net::Ipv4Addr;

use parking_lot::Mutex;

/// Which of a run's networks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RunNetworkKind {
    /// The run's agent, step and git containers, and the network layer.
    Steps,
    /// The run's first service, and the network layer.
    Services,
    /// The run's `n`th service network, from 2 on: one service, and the
    /// network layer.
    FurtherServices(u32),
}

impl RunNetworkKind {
    /// A run's `n`th service network, counted from 1.
    pub fn of_service(n: u32) -> Self {
        if n < 2 {
            RunNetworkKind::Services
        } else {
            RunNetworkKind::FurtherServices(n)
        }
    }

    fn prefix(self) -> &'static str {
        match self {
            RunNetworkKind::Steps => "aegis-run",
            RunNetworkKind::Services | RunNetworkKind::FurtherServices(_) => "aegis-svc",
        }
    }

    /// The size of its subnet.
    fn subnet_prefix(self) -> u8 {
        match self {
            RunNetworkKind::Steps => STEP_SUBNET_PREFIX,
            RunNetworkKind::Services | RunNetworkKind::FurtherServices(_) => SERVICE_SUBNET_PREFIX,
        }
    }
}

/// One network of one run: internal, with no route off the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunNetwork {
    /// The network's name on the container runtime: `aegis-run-<execution>`,
    /// `aegis-svc-<execution>`, or `aegis-svc-<execution>-<n>` for a further
    /// service network.
    pub name: String,
    /// The execution the network belongs to.
    pub execution_id: uuid::Uuid,
    pub kind: RunNetworkKind,
    /// The network's subnet, from the node's pool; `None` where the runtime
    /// chose it.
    pub subnet: Option<Subnet>,
}

impl RunNetwork {
    /// The runtime name of the step network of `execution_id`.
    pub fn name_for(execution_id: uuid::Uuid) -> String {
        Self::name_of(RunNetworkKind::Steps, execution_id)
    }

    /// The runtime name of `kind`'s network of `execution_id`.
    pub fn name_of(kind: RunNetworkKind, execution_id: uuid::Uuid) -> String {
        let name = format!("{}-{}", kind.prefix(), execution_id.simple());
        match kind {
            RunNetworkKind::FurtherServices(n) => format!("{name}-{n}"),
            RunNetworkKind::Steps | RunNetworkKind::Services => name,
        }
    }

    /// Which of `execution_id`'s service networks is named `name`, counted
    /// from 1; `None` for a name that is none of them.
    pub fn service_of(name: &str, execution_id: uuid::Uuid) -> Option<u32> {
        let first = Self::name_of(RunNetworkKind::Services, execution_id);
        match name.strip_prefix(&first)? {
            "" => Some(1),
            further => {
                let n = further.strip_prefix('-')?.parse().ok()?;
                (n > 1).then_some(n)
            }
        }
    }
}

/// An IPv4 subnet of a run network.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Subnet {
    pub base: Ipv4Addr,
    pub prefix: u8,
}

impl Subnet {
    /// Read `a.b.c.d/n`.
    pub fn parse(text: &str) -> Result<Subnet, String> {
        let (base, prefix) = text
            .trim()
            .split_once('/')
            .ok_or_else(|| format!("{text:?} is not a subnet in a.b.c.d/n form"))?;
        let base: Ipv4Addr = base
            .parse()
            .map_err(|_| format!("{text:?} is not a subnet in a.b.c.d/n form"))?;
        let prefix: u8 = prefix
            .parse()
            .ok()
            .filter(|p| *p <= 30)
            .ok_or_else(|| format!("{text:?}: the prefix is 0 to 30"))?;
        let subnet = Subnet { base, prefix };
        if u32::from(base) & !subnet.mask() != 0 {
            return Err(format!("{text:?}: the address has bits set past /{prefix}"));
        }
        Ok(subnet)
    }

    fn mask(&self) -> u32 {
        if self.prefix == 0 {
            0
        } else {
            u32::MAX << (32 - self.prefix)
        }
    }

    fn size(&self) -> u32 {
        1u32 << (32 - self.prefix)
    }

    /// The address `offset` into the subnet.
    pub fn host(&self, offset: u32) -> Ipv4Addr {
        Ipv4Addr::from(u32::from(self.base) + offset)
    }

    /// The first host, which no container is given: an engine that keeps an
    /// address of its own on a bridge takes this one.
    pub fn gateway(&self) -> Ipv4Addr {
        self.host(1)
    }

    /// The network layer's address on the network: the second host.
    pub fn nal_address(&self) -> Ipv4Addr {
        self.host(2)
    }

    /// The addresses the run's containers are given: every host past the
    /// network layer's.
    pub fn container_addresses(&self) -> impl Iterator<Item = Ipv4Addr> + '_ {
        (3..self.size() - 1).map(|offset| self.host(offset))
    }

    pub fn contains(&self, address: Ipv4Addr) -> bool {
        u32::from(address) & self.mask() == u32::from(self.base)
    }
}

impl std::fmt::Display for Subnet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.base, self.prefix)
    }
}

/// The size of a run's step network. A parent agent holds its address while
/// it waits for a child, so a wide run needs more than a /28 has (ADR-169,
/// Update of 2026-12-23, agents on the run network, item 6).
pub const STEP_SUBNET_PREFIX: u8 = 26;
/// The size of a service network.
pub const SERVICE_SUBNET_PREFIX: u8 = 28;
/// The smallest pool that holds one run's step and service network.
pub const SMALLEST_POOL_PREFIX: u8 = 25;

/// The node's pool of run subnets (`spec.network_layer.subnet_pool`): a /26
/// for a step network and a /28 for a service network (ADR-169 D8), handed
/// out and taken back.
#[derive(Debug)]
pub struct SubnetPool {
    pool: Subnet,
    /// The pool's /28s that are in use, by their place in it.
    in_use: Mutex<BTreeSet<u32>>,
}

impl SubnetPool {
    pub fn new(pool: Subnet) -> Result<Self, String> {
        if pool.prefix > SMALLEST_POOL_PREFIX {
            return Err(format!(
                "spec.network_layer.subnet_pool {pool} is smaller than the /{SMALLEST_POOL_PREFIX} one run's networks need"
            ));
        }
        Ok(Self {
            pool,
            in_use: Mutex::new(BTreeSet::new()),
        })
    }

    /// The addresses the node's run networks are made in.
    pub fn range(&self) -> Subnet {
        self.pool
    }

    /// The next free subnet of `kind`'s size, or `None` when the pool has
    /// none left.
    pub fn allocate(&self, kind: RunNetworkKind) -> Option<Subnet> {
        let prefix = kind.subnet_prefix();
        let mut in_use = self.in_use.lock();
        let (subnet, blocks) = (0..1u32 << (prefix - self.pool.prefix))
            .map(|index| Subnet {
                base: self.pool.host(index << (32 - prefix)),
                prefix,
            })
            .filter_map(|subnet| Some((subnet, self.blocks_of(subnet)?)))
            .find(|(_, blocks)| !blocks.clone().any(|block| in_use.contains(&block)))?;
        in_use.extend(blocks);
        Some(subnet)
    }

    /// Mark `subnet` in use, as a network the runtime already holds is.
    /// False, and nothing marked, when it is not the pool's or part of it is
    /// in use.
    pub fn claim(&self, subnet: Subnet) -> bool {
        let Some(blocks) = self.blocks_of(subnet) else {
            return false;
        };
        let mut in_use = self.in_use.lock();
        if blocks.clone().any(|block| in_use.contains(&block)) {
            return false;
        }
        in_use.extend(blocks);
        true
    }

    /// Give `subnet` back.
    pub fn release(&self, subnet: Subnet) {
        if let Some(blocks) = self.blocks_of(subnet) {
            let mut in_use = self.in_use.lock();
            for block in blocks {
                in_use.remove(&block);
            }
        }
    }

    /// The pool's /28s that `subnet` is made of; `None` for one that is not
    /// of the pool.
    fn blocks_of(&self, subnet: Subnet) -> Option<std::ops::Range<u32>> {
        let sizes = self.pool.prefix..=SERVICE_SUBNET_PREFIX;
        if !sizes.contains(&subnet.prefix) || !self.pool.contains(subnet.base) {
            return None;
        }
        let offset = u32::from(subnet.base) - u32::from(self.pool.base);
        let first = offset >> (32 - SERVICE_SUBNET_PREFIX);
        Some(first..first + (1u32 << (SERVICE_SUBNET_PREFIX - subnet.prefix)))
    }
}

/// Why a run network was not made or removed.
#[derive(Debug, thiserror::Error)]
pub enum RunNetworkError {
    /// The network layer is not built for this runtime.
    #[error("the network layer is not built for this container runtime")]
    NotBuilt,
    /// The node's subnet pool has no subnet left.
    #[error("spec.network_layer.subnet_pool has no subnet left for another run network")]
    PoolSpent,
    /// No address of a run's step network came free within a step's wait.
    #[error(
        "all {addresses} container addresses of run network {network} on this node are taken by \
         the run's other steps, and none came free within {waited_secs}s"
    )]
    NoAddressFree {
        network: String,
        addresses: usize,
        waited_secs: u64,
    },
    /// The network layer does not bind the container, in a sentence that says
    /// why. It is the container's policy or the node's configuration, not the
    /// runtime.
    #[error("{0}")]
    Refused(String),
    /// The run ended while a step of it waited for an address.
    #[error("the run ended while the step waited for an address on run network {0}")]
    RunEnded(String),
    /// The node's Docker is older than the oldest a run network is made on.
    #[error(
        "this node runs Docker {found}, and AEGIS needs Docker {needed} or later to run container \
         steps. An operator of AEGIS updates Docker on the node; then run the workflow again"
    )]
    EngineTooOld { found: String, needed: u32 },
    /// The node runs Podman, and a run network cannot be made through
    /// Podman's own API.
    #[error(
        "this node runs Podman, and AEGIS needs Podman 4 or later, with \
         spec.runtime.container_socket_path naming its socket, to run container steps. An \
         operator of AEGIS sets it on the node; then run the workflow again"
    )]
    PodmanApiNeeded,
    /// The node's container engine did not say a version that can be read.
    #[error(
        "AEGIS needs Docker {needed} or later, or Podman, to run container steps, and could not \
         read the version of this node's container engine: {reason}. An operator of AEGIS checks \
         the engine of the node; then run the workflow again"
    )]
    EngineVersionUnread { reason: String, needed: u32 },
    /// The container runtime refused, in its own words.
    #[error(
        "the container runtime refused the run network: {0}. Run the workflow again; if it fails \
         again, an operator of AEGIS checks the container runtime of the node it ran on"
    )]
    Runtime(String),
}

/// A container runtime's run networks (Docker, Podman; Kubernetes and
/// Firecracker follow): created at run start, removed at run end.
#[async_trait::async_trait]
pub trait RunNetworkProvider: Send + Sync {
    /// Create `kind`'s internal network of `execution_id`, in `subnet`
    /// where one is given.
    async fn create(
        &self,
        execution_id: uuid::Uuid,
        kind: RunNetworkKind,
        subnet: Option<Subnet>,
    ) -> Result<RunNetwork, RunNetworkError>;
    /// `kind`'s network of `execution_id` as the runtime still holds it, made
    /// by a process that has since died; by default, none.
    async fn existing(
        &self,
        _execution_id: uuid::Uuid,
        _kind: RunNetworkKind,
    ) -> Result<Option<RunNetwork>, RunNetworkError> {
        Ok(None)
    }
    /// Every run network the runtime holds. Read at start, when a process
    /// that has since died made them all; by default, none.
    async fn left(&self) -> Result<Vec<RunNetwork>, RunNetworkError> {
        Ok(Vec::new())
    }
    /// Remove a run's network.
    async fn destroy(&self, network: &RunNetwork) -> Result<(), RunNetworkError>;
    /// Attach the running container `container` to `network` at `address`.
    async fn connect(
        &self,
        network: &RunNetwork,
        container: &str,
        address: Option<Ipv4Addr>,
    ) -> Result<(), RunNetworkError>;
    /// Detach `container` from `network`.
    async fn disconnect(
        &self,
        network: &RunNetwork,
        container: &str,
    ) -> Result<(), RunNetworkError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_network_the_runtime_refused_says_what_to_do() {
        let said = RunNetworkError::Runtime("network name already used".to_string()).to_string();
        assert!(said.contains("network name already used"), "{said}");
        assert!(said.contains("Run the workflow again"), "{said}");
    }

    #[test]
    fn a_service_networks_name_says_which_of_its_run_it_is() {
        let (run, other) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        for n in [1, 2, 13] {
            let name = RunNetwork::name_of(RunNetworkKind::of_service(n), run);
            assert_eq!(RunNetwork::service_of(&name, run), Some(n));
            assert_eq!(RunNetwork::service_of(&name, other), None);
        }
        let first = RunNetwork::name_of(RunNetworkKind::Services, run);
        for none in [
            RunNetwork::name_for(run),
            format!("{first}-1"),
            format!("{first}-x"),
            format!("{first}2"),
        ] {
            assert_eq!(RunNetwork::service_of(&none, run), None, "{none}");
        }
    }

    #[test]
    fn a_subnets_containers_are_given_every_host_past_the_network_layers() {
        let subnet = Subnet::parse("10.89.0.16/28").unwrap();
        let containers: Vec<Ipv4Addr> = subnet.container_addresses().collect();
        assert_eq!(containers.len(), 12);
        assert_eq!(containers.first(), Some(&Ipv4Addr::new(10, 89, 0, 19)));
        assert_eq!(containers.last(), Some(&Ipv4Addr::new(10, 89, 0, 30)));
        assert!(!containers.contains(&subnet.gateway()));
        assert!(!containers.contains(&subnet.nal_address()));
    }

    /// A parent agent holds its address while it waits for a child, so a
    /// run's step network takes a /26 (AEGIS ADR-169, Update of 2026-12-23,
    /// agents on the run network, item 6).
    #[test]
    fn a_step_network_takes_a_26_and_a_service_network_a_28() {
        let pool = SubnetPool::new(Subnet::parse("10.89.0.0/24").unwrap()).unwrap();
        let mut given = Vec::new();
        for _ in 0..3 {
            let steps = pool.allocate(RunNetworkKind::Steps).unwrap();
            let services = pool.allocate(RunNetworkKind::Services).unwrap();
            assert_eq!((steps.prefix, services.prefix), (26, 28));
            assert_eq!(steps.container_addresses().count(), 60);
            assert_eq!(services.container_addresses().count(), 12);
            given.extend([steps, services]);
        }
        for (i, one) in given.iter().enumerate() {
            for other in &given[i + 1..] {
                assert!(
                    !one.contains(other.base) && !other.contains(one.base),
                    "{one} and {other} overlap"
                );
            }
        }
        assert_eq!(pool.allocate(RunNetworkKind::Steps), None);
        pool.release(given[0]);
        assert_eq!(pool.allocate(RunNetworkKind::Steps), Some(given[0]));
    }

    #[test]
    fn a_subnet_the_engine_holds_is_claimed_whole_and_given_to_no_run() {
        let pool = SubnetPool::new(Subnet::parse("10.89.0.0/25").unwrap()).unwrap();
        // A step network made before the step network took a /26.
        assert!(pool.claim(Subnet::parse("10.89.0.16/28").unwrap()));
        assert!(!pool.claim(Subnet::parse("10.89.0.0/26").unwrap()));
        assert_eq!(
            pool.allocate(RunNetworkKind::Steps),
            Some(Subnet::parse("10.89.0.64/26").unwrap())
        );
        assert!(!pool.claim(Subnet::parse("10.90.0.0/28").unwrap()));
    }

    #[test]
    fn a_pool_that_holds_no_run_is_refused() {
        let why = SubnetPool::new(Subnet::parse("10.89.0.0/26").unwrap()).unwrap_err();
        assert!(why.contains("10.89.0.0/26") && why.contains("/25"), "{why}");
    }
}

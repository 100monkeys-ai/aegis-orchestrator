//! # The Network Abstraction Layer (AEGIS ADR-169)
//!
//! No AEGIS workload has its own way off its host. A run's containers
//! (agents, ContainerRun and ParallelContainerRun steps, git steps,
//! services) sit on a network of the run's own with no default route; the
//! orchestrator's network layer is the only member of it with a second
//! interface, and every connection out goes through it, under the policy
//! the manifest declares, deny by default, and is recorded as an event.
//!
//! This module holds the run network a container runtime creates for a
//! run. The policy types, the proxy core and its frontends follow in the
//! same batch.

/// The network of one run: internal, with no route off the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunNetwork {
    /// The network's name on the container runtime: `aegis-run-<execution>`.
    pub name: String,
    /// The execution the network belongs to.
    pub execution_id: uuid::Uuid,
}

impl RunNetwork {
    /// The runtime name of the network of `execution_id`.
    pub fn name_for(execution_id: uuid::Uuid) -> String {
        format!("aegis-run-{}", execution_id.simple())
    }
}

/// Why a run network was not made or removed.
#[derive(Debug, thiserror::Error)]
pub enum RunNetworkError {
    /// The network layer is not built for this runtime.
    #[error("the network layer is not built for this container runtime")]
    NotBuilt,
    /// The container runtime refused, in its own words.
    #[error("the container runtime refused the run network: {0}")]
    Runtime(String),
}

/// A container runtime's run networks (Docker, Podman; Kubernetes and
/// Firecracker follow): created at run start, removed at run end.
#[async_trait::async_trait]
pub trait RunNetworkProvider: Send + Sync {
    /// Create the internal network of `execution_id`.
    async fn create(&self, execution_id: uuid::Uuid) -> Result<RunNetwork, RunNetworkError>;
    /// Remove a run's network.
    async fn destroy(&self, network: &RunNetwork) -> Result<(), RunNetworkError>;
}

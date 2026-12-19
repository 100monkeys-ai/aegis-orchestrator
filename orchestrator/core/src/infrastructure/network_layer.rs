//! Run networks on a Docker-API engine, Docker or Podman (AEGIS ADR-169 D8).

pub mod dns;
pub mod forwarder;
pub mod nal;
pub mod proxy_protocol;
pub mod tls;

use crate::domain::network_layer::{RunNetwork, RunNetworkError, RunNetworkProvider};
use bollard::models::{HostConfig, NetworkCreateRequest};
use bollard::Docker;
use std::collections::HashMap;

/// The label a run network carries: the execution it belongs to.
pub const RUN_NETWORK_EXECUTION_LABEL: &str = "aegis.ai/execution";

/// [`RunNetworkProvider`] on a Docker-API engine: Docker, or Podman's
/// compatible API, rootful or rootless.
///
/// A run network is `--internal`: the engine gives it no gateway and no
/// NAT, so a container on it has no route off the host. IPv6 is off.
pub struct EngineRunNetworkProvider {
    docker: Docker,
}

impl EngineRunNetworkProvider {
    pub fn new(docker: Docker) -> Self {
        Self { docker }
    }
}

#[async_trait::async_trait]
impl RunNetworkProvider for EngineRunNetworkProvider {
    async fn create(&self, execution_id: uuid::Uuid) -> Result<RunNetwork, RunNetworkError> {
        let name = RunNetwork::name_for(execution_id);
        let request = NetworkCreateRequest {
            name: name.clone(),
            driver: Some("bridge".to_string()),
            internal: Some(true),
            attachable: Some(false),
            enable_ipv6: Some(false),
            labels: Some(HashMap::from([(
                RUN_NETWORK_EXECUTION_LABEL.to_string(),
                execution_id.to_string(),
            )])),
            ..Default::default()
        };
        match self.docker.create_network(request).await {
            // Podman's compatible API answers a create with `"Warning": null`,
            // which the Docker API's response type cannot read. bollard reads
            // a body only once the engine has answered 2xx, so the network
            // was made all the same.
            Ok(_) | Err(bollard::errors::Error::JsonDataError { .. }) => {}
            Err(e) => return Err(RunNetworkError::Runtime(e.to_string())),
        }
        Ok(RunNetwork { name, execution_id })
    }

    async fn destroy(&self, network: &RunNetwork) -> Result<(), RunNetworkError> {
        self.docker
            .remove_network(&network.name)
            .await
            .map_err(|e| RunNetworkError::Runtime(e.to_string()))
    }
}

/// The host configuration every tenant container is created with on its
/// run's network (ADR-169 D8): that network alone, no host network, not
/// privileged, every capability dropped, no new privileges, no extra
/// hosts and no published ports.
pub fn tenant_host_config(network: &RunNetwork) -> HostConfig {
    HostConfig {
        network_mode: Some(network.name.clone()),
        privileged: Some(false),
        cap_drop: Some(vec!["ALL".to_string()]),
        security_opt: Some(vec!["no-new-privileges".to_string()]),
        ..Default::default()
    }
}

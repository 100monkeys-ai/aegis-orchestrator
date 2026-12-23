//! Run networks on a Docker-API engine, Docker or Podman (AEGIS ADR-169 D8).

pub mod dns;
pub mod forwarder;
pub mod nal;
pub mod proxy_protocol;
pub mod run;
pub mod steps;
pub mod terminate;
pub mod tls;
pub mod wire;

use crate::domain::network_layer::{
    RunNetwork, RunNetworkError, RunNetworkKind, RunNetworkProvider, Subnet,
};
use bollard::models::{
    EndpointIpamConfig, EndpointSettings, HostConfig, Ipam, IpamConfig, NetworkConnectRequest,
    NetworkCreateRequest, NetworkDisconnectRequest,
};
use bollard::Docker;
use std::collections::HashMap;
use std::net::Ipv4Addr;

/// The label a run network carries: the execution it belongs to.
pub const RUN_NETWORK_EXECUTION_LABEL: &str = "aegis.ai/execution";
/// The label naming which of a run's networks it is: `steps` or `services`.
pub const RUN_NETWORK_KIND_LABEL: &str = "aegis.ai/run-network";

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
    async fn create(
        &self,
        execution_id: uuid::Uuid,
        kind: RunNetworkKind,
        subnet: Option<Subnet>,
    ) -> Result<RunNetwork, RunNetworkError> {
        let request = network_request(execution_id, kind, subnet);
        let name = request.name.clone();
        match self.docker.create_network(request).await {
            // Podman's compatible API answers a create with `"Warning": null`,
            // which the Docker API's response type cannot read. bollard reads
            // a body only once the engine has answered 2xx, so the network
            // was made all the same.
            Ok(_) | Err(bollard::errors::Error::JsonDataError { .. }) => {}
            Err(e) => return Err(RunNetworkError::Runtime(e.to_string())),
        }
        Ok(RunNetwork {
            name,
            execution_id,
            kind,
            subnet,
        })
    }

    async fn existing(
        &self,
        execution_id: uuid::Uuid,
        kind: RunNetworkKind,
    ) -> Result<Option<RunNetwork>, RunNetworkError> {
        let name = RunNetwork::name_of(kind, execution_id);
        let network = match self.docker.inspect_network(&name, None).await {
            Ok(network) => network,
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => return Ok(None),
            Err(e) => return Err(RunNetworkError::Runtime(e.to_string())),
        };
        let subnet = network
            .ipam
            .and_then(|ipam| ipam.config)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|config| config.subnet)
            .find_map(|subnet| Subnet::parse(&subnet).ok());
        Ok(Some(RunNetwork {
            name,
            execution_id,
            kind,
            subnet,
        }))
    }

    async fn destroy(&self, network: &RunNetwork) -> Result<(), RunNetworkError> {
        self.docker
            .remove_network(&network.name)
            .await
            .map_err(|e| RunNetworkError::Runtime(e.to_string()))
    }

    async fn connect(
        &self,
        network: &RunNetwork,
        container: &str,
        address: Option<Ipv4Addr>,
    ) -> Result<(), RunNetworkError> {
        let request = NetworkConnectRequest {
            container: container.to_string(),
            endpoint_config: Some(endpoint_settings(address)),
        };
        self.docker
            .connect_network(&network.name, request)
            .await
            .map_err(|e| RunNetworkError::Runtime(e.to_string()))
    }

    async fn disconnect(
        &self,
        network: &RunNetwork,
        container: &str,
    ) -> Result<(), RunNetworkError> {
        let request = NetworkDisconnectRequest {
            container: container.to_string(),
            force: Some(true),
        };
        self.docker
            .disconnect_network(&network.name, request)
            .await
            .map_err(|e| RunNetworkError::Runtime(e.to_string()))
    }
}

/// The engine's request for `kind`'s network of `execution_id`, in `subnet`
/// where one is given: internal, IPv4 only, labelled with its run. On a step
/// network the engine hands out addresses itself only in the subnet's build
/// range, to an image build's `RUN` containers (AEGIS ADR-174 D5); every
/// other container is given its address by the layer, below that range.
pub fn network_request(
    execution_id: uuid::Uuid,
    kind: RunNetworkKind,
    subnet: Option<Subnet>,
) -> NetworkCreateRequest {
    let ipam = subnet.map(|subnet| Ipam {
        config: Some(vec![IpamConfig {
            subnet: Some(subnet.to_string()),
            gateway: Some(subnet.gateway().to_string()),
            ip_range: (kind == RunNetworkKind::Steps).then(|| subnet.build_range().to_string()),
            ..Default::default()
        }]),
        ..Default::default()
    });
    NetworkCreateRequest {
        name: RunNetwork::name_of(kind, execution_id),
        driver: Some("bridge".to_string()),
        internal: Some(true),
        attachable: Some(false),
        enable_ipv6: Some(false),
        ipam,
        labels: Some(HashMap::from([
            (
                RUN_NETWORK_EXECUTION_LABEL.to_string(),
                execution_id.to_string(),
            ),
            (
                RUN_NETWORK_KIND_LABEL.to_string(),
                match kind {
                    RunNetworkKind::Steps => "steps",
                    RunNetworkKind::Services => "services",
                }
                .to_string(),
            ),
        ])),
        ..Default::default()
    }
}

/// The network layer's sidecar on a Docker-API engine (D8, Amended
/// 2026-12-19): `aegis nal-forward` in the orchestrator's own image, on the
/// run's two networks at each one's network-layer address, the run
/// directory its only mount, every capability dropped. Its one sysctl lets
/// it listen below 1024 in its own network namespace.
pub struct EngineSidecars {
    docker: Docker,
}

impl EngineSidecars {
    pub fn new(docker: Docker) -> Self {
        Self { docker }
    }

    /// The sidecar's runtime name for `execution_id`.
    pub fn name_for(execution_id: uuid::Uuid) -> String {
        format!("aegis-nal-{}", execution_id.simple())
    }
}

#[async_trait::async_trait]
impl run::SidecarRuntime for EngineSidecars {
    async fn start(
        &self,
        execution_id: uuid::Uuid,
        image: &str,
        user: &str,
        run_dir: &std::path::Path,
        steps: &RunNetwork,
        services: &RunNetwork,
    ) -> Result<String, RunNetworkError> {
        use bollard::models::{ContainerCreateBody, NetworkingConfig};
        use bollard::query_parameters::{CreateContainerOptions, StartContainerOptions};
        let refused = |what: &str, e: bollard::errors::Error| {
            RunNetworkError::Runtime(format!("the network layer's sidecar: {what}: {e}"))
        };
        let body = ContainerCreateBody {
            image: Some(image.to_string()),
            entrypoint: Some(vec![
                "/usr/local/bin/aegis-runtime".to_string(),
                "nal-forward".to_string(),
                forwarder::SIDECAR_RUN_DIR.to_string(),
            ]),
            cmd: Some(Vec::new()),
            user: Some(user.to_string()),
            labels: Some(HashMap::from([(
                RUN_NETWORK_EXECUTION_LABEL.to_string(),
                execution_id.to_string(),
            )])),
            host_config: Some(HostConfig {
                network_mode: Some(steps.name.clone()),
                binds: Some(vec![format!(
                    "{}:{}",
                    run_dir.display(),
                    forwarder::SIDECAR_RUN_DIR
                )]),
                privileged: Some(false),
                cap_drop: Some(vec!["ALL".to_string()]),
                security_opt: Some(vec!["no-new-privileges".to_string()]),
                readonly_rootfs: Some(true),
                sysctls: Some(HashMap::from([(
                    "net.ipv4.ip_unprivileged_port_start".to_string(),
                    "0".to_string(),
                )])),
                ..Default::default()
            }),
            networking_config: Some(NetworkingConfig {
                endpoints_config: Some(HashMap::from([(
                    steps.name.clone(),
                    endpoint_settings(steps.subnet.map(|s| s.nal_address())),
                )])),
            }),
            ..Default::default()
        };
        let name = Self::name_for(execution_id);
        let created = self
            .docker
            .create_container(
                Some(CreateContainerOptions {
                    name: Some(name),
                    platform: String::new(),
                }),
                body,
            )
            .await
            .map_err(|e| refused("create", e))?;
        let id = created.id;
        let connected = self
            .docker
            .connect_network(
                &services.name,
                NetworkConnectRequest {
                    container: id.clone(),
                    endpoint_config: Some(endpoint_settings(
                        services.subnet.map(|s| s.nal_address()),
                    )),
                },
            )
            .await
            .map_err(|e| refused("join the service network", e));
        let started = match connected {
            Ok(()) => self
                .docker
                .start_container(&id, None::<StartContainerOptions>)
                .await
                .map_err(|e| refused("start", e)),
            Err(e) => Err(e),
        };
        if let Err(e) = started {
            let _ = run::SidecarRuntime::remove(self, &id).await;
            return Err(e);
        }
        Ok(id)
    }

    async fn remove(&self, id: &str) -> Result<(), RunNetworkError> {
        use bollard::query_parameters::RemoveContainerOptions;
        self.docker
            .remove_container(
                id,
                Some(RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await
            .map_err(|e| RunNetworkError::Runtime(e.to_string()))
    }
}

/// A container's endpoint on a run network, at `address` where one is given.
pub fn endpoint_settings(address: Option<Ipv4Addr>) -> EndpointSettings {
    EndpointSettings {
        ipam_config: address.map(|address| EndpointIpamConfig {
            ipv4_address: Some(address.to_string()),
            ..Default::default()
        }),
        ..Default::default()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_engine_gives_addresses_on_a_step_network_only_in_its_build_range() {
        let subnet = Subnet::parse("10.89.0.16/28").unwrap();
        let ranges = |kind: RunNetworkKind| {
            network_request(uuid::Uuid::nil(), kind, Some(subnet))
                .ipam
                .and_then(|ipam| ipam.config)
                .unwrap_or_default()
                .into_iter()
                .map(|config| config.ip_range)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ranges(RunNetworkKind::Steps),
            vec![Some("10.89.0.28/30".to_string())]
        );
        assert_eq!(ranges(RunNetworkKind::Services), vec![None]);
        let request = network_request(uuid::Uuid::nil(), RunNetworkKind::Steps, Some(subnet));
        assert_eq!(
            request.name,
            RunNetwork::name_of(RunNetworkKind::Steps, uuid::Uuid::nil())
        );
        assert_eq!(request.internal, Some(true));
    }
}

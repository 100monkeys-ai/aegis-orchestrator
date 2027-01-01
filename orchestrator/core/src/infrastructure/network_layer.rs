//! Run networks on a Docker-API engine, Docker or Podman (AEGIS ADR-169 D8).

pub mod agents;
#[cfg(test)]
mod agents_tests;
pub mod dns;
pub mod events;
pub mod forwarder;
pub mod nal;
mod podman_api;
pub mod proxy_protocol;
pub mod run;
pub mod steps;
pub mod terminate;
pub mod tls;
pub mod wire;

use crate::domain::network_layer::{
    RunNetwork, RunNetworkError, RunNetworkKind, RunNetworkProvider, Subnet,
};
use crate::domain::runtime::RunEndpoint;
use crate::infrastructure::runtime::ContainerEngine;
use bollard::models::{
    ContainerCreateBody, EndpointIpamConfig, EndpointSettings, HostConfig, Ipam, IpamConfig,
    NetworkConnectRequest, NetworkCreateRequest, NetworkDisconnectRequest,
};
use bollard::Docker;
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::path::PathBuf;

/// The label a run network carries: the execution it belongs to.
pub const RUN_NETWORK_EXECUTION_LABEL: &str = "aegis.ai/execution";
/// The label naming which of a run's networks it is: `steps` or `services`.
pub const RUN_NETWORK_KIND_LABEL: &str = "aegis.ai/run-network";
/// The label naming the edge host whose daemon made a network, a container or
/// a volume. What carries it is that daemon's to remove, and no
/// orchestrator's on the same engine (AEGIS ADR-117, Update of 2026-12-30 on
/// services, item 7).
pub const EDGE_HOST_LABEL: &str = "aegis.ai/edge-host";

/// The oldest Docker a run's containers are given to, on a node and on an
/// edge host.
pub const OLDEST_DOCKER: u32 = 28;

/// [`RunNetworkProvider`] on a Docker-API engine: Docker, or Podman, which
/// makes the networks through its own API; rootful or rootless.
///
/// A run network is `--internal`: the engine gives it no gateway and no
/// NAT, so a container on it has no route off the host. The engine is asked
/// to keep no address of its own on the bridge. IPv6 is off.
pub struct EngineRunNetworkProvider {
    docker: Docker,
    podman_socket: Option<PathBuf>,
    /// What each network is labelled with beside its run and its kind.
    labels: HashMap<String, String>,
}

impl EngineRunNetworkProvider {
    pub fn new(docker: Docker) -> Self {
        Self {
            docker,
            podman_socket: None,
            labels: HashMap::new(),
        }
    }

    /// Label each network with `labels` too.
    pub fn labelled(mut self, labels: HashMap<String, String>) -> Self {
        self.labels = labels;
        self
    }

    /// Ask the engine at `socket` for a run's networks through Podman's own
    /// API first, so that a container on one asks the network layer itself
    /// for names. Docker, which has no such API, is asked through its own.
    /// Where `socket` is `None`, a Podman makes no run network.
    pub fn with_podman_api(mut self, socket: Option<PathBuf>) -> Self {
        self.podman_socket = socket;
        self
    }

    /// Whether a run network can be made on the engine: Docker from
    /// [`OLDEST_DOCKER`] on, and Podman where its socket is named. An engine
    /// whose version cannot be read is refused.
    pub async fn check_engine(&self) -> Result<(), RunNetworkError> {
        match self.check_docker().await {
            Err(RunNetworkError::PodmanApiNeeded) if self.podman_socket.is_some() => Ok(()),
            checked => checked,
        }
    }

    /// Whether a run network can be made through the Docker API: on Docker
    /// from [`OLDEST_DOCKER`] on. Podman makes one through its own API only.
    async fn check_docker(&self) -> Result<(), RunNetworkError> {
        let unread = |reason: String| RunNetworkError::EngineVersionUnread {
            reason,
            needed: OLDEST_DOCKER,
        };
        let said = self
            .docker
            .version()
            .await
            .map_err(|e| unread(e.to_string()))?;
        let said = serde_json::to_value(&said).map_err(|e| unread(e.to_string()))?;
        let found = match ContainerEngine::detect_from_version_payload(&said) {
            ContainerEngine::Podman { .. } => return Err(RunNetworkError::PodmanApiNeeded),
            ContainerEngine::Docker { version } => version,
            ContainerEngine::Unknown => return Err(unread("it names none".to_string())),
        };
        let major = found
            .split('.')
            .next()
            .and_then(|major| major.parse::<u32>().ok());
        match major {
            Some(major) if major >= OLDEST_DOCKER => Ok(()),
            Some(_) => Err(RunNetworkError::EngineTooOld {
                found,
                needed: OLDEST_DOCKER,
            }),
            None => Err(unread(format!("it says {found:?}"))),
        }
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
        let mut request = network_request(execution_id, kind, subnet);
        let labels = request.labels.get_or_insert_default();
        labels.extend(self.labels.clone());
        let name = request.name.clone();
        if let Some(socket) = &self.podman_socket {
            if podman_api::create_network(socket, &request).await? {
                return Ok(RunNetwork {
                    name,
                    execution_id,
                    kind,
                    subnet,
                });
            }
        }
        self.check_docker().await?;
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
        self.check_engine().await?;
        let name = RunNetwork::name_of(kind, execution_id);
        let network = match self.docker.inspect_network(&name, None).await {
            Ok(network) => network,
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => return Ok(None),
            Err(e) => return Err(RunNetworkError::Runtime(e.to_string())),
        };
        Ok(Some(RunNetwork {
            name,
            execution_id,
            kind,
            subnet: subnet_of(network.ipam),
        }))
    }

    /// Those of the runs on an edge host are none of an orchestrator's: that
    /// host's daemon removes them.
    async fn left(&self) -> Result<Vec<RunNetwork>, RunNetworkError> {
        let listed = self
            .docker
            .list_networks(None)
            .await
            .map_err(|e| RunNetworkError::Runtime(e.to_string()))?;
        Ok(listed
            .into_iter()
            .filter_map(|network| {
                let labels = network.labels?;
                if labels.contains_key(EDGE_HOST_LABEL) {
                    return None;
                }
                let execution_id = labels.get(RUN_NETWORK_EXECUTION_LABEL)?.parse().ok()?;
                let kind = match labels.get(RUN_NETWORK_KIND_LABEL)?.as_str() {
                    "steps" => RunNetworkKind::Steps,
                    "services" => RunNetworkKind::Services,
                    _ => return None,
                };
                Some(RunNetwork {
                    name: network.name?,
                    execution_id,
                    kind,
                    subnet: subnet_of(network.ipam),
                })
            })
            .collect())
    }

    async fn destroy(&self, network: &RunNetwork) -> Result<(), RunNetworkError> {
        match self.docker.remove_network(&network.name).await {
            Ok(_)
            | Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => Ok(()),
            Err(e) => Err(RunNetworkError::Runtime(e.to_string())),
        }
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

/// The subnet an engine says a network is in.
fn subnet_of(ipam: Option<Ipam>) -> Option<Subnet> {
    ipam.and_then(|ipam| ipam.config)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|config| config.subnet)
        .find_map(|subnet| Subnet::parse(&subnet).ok())
}

/// Docker's option for the address it keeps on a bridge. `isolated`, for an
/// internal network, is none; Docker has it from version 28.
const BRIDGE_ADDRESS_MODE: &str = "com.docker.network.bridge.gateway_mode_ipv4";

/// The engine's request for `kind`'s network of `execution_id`, in `subnet`
/// where one is given: internal, IPv4 only, no address of the engine's own on
/// the bridge, labelled with its run. The layer gives every container on it
/// its address, so the engine is told no range to give addresses from.
pub fn network_request(
    execution_id: uuid::Uuid,
    kind: RunNetworkKind,
    subnet: Option<Subnet>,
) -> NetworkCreateRequest {
    let ipam = subnet.map(|subnet| Ipam {
        config: Some(vec![IpamConfig {
            subnet: Some(subnet.to_string()),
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
        options: Some(HashMap::from([(
            BRIDGE_ADDRESS_MODE.to_string(),
            "isolated".to_string(),
        )])),
        labels: Some(HashMap::from([
            (
                RUN_NETWORK_EXECUTION_LABEL.to_string(),
                execution_id.to_string(),
            ),
            (
                RUN_NETWORK_KIND_LABEL.to_string(),
                match kind {
                    RunNetworkKind::Steps => "steps",
                    RunNetworkKind::Services | RunNetworkKind::FurtherServices(_) => "services",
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
    /// What each sidecar is labelled with beside its run.
    labels: HashMap<String, String>,
}

impl EngineSidecars {
    pub fn new(docker: Docker) -> Self {
        Self {
            docker,
            labels: HashMap::new(),
        }
    }

    /// Label each sidecar with `labels` too.
    pub fn labelled(mut self, labels: HashMap<String, String>) -> Self {
        self.labels = labels;
        self
    }

    /// The sidecar's runtime name for `execution_id`.
    pub fn name_for(execution_id: uuid::Uuid) -> String {
        format!("aegis-nal-{}", execution_id.simple())
    }
}

/// How the engine runs the network layer's container of a run: on the run's
/// steps network `network`, with only `run_dir` of the host, and with a log
/// of the size a step's may have.
fn sidecar_host_config(network: &str, run_dir: &std::path::Path) -> HostConfig {
    HostConfig {
        network_mode: Some(network.to_string()),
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
        log_config: Some(crate::infrastructure::container_step_runner::step_log_config()),
        ..Default::default()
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
        use bollard::models::NetworkingConfig;
        use bollard::query_parameters::StartContainerOptions;
        let refused = |what: &str, e: bollard::errors::Error| {
            RunNetworkError::Runtime(format!("the network layer's sidecar: {what}: {e}"))
        };
        let mut labels = self.labels.clone();
        labels.insert(
            RUN_NETWORK_EXECUTION_LABEL.to_string(),
            execution_id.to_string(),
        );
        let body = ContainerCreateBody {
            image: Some(image.to_string()),
            entrypoint: Some(vec![
                "/usr/local/bin/aegis-runtime".to_string(),
                "nal-forward".to_string(),
                forwarder::SIDECAR_RUN_DIR.to_string(),
            ]),
            cmd: Some(Vec::new()),
            user: Some(user.to_string()),
            labels: Some(labels),
            host_config: Some(sidecar_host_config(&steps.name, run_dir)),
            networking_config: Some(NetworkingConfig {
                endpoints_config: Some(HashMap::from([(
                    steps.name.clone(),
                    endpoint_settings(steps.subnet.map(|s| s.nal_address())),
                )])),
            }),
            ..Default::default()
        };
        let name = Self::name_for(execution_id);
        let id = create_contained(&self.docker, Some(name), body, None)
            .await
            .map_err(|e| {
                RunNetworkError::Runtime(format!("the network layer's sidecar: create: {e}"))
            })?;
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

/// The host configuration a run's step is created with at `endpoint`, its
/// place on its run's network (ADR-169 D8): that network alone, with the
/// network layer as its DNS server, and contained as
/// [`contained_host_config`] says.
pub fn tenant_host_config(endpoint: &RunEndpoint, run_as_user: Option<&str>) -> HostConfig {
    HostConfig {
        network_mode: Some(endpoint.network.clone()),
        dns: Some(vec![endpoint.nal_address.to_string()]),
        ..contained_host_config(run_as_user)
    }
}

/// What holds every step inside its container, on any network: not
/// privileged, no new privileges, and every capability dropped but those its
/// user needs (`step_capabilities`).
pub fn contained_host_config(run_as_user: Option<&str>) -> HostConfig {
    HostConfig {
        privileged: Some(false),
        cap_drop: Some(vec!["ALL".to_string()]),
        cap_add: Some(super::container_step_runner::step_capabilities(run_as_user)),
        security_opt: Some(vec!["no-new-privileges".to_string()]),
        ..Default::default()
    }
}

/// The capabilities no container is ever given.
const REFUSED_CAPABILITIES: [&str; 4] = ["ALL", "NET_ADMIN", "NET_RAW", "SYS_ADMIN"];

/// The setting of `host` that would let what runs in it out of its
/// container, or none (ADR-169 D8). At `endpoint` any network but its own is
/// one too, and so is its own where that is shared with the host or another
/// container. Nothing a manifest or the node's configuration says leads to
/// one, so a refusal is a fault in this program.
pub fn widened_setting(host: &HostConfig, endpoint: Option<&RunEndpoint>) -> Option<String> {
    if host.privileged == Some(true) {
        return Some("privileged mode".to_string());
    }
    let refused = |added: &&String| {
        let name = added.to_uppercase();
        let name = name.strip_prefix("CAP_").unwrap_or(&name);
        REFUSED_CAPABILITIES.contains(&name)
    };
    if let Some(added) = host.cap_add.iter().flatten().find(refused) {
        return Some(format!("the capability {added}"));
    }
    // What is not dropped stays, and Docker's default holds NET_RAW.
    let mut dropped = host.cap_drop.iter().flatten();
    if !dropped.any(|name| name.eq_ignore_ascii_case("ALL")) {
        return Some("the engine's default capabilities".to_string());
    }
    let mut options = host.security_opt.iter().flatten();
    if !options.any(|option| option == "no-new-privileges") {
        return Some("new privileges".to_string());
    }
    if host.extra_hosts.iter().flatten().next().is_some() {
        return Some("extra hosts".to_string());
    }
    let mut bound = host.port_bindings.iter().flatten();
    if bound.next().is_some() || host.publish_all_ports == Some(true) {
        return Some("published ports".to_string());
    }
    let shared = |mode: &Option<String>| {
        let mode = mode.as_deref().unwrap_or_default();
        mode == "host" || mode.starts_with("container:")
    };
    if shared(&host.pid_mode) {
        return Some("another's process list".to_string());
    }
    if shared(&host.ipc_mode) {
        return Some("another's shared memory".to_string());
    }
    let network = host.network_mode.as_deref().unwrap_or_default();
    match endpoint {
        Some(endpoint) if endpoint.network != network || shared(&host.network_mode) => {
            Some(format!("the network '{network}'"))
        }
        _ => None,
    }
}

/// Why [`create_contained`] made no container.
#[derive(Debug, thiserror::Error)]
pub enum NotCreated {
    /// Its host configuration has this setting, and the engine was not asked.
    #[error("its container would have {0}")]
    Widened(String),
    #[error(transparent)]
    Engine(#[from] bollard::errors::Error),
}

/// Ask the engine for the container `body` describes, and answer its id.
/// Refused before the engine is asked where its host configuration has a
/// [`widened_setting`] at `endpoint`, its place on its run's network.
///
/// Every container this program makes is made here, whoever it is for: a
/// step, a service, an agent, one on an edge host, and the program's own.
pub async fn create_contained(
    docker: &Docker,
    name: Option<String>,
    body: ContainerCreateBody,
    endpoint: Option<&RunEndpoint>,
) -> Result<String, NotCreated> {
    // A body that names no host configuration gets the engine's defaults.
    let defaults = HostConfig::default();
    let host = body.host_config.as_ref().unwrap_or(&defaults);
    if let Some(setting) = widened_setting(host, endpoint) {
        return Err(NotCreated::Widened(setting));
    }
    let options = name.map(|name| bollard::query_parameters::CreateContainerOptions {
        name: Some(name),
        platform: String::new(),
    });
    Ok(docker.create_container(options, body).await?.id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint() -> RunEndpoint {
        RunEndpoint {
            network: "aegis-run-test".to_string(),
            address: Ipv4Addr::new(10, 89, 0, 3),
            nal_address: Ipv4Addr::new(10, 89, 0, 2),
        }
    }

    /// The engine is asked for a contained container, and never for one that
    /// is not, or that says nothing of how it is held.
    #[tokio::test]
    async fn the_engine_is_not_asked_for_a_widened_container() {
        let endpoint = endpoint();
        // Nothing listens there, so what is asked of it is the engine's error.
        let docker =
            Docker::connect_with_http("http://127.0.0.1:1", 1, bollard::API_DEFAULT_VERSION)
                .unwrap();
        let create = |host_config: Option<HostConfig>| {
            let body = ContainerCreateBody {
                host_config,
                ..Default::default()
            };
            create_contained(&docker, None, body, Some(&endpoint))
        };

        let asked = create(Some(tenant_host_config(&endpoint, None))).await;
        assert!(matches!(asked, Err(NotCreated::Engine(_))), "{asked:?}");

        let mut privileged = tenant_host_config(&endpoint, None);
        privileged.privileged = Some(true);
        for host in [Some(privileged), None] {
            let refused = create(host).await;
            assert!(
                matches!(refused, Err(NotCreated::Widened(_))),
                "{refused:?}"
            );
        }
    }

    /// Whoever creates a container does it through [`create_contained`], so
    /// none is made whose host configuration was not read. A new place that
    /// asks the engine itself is named here.
    #[test]
    fn only_one_place_asks_an_engine_for_a_container() {
        let core = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut read = 0;
        let mut found = Vec::new();
        for source in [core.join("src"), core.join("../../cli/src")] {
            for file in walkdir::WalkDir::new(source) {
                let file = file.expect("a source file").into_path();
                let shown = file.display().to_string();
                if !shown.ends_with(".rs") || shown.ends_with("tests.rs") {
                    continue;
                }
                read += 1;
                let text = std::fs::read_to_string(&file).expect("read a source file");
                // A file's own tests stand at its end.
                let code = text.split("\nmod tests {").next().unwrap_or_default();
                for (at, _) in code.match_indices(".create_container(") {
                    let line = code[..at].matches('\n').count() + 1;
                    found.push(format!("{shown}:{line}"));
                }
            }
        }
        assert!(read > 500, "only {read} source files were read");
        assert!(
            matches!(&found[..], [one] if one.contains("infrastructure/network_layer.rs:")),
            "{found:#?}"
        );
    }

    /// A run's network is its own: one that is the host's, or another
    /// container's, is refused also where the endpoint names it.
    #[test]
    fn an_endpoint_on_a_shared_network_is_refused() {
        for network in ["host", "container:c1"] {
            let endpoint = RunEndpoint {
                network: network.to_string(),
                ..endpoint()
            };
            let host = tenant_host_config(&endpoint, None);
            let said = widened_setting(&host, Some(&endpoint)).unwrap_or_default();
            assert!(said.contains(network), "{network}: {said:?}");
        }
    }

    /// ADR-169 D8: a run's container may not be created with any of these,
    /// whoever asked for it, and the refusal names the setting.
    #[test]
    fn a_widened_container_is_refused_and_the_setting_is_named() {
        let endpoint = endpoint();
        let host = tenant_host_config(&endpoint, None);
        assert_eq!(widened_setting(&host, Some(&endpoint)), None);

        type Widen = fn(&mut HostConfig);
        let cases: [(Widen, &str); 14] = [
            (|h| h.cap_drop = None, "default capabilities"),
            (|h| h.cap_drop = one("NET_RAW"), "default capabilities"),
            (|h| h.privileged = Some(true), "privileged"),
            (|h| h.cap_add = one("NET_ADMIN"), "NET_ADMIN"),
            (|h| h.cap_add = one("cap_net_raw"), "cap_net_raw"),
            (|h| h.cap_add = one("ALL"), "ALL"),
            (|h| h.security_opt = None, "new privileges"),
            (|h| h.extra_hosts = one("h:host-gateway"), "extra hosts"),
            (|h| h.publish_all_ports = Some(true), "published ports"),
            (|h| h.port_bindings = port_80(), "published ports"),
            (|h| h.pid_mode = Some("host".into()), "process"),
            (|h| h.ipc_mode = Some("container:c1".into()), "memory"),
            (|h| h.network_mode = Some("host".into()), "'host'"),
            (|h| h.network_mode = None, "network"),
        ];
        for (widen, named) in cases {
            let mut host = tenant_host_config(&endpoint, None);
            widen(&mut host);
            let said = widened_setting(&host, Some(&endpoint)).unwrap_or_default();
            assert!(said.contains(named), "{named}: {said:?}");
        }
    }

    fn one(text: &str) -> Option<Vec<String>> {
        Some(vec![text.to_string()])
    }

    fn port_80() -> Option<HashMap<String, Option<Vec<bollard::models::PortBinding>>>> {
        Some(HashMap::from([("80/tcp".to_string(), None)]))
    }

    /// The network layer's container keeps what holds it in, and its log has
    /// the size a step's has.
    #[test]
    fn the_log_of_a_runs_network_layer_has_a_size_it_may_not_pass() {
        let host = sidecar_host_config("run-net", std::path::Path::new("/run/aegis/1"));
        assert_eq!(host.network_mode.as_deref(), Some("run-net"));
        assert_eq!(
            host.binds,
            Some(vec![format!("/run/aegis/1:{}", forwarder::SIDECAR_RUN_DIR)])
        );
        assert_eq!(host.privileged, Some(false));
        assert_eq!(host.cap_drop, Some(vec!["ALL".to_string()]));
        assert_eq!(
            host.security_opt,
            Some(vec!["no-new-privileges".to_string()])
        );
        assert_eq!(host.readonly_rootfs, Some(true));
        assert!(host.sysctls.is_some());
        assert_eq!(
            host.log_config,
            Some(crate::infrastructure::container_step_runner::step_log_config())
        );
    }

    #[test]
    fn a_run_network_is_internal_and_leaves_the_engine_no_range_to_give_addresses_from() {
        let subnet = Subnet::parse("10.89.0.16/28").unwrap();
        for kind in [RunNetworkKind::Steps, RunNetworkKind::Services] {
            let config = network_request(uuid::Uuid::nil(), kind, Some(subnet))
                .ipam
                .and_then(|ipam| ipam.config)
                .unwrap_or_default();
            assert_eq!(config.len(), 1);
            assert_eq!(config[0].subnet.as_deref(), Some("10.89.0.16/28"));
            assert_eq!(config[0].ip_range, None);
        }
        let request = network_request(uuid::Uuid::nil(), RunNetworkKind::Steps, Some(subnet));
        assert_eq!(
            request.name,
            RunNetwork::name_of(RunNetworkKind::Steps, uuid::Uuid::nil())
        );
        assert_eq!(request.internal, Some(true));
    }

    /// ADR-169 D8: an internal bridge has no gateway. The engine is asked to
    /// keep no address of its own on a run network's bridge.
    #[test]
    fn a_run_network_asks_the_engine_for_no_address_of_its_own_on_the_bridge() {
        let subnet = Subnet::parse("10.89.0.16/28").unwrap();
        for kind in [
            RunNetworkKind::Steps,
            RunNetworkKind::Services,
            RunNetworkKind::FurtherServices(2),
        ] {
            for subnet in [Some(subnet), None] {
                let request = network_request(uuid::Uuid::nil(), kind, subnet);
                let options = request.options.unwrap_or_default();
                assert_eq!(
                    options
                        .get("com.docker.network.bridge.gateway_mode_ipv4")
                        .map(String::as_str),
                    Some("isolated"),
                    "{kind:?}, subnet {subnet:?}"
                );
                let config = request.ipam.and_then(|ipam| ipam.config);
                for config in config.unwrap_or_default() {
                    assert_eq!(config.gateway, None, "{kind:?}");
                }
            }
        }
    }
}

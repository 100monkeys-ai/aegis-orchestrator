//! AEGIS ADR-169 D8: on Docker and on Podman, a container on its run's
//! network has no way off the host of its own. It cannot reach a public
//! address, resolve a public name or fetch a public URL directly; the
//! orchestrator's network layer is the only way out.
//!
//! Each runtime's test runs where that runtime is present. CI sets
//! `AEGIS_TEST_DOCKER` and `AEGIS_TEST_PODMAN` (with the rootless socket in
//! `AEGIS_TEST_PODMAN_SOCKET`), so there a missing engine fails the test
//! instead of skipping it.

use aegis_orchestrator_core::domain::network_layer::{
    RunNetwork, RunNetworkKind, RunNetworkProvider,
};
use aegis_orchestrator_core::infrastructure::network_layer::{
    tenant_host_config, EngineRunNetworkProvider,
};
use bollard::Docker;
use std::process::Command;

/// A mirrored image with sh, curl and getent, pinned by digest.
const PROBE_IMAGE: &str = "ghcr.io/100monkeys-ai/mirror/public.ecr.aws/docker/library/buildpack-deps:bookworm-curl@sha256:47829a8a72a39ce95fd43d0676572a3e6b7488caa2d6cadae9fe90b0ff77e755";

/// Prints a marker for each way out that worked, then PROBE_DONE. The three
/// are tried at once: where there is no way out, each waits to its own limit.
const PROBE: &str = "\
{ if curl -sS --max-time 5 -o /dev/null https://1.1.1.1; then echo REACHED_ADDRESS; fi; } & \
{ if getent hosts example.com >/dev/null 2>&1; then echo RESOLVED_NAME; fi; } & \
{ if curl -sS --max-time 5 -o /dev/null https://example.com; then echo REACHED_NAME; fi; } & \
wait; echo PROBE_DONE";

enum Runtime {
    Docker,
    Podman,
}

impl Runtime {
    fn cli(&self) -> &'static str {
        match self {
            Runtime::Docker => "docker",
            Runtime::Podman => "podman",
        }
    }

    /// The engine's API, or None where the runtime is absent and not required.
    fn engine(&self, test: &str) -> Option<Docker> {
        let (required, connected) = match self {
            Runtime::Docker => (
                std::env::var_os("AEGIS_TEST_DOCKER").is_some(),
                Docker::connect_with_local_defaults().map_err(|e| e.to_string()),
            ),
            Runtime::Podman => {
                let required = std::env::var_os("AEGIS_TEST_PODMAN").is_some();
                let connected = match std::env::var("AEGIS_TEST_PODMAN_SOCKET") {
                    Ok(path) => Docker::connect_with_unix(&path, 120, bollard::API_DEFAULT_VERSION)
                        .map_err(|e| e.to_string()),
                    Err(_) => Err("AEGIS_TEST_PODMAN_SOCKET is not set".to_string()),
                };
                (required, connected)
            }
        };
        match connected {
            Ok(engine) => Some(engine),
            Err(e) if required => panic!("{test}: {} is required and unreachable: {e}", self.cli()),
            Err(e) => {
                eprintln!("{test}: skipped, no {} engine: {e}", self.cli());
                None
            }
        }
    }
}

/// Run the probe in a container on `network`, as a tenant container is run.
fn probe(runtime: &Runtime, network: &RunNetwork) -> String {
    let host = tenant_host_config(network);
    let mut args: Vec<String> = vec!["run".into(), "--rm".into()];
    args.push(format!(
        "--network={}",
        host.network_mode.clone().unwrap_or_default()
    ));
    for cap in host.cap_drop.clone().unwrap_or_default() {
        args.push(format!("--cap-drop={cap}"));
    }
    for opt in host.security_opt.clone().unwrap_or_default() {
        args.push(format!("--security-opt={opt}"));
    }
    args.push(PROBE_IMAGE.into());
    args.extend(["sh".into(), "-c".into(), PROBE.into()]);
    let out = Command::new(runtime.cli())
        .args(&args)
        .output()
        .unwrap_or_else(|e| panic!("{} run: {e}", runtime.cli()));
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        stdout.contains("PROBE_DONE"),
        "the probe container did not run on {}: status {:?}, stderr {}",
        runtime.cli(),
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    stdout
}

async fn a_run_container_has_no_way_out(runtime: Runtime, test: &str) {
    let Some(engine) = runtime.engine(test) else {
        return;
    };
    let provider = EngineRunNetworkProvider::new(engine);
    let execution = uuid::Uuid::new_v4();
    let network = provider
        .create(execution, RunNetworkKind::Steps, None)
        .await
        .unwrap_or_else(|e| panic!("{test}: the run network was not created: {e}"));
    assert_eq!(network.name, RunNetwork::name_for(execution));
    let stdout = probe(&runtime, &network);
    provider.destroy(&network).await.ok();
    for marker in ["REACHED_ADDRESS", "RESOLVED_NAME", "REACHED_NAME"] {
        assert!(
            !stdout.contains(marker),
            "{test}: a container on its run's network found a way out on {} ({marker}): {stdout}",
            runtime.cli()
        );
    }
}

#[tokio::test]
async fn on_docker_a_run_container_cannot_reach_the_internet_directly() {
    a_run_container_has_no_way_out(
        Runtime::Docker,
        "on_docker_a_run_container_cannot_reach_the_internet_directly",
    )
    .await;
}

#[tokio::test]
async fn on_rootless_podman_a_run_container_cannot_reach_the_internet_directly() {
    a_run_container_has_no_way_out(
        Runtime::Podman,
        "on_rootless_podman_a_run_container_cannot_reach_the_internet_directly",
    )
    .await;
}

/// D7: a run's container asks the network layer for names. Podman's own name
/// server on the network would ask in its place, from an address of its own.
#[tokio::test]
async fn on_rootless_podman_a_run_network_has_no_name_server_of_podmans_own() {
    let test = "on_rootless_podman_a_run_network_has_no_name_server_of_podmans_own";
    let Some(engine) = Runtime::Podman.engine(test) else {
        return;
    };
    // Podman 3 has no `isolate` for a network and refuses the request. Our
    // nodes run 4.9; the runner's own Podman may still be 3.4.
    let version = engine
        .version()
        .await
        .unwrap()
        .version
        .unwrap_or_else(|| panic!("{test}: the engine names no version"));
    let major: u32 = version
        .split('.')
        .next()
        .and_then(|major| major.parse().ok())
        .unwrap_or_else(|| panic!("{test}: the engine's version {version}"));
    if major < 4 {
        eprintln!("{test}: skipped, Podman {version} is older than 4");
        return;
    }
    let socket = std::env::var("AEGIS_TEST_PODMAN_SOCKET").unwrap();
    // The API is called on the socket's path, as the daemon strips the scheme.
    let path = socket.strip_prefix("unix://").unwrap_or(&socket);
    let provider = EngineRunNetworkProvider::new(engine).with_podman_api(Some(path.into()));
    let network = provider
        .create(uuid::Uuid::new_v4(), RunNetworkKind::Steps, None)
        .await
        .unwrap_or_else(|e| panic!("{test}: the run network was not created: {e}"));
    let out = Command::new("podman")
        .args(["network", "inspect", &network.name])
        .output()
        .unwrap();
    provider.destroy(&network).await.ok();
    let said: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(said[0]["dns_enabled"], false, "{said}");
    assert_eq!(said[0]["internal"], true, "{said}");
}

/// D8: a tenant container is on its run's network alone, never the host's,
/// not privileged, with every capability dropped and no new privileges.
#[test]
fn a_tenant_container_has_no_host_network_and_no_privileged_escape() {
    let network = RunNetwork {
        name: RunNetwork::name_for(uuid::Uuid::nil()),
        execution_id: uuid::Uuid::nil(),
        kind: RunNetworkKind::Steps,
        subnet: None,
    };
    let host = tenant_host_config(&network);
    assert_eq!(host.network_mode.as_deref(), Some(network.name.as_str()));
    assert_ne!(host.privileged, Some(true));
    assert_eq!(host.cap_drop, Some(vec!["ALL".to_string()]));
    assert!(host
        .cap_add
        .clone()
        .unwrap_or_default()
        .iter()
        .all(|c| c != "NET_ADMIN" && c != "NET_RAW" && c != "SYS_ADMIN"));
    assert!(host
        .security_opt
        .clone()
        .unwrap_or_default()
        .iter()
        .any(|o| o == "no-new-privileges"));
    assert!(host.extra_hosts.clone().unwrap_or_default().is_empty());
    assert!(host.port_bindings.clone().unwrap_or_default().is_empty());
    assert_eq!(host.pid_mode, None);
    assert_eq!(host.ipc_mode, None);
}

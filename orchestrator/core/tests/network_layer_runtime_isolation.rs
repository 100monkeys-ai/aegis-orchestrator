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
    RunNetwork, RunNetworkKind, RunNetworkProvider, Subnet,
};
use aegis_orchestrator_core::domain::runtime::RunEndpoint;
use aegis_orchestrator_core::infrastructure::network_layer::{
    tenant_host_config, widened_setting, EngineRunNetworkProvider,
};
use bollard::Docker;
use std::process::Command;

#[path = "../src/infrastructure/test_podman.rs"]
mod test_podman;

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

    /// The provider of a run's networks, built as a node builds it: on Podman
    /// with the socket of Podman's own API. None where the runtime is absent,
    /// or a Podman older than 4, and not required.
    async fn provider(&self, test: &str) -> Option<EngineRunNetworkProvider> {
        let engine = self.engine(test)?;
        let Runtime::Podman = self else {
            return Some(EngineRunNetworkProvider::new(engine));
        };
        // Podman 3 has no `isolate` for a network and refuses the request.
        let version = engine.version().await.unwrap().version;
        if !test_podman::podman_4(test, version) {
            return None;
        }
        let socket = std::env::var("AEGIS_TEST_PODMAN_SOCKET").unwrap();
        // The API is called on the socket's path, as the daemon strips the scheme.
        let path = socket.strip_prefix("unix://").unwrap_or(&socket);
        Some(EngineRunNetworkProvider::new(engine).with_podman_api(Some(path.into())))
    }
}

/// A place on `network`. The probe is handed neither of its addresses.
fn endpoint_on(network: &RunNetwork) -> RunEndpoint {
    RunEndpoint {
        network: network.name.clone(),
        address: std::net::Ipv4Addr::new(10, 89, 0, 3),
        nal_address: std::net::Ipv4Addr::new(10, 89, 0, 2),
    }
}

/// Run `script`, which ends by printing PROBE_DONE, in a container on
/// `network`, as a tenant container is run.
fn probe(runtime: &Runtime, network: &RunNetwork, script: &str) -> String {
    let host = tenant_host_config(&endpoint_on(network), None);
    let mut args: Vec<String> = vec!["run".into(), "--rm".into()];
    args.push(format!(
        "--network={}",
        host.network_mode.clone().unwrap_or_default()
    ));
    for cap in host.cap_drop.clone().unwrap_or_default() {
        args.push(format!("--cap-drop={cap}"));
    }
    for cap in host.cap_add.clone().unwrap_or_default() {
        args.push(format!("--cap-add={cap}"));
    }
    for opt in host.security_opt.clone().unwrap_or_default() {
        args.push(format!("--security-opt={opt}"));
    }
    args.push(PROBE_IMAGE.into());
    args.extend(["sh".into(), "-c".into(), script.into()]);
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
    let Some(provider) = runtime.provider(test).await else {
        return;
    };
    let execution = uuid::Uuid::new_v4();
    let network = provider
        .create(execution, RunNetworkKind::Steps, None)
        .await
        .unwrap_or_else(|e| panic!("{test}: the run network was not created: {e}"));
    assert_eq!(network.name, RunNetwork::name_for(execution));
    let stdout = probe(&runtime, &network, PROBE);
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

/// D8: an internal bridge has no gateway. Nothing answers at the first host of
/// a run network's subnet.
#[tokio::test]
async fn on_docker_a_run_network_has_no_address_of_the_engines_own() {
    let test = "on_docker_a_run_network_has_no_address_of_the_engines_own";
    let Some(provider) = Runtime::Docker.provider(test).await else {
        return;
    };
    let listener = std::net::TcpListener::bind(("0.0.0.0", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let subnet = Subnet::parse("10.213.77.0/28").unwrap();
    let network = provider
        .create(uuid::Uuid::new_v4(), RunNetworkKind::Steps, Some(subnet))
        .await
        .unwrap_or_else(|e| panic!("{test}: the run network was not created: {e}"));
    let script = format!(
        "if timeout 5 bash -c '</dev/tcp/{}/{port}' 2>/dev/null; then echo REACHED_BRIDGE; fi; \
         echo PROBE_DONE",
        subnet.gateway()
    );
    let stdout = probe(&Runtime::Docker, &network, &script);
    provider.destroy(&network).await.ok();
    assert!(!stdout.contains("REACHED_BRIDGE"), "{test}: {stdout}");
}

/// D7: a run's container asks the network layer for names. Podman's own name
/// server on the network would ask in its place, from an address of its own.
#[tokio::test]
async fn on_rootless_podman_a_run_network_has_no_name_server_of_podmans_own() {
    let test = "on_rootless_podman_a_run_network_has_no_name_server_of_podmans_own";
    let Some(provider) = Runtime::Podman.provider(test).await else {
        return;
    };
    let subnet = Subnet::parse("10.213.77.16/28").unwrap();
    let network = provider
        .create(uuid::Uuid::new_v4(), RunNetworkKind::Steps, Some(subnet))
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
    // D8: an internal bridge has no gateway.
    assert!(said[0]["subnets"][0]["gateway"].is_null(), "{said}");
}

/// Serves `SERVED` over HTTP on port 8000, one connection after another.
const SERVE: &str = r#"
my $s = IO::Socket::INET->new(Listen => 5, LocalPort => 8000, ReuseAddr => 1) or die;
while (my $c = $s->accept) {
    my $line = <$c>;
    print $c "HTTP/1.0 200 OK\r\nContent-Length: 6\r\n\r\nSERVED";
    close $c;
}"#;

/// What `args` prints, and whether it ended well.
fn run_cli(runtime: &Runtime, args: &[&str]) -> (bool, String) {
    let out = Command::new(runtime.cli())
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("{} {args:?}: {e}", runtime.cli()));
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text.trim().to_string())
}

/// On a real engine, a container on the first of `places`, each a run and one
/// of its networks, has a port that no container on another of them can open.
/// One on the same network can, which shows that the port was open and the
/// probe works.
async fn only_its_own_network_opens_a_port(
    runtime: Runtime,
    test: &str,
    places: &[(uuid::Uuid, RunNetworkKind)],
) {
    let Some(provider) = runtime.provider(test).await else {
        return;
    };
    let mut networks = Vec::new();
    for (execution, kind) in places {
        networks.push(
            provider
                .create(*execution, *kind, None)
                .await
                .unwrap_or_else(|e| panic!("{test}: a run network was not created: {e}")),
        );
    }
    let server = format!("aegis-test-{}", uuid::Uuid::new_v4().simple());
    let (started, said) = run_cli(
        &runtime,
        &[
            "run",
            "-d",
            "--rm",
            "--name",
            &server,
            &format!("--network={}", networks[0].name),
            "--cap-drop=ALL",
            PROBE_IMAGE,
            "perl",
            "-MIO::Socket::INET",
            "-e",
            SERVE,
        ],
    );
    let (_, address) = run_cli(
        &runtime,
        &[
            "inspect",
            "-f",
            "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}",
            &server,
        ],
    );
    let url = format!("http://{address}:8000/");
    let fetch = |network: &RunNetwork| {
        run_cli(
            &runtime,
            &[
                "run",
                "--rm",
                &format!("--network={}", network.name),
                "--cap-drop=ALL",
                PROBE_IMAGE,
                "curl",
                "-sS",
                "--noproxy",
                "*",
                "--max-time",
                "15",
                "--retry",
                "10",
                "--retry-delay",
                "1",
                "--retry-connrefused",
                &url,
            ],
        )
    };
    let beside = fetch(&networks[0]);
    let apart: Vec<_> = networks[1..]
        .iter()
        .map(|network| (&network.name, fetch(network)))
        .collect();
    run_cli(&runtime, &["rm", "-f", &server]);
    for network in &networks {
        provider.destroy(network).await.ok();
    }
    assert!(started, "{test}: the server did not start: {said}");
    assert!(
        beside.0 && beside.1.contains("SERVED"),
        "{test}: the server was not reached on its own network: {}",
        beside.1
    );
    for (network, (reached, said)) in apart {
        assert!(
            !reached && !said.contains("SERVED"),
            "{test}: a container on {network} opened the port on {}: {said}",
            runtime.cli()
        );
    }
}

/// ADR-169, Update of 2026-12-23, "services separated" (zaru ITEM-1858): a
/// service shares no network with another of its run.
async fn a_service_cannot_open_anothers_port(runtime: Runtime, test: &str) {
    let run = uuid::Uuid::new_v4();
    let places = [
        (run, RunNetworkKind::Services),
        (run, RunNetworkKind::FurtherServices(2)),
    ];
    only_its_own_network_opens_a_port(runtime, test, &places).await;
}

/// ADR-169 D1: of two runs that are up at once, neither network of the one
/// carries a container of the other, and a run's step shares no network with
/// its service.
async fn a_run_cannot_reach_another(runtime: Runtime, test: &str) {
    let (run, other) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let places = [
        (run, RunNetworkKind::Steps),
        (run, RunNetworkKind::Services),
        (other, RunNetworkKind::Steps),
        (other, RunNetworkKind::Services),
    ];
    only_its_own_network_opens_a_port(runtime, test, &places).await;
}

#[tokio::test]
async fn on_docker_two_runs_up_at_once_cannot_reach_each_other() {
    a_run_cannot_reach_another(
        Runtime::Docker,
        "on_docker_two_runs_up_at_once_cannot_reach_each_other",
    )
    .await;
}

#[tokio::test]
async fn on_rootless_podman_two_runs_up_at_once_cannot_reach_each_other() {
    a_run_cannot_reach_another(
        Runtime::Podman,
        "on_rootless_podman_two_runs_up_at_once_cannot_reach_each_other",
    )
    .await;
}

#[tokio::test]
async fn on_docker_a_service_cannot_open_another_services_port() {
    a_service_cannot_open_anothers_port(
        Runtime::Docker,
        "on_docker_a_service_cannot_open_another_services_port",
    )
    .await;
}

#[tokio::test]
async fn on_rootless_podman_a_service_cannot_open_another_services_port() {
    a_service_cannot_open_anothers_port(
        Runtime::Podman,
        "on_rootless_podman_a_service_cannot_open_another_services_port",
    )
    .await;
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
    let endpoint = endpoint_on(&network);
    let host = tenant_host_config(&endpoint, None);
    assert_eq!(widened_setting(&host, Some(&endpoint)), None);
    assert_eq!(host.network_mode.as_deref(), Some(network.name.as_str()));
    assert_eq!(host.dns, Some(vec!["10.89.0.2".to_string()]));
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

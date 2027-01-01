//! The one call a run network needs of Podman's own API (AEGIS ADR-169 D7).
//!
//! A container asks its run's network layer for names. On a network made
//! through its Docker-compatible API, Podman gives a container a name server
//! of Podman's own instead and passes the question on from an address of the
//! engine's, so the network layer cannot tell which container asks. Only
//! Podman's own API makes a network without that name server.

use crate::domain::network_layer::RunNetworkError;
use bollard::models::NetworkCreateRequest;
use std::path::Path;

/// Podman's own route. Podman 5 serves the API of version 4 too.
#[cfg(unix)]
const CREATE_NETWORK: &str = "/v4.0.0/libpod/networks/create";

/// How long the engine has to answer, as for every other call to it.
#[cfg(unix)]
const ANSWER_WITHIN: std::time::Duration = std::time::Duration::from_secs(120);

/// Make the network of `request` on the Podman that listens on `socket`,
/// without a name server of Podman's own. `false`: this engine has no such
/// API, so it is not Podman, and nothing was made.
#[cfg(unix)]
pub(super) async fn create_network(
    socket: &Path,
    request: &NetworkCreateRequest,
) -> Result<bool, RunNetworkError> {
    let body = podman_request(request).to_string();
    let (status, answer) = tokio::time::timeout(ANSWER_WITHIN, post(socket, body))
        .await
        .map_err(|_| {
            RunNetworkError::Runtime(format!(
                "no answer to the network's create within {} s",
                ANSWER_WITHIN.as_secs()
            ))
        })?
        .map_err(|e| RunNetworkError::Runtime(e.to_string()))?;
    if status == hyper::StatusCode::NOT_FOUND {
        return Ok(false);
    }
    if status.is_success() {
        return Ok(true);
    }
    // Podman says why in `message`.
    let said = serde_json::from_slice::<serde_json::Value>(&answer)
        .ok()
        .and_then(|answer| Some(answer.get("message")?.as_str()?.to_string()))
        .unwrap_or_else(|| String::from_utf8_lossy(&answer).into_owned());
    Err(RunNetworkError::Runtime(format!("{status}: {said}")))
}

/// Podman's own API is reached over its Unix socket only.
#[cfg(not(unix))]
pub(super) async fn create_network(
    _socket: &Path,
    _request: &NetworkCreateRequest,
) -> Result<bool, RunNetworkError> {
    Ok(false)
}

/// `request` as Podman's own API reads it, its name server off. A subnet
/// named without a gateway leaves the bridge with no address.
#[cfg(unix)]
fn podman_request(request: &NetworkCreateRequest) -> serde_json::Value {
    let subnets: Vec<serde_json::Value> = request
        .ipam
        .iter()
        .flat_map(|ipam| ipam.config.iter().flatten())
        .map(|config| serde_json::json!({ "subnet": config.subnet }))
        .collect();
    serde_json::json!({
        "name": request.name,
        "driver": request.driver,
        "internal": request.internal,
        "ipv6_enabled": request.enable_ipv6,
        "dns_enabled": false,
        "subnets": subnets,
        "labels": request.labels,
        // The Docker-compatible API sets it on every bridge network: no
        // traffic between this network and another.
        "options": { "isolate": "true" },
    })
}

#[cfg(unix)]
async fn post(
    socket: &Path,
    body: String,
) -> Result<(hyper::StatusCode, bytes::Bytes), Box<dyn std::error::Error + Send + Sync>> {
    use http_body_util::{BodyExt, Full};
    use hyper::header::{CONTENT_TYPE, HOST};

    let stream = tokio::net::UnixStream::connect(socket).await?;
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream)).await?;
    // It ends by itself once `sender` is gone.
    tokio::spawn(connection);
    let request = hyper::Request::post(CREATE_NETWORK)
        .header(HOST, "podman")
        .header(CONTENT_TYPE, "application/json")
        .body(Full::new(bytes::Bytes::from(body)))?;
    let response = sender.send_request(request).await?;
    let status = response.status();
    let answer = response.into_body().collect().await?.to_bytes();
    Ok((status, answer))
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::EngineRunNetworkProvider;
    use crate::domain::network_layer::{RunNetworkKind, RunNetworkProvider, Subnet};
    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use hyper::body::Incoming;
    use hyper::service::service_fn;
    use hyper::{Request, Response};
    use hyper_util::rt::TokioIo;
    use serde_json::Value;
    use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

    const EXECUTION: uuid::Uuid = uuid::Uuid::from_u128(7);

    struct Engine {
        provider: EngineRunNetworkProvider,
        asked: UnboundedReceiver<(String, Value)>,
        _socket: tempfile::TempDir,
    }

    /// What an engine that is not Podman answers Podman's own routes with.
    const NOT_PODMAN: (u16, &str) = (404, r#"{"message":"page not found"}"#);

    /// What Podman says its version is.
    const PODMAN: &str = r#"{"Components":[{"Name":"Podman Engine","Version":"4.9.3"}]}"#;

    /// An engine that answers its own API's routes with `own`, and those of
    /// the Docker API as Docker 28 does.
    fn engine(own: (u16, &'static str)) -> Engine {
        engine_saying(own, (200, r#"{"Version":"28.1.1"}"#))
    }

    /// The same, which answers what its version is with `version`. What it was
    /// asked leaves that question out.
    fn engine_saying(own: (u16, &'static str), version: (u16, &'static str)) -> Engine {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("engine.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let (asks, asked) = unbounded_channel();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let asks = asks.clone();
                let service = service_fn(move |request: Request<Incoming>| {
                    let asks = asks.clone();
                    async move {
                        let path = request.uri().path().to_string();
                        let body = request.into_body().collect().await?.to_bytes();
                        let asks_version = path.ends_with("/version");
                        let (status, answer) = if asks_version {
                            version
                        } else if path.contains("/libpod/") {
                            own
                        } else {
                            (201, r#"{"Id":"made","Warning":""}"#)
                        };
                        if !asks_version {
                            let body = serde_json::from_slice(&body).unwrap_or_default();
                            let _ = asks.send((path, body));
                        }
                        let mut response = Response::new(Full::new(Bytes::from(answer)));
                        *response.status_mut() = status.try_into().unwrap();
                        Ok::<_, hyper::Error>(response)
                    }
                });
                tokio::spawn(
                    hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service),
                );
            }
        });
        let docker = bollard::Docker::connect_with_unix(
            socket.to_str().unwrap(),
            5,
            bollard::API_DEFAULT_VERSION,
        )
        .unwrap();
        Engine {
            provider: EngineRunNetworkProvider::new(docker).with_podman_api(Some(socket)),
            asked,
            _socket: dir,
        }
    }

    fn subnet() -> Option<Subnet> {
        Some(Subnet::parse("172.30.0.0/28").unwrap())
    }

    #[tokio::test]
    async fn on_podman_a_run_network_has_no_name_server_of_podmans_own() {
        let mut podman = engine((200, "{}"));
        let network = podman
            .provider
            .create(EXECUTION, RunNetworkKind::Steps, subnet())
            .await
            .unwrap();

        let (path, asked) = podman.asked.recv().await.unwrap();
        assert_eq!(path, "/v4.0.0/libpod/networks/create");
        assert_eq!(asked["dns_enabled"], false);
        assert_eq!(asked["name"], network.name);
        assert_eq!(asked["driver"], "bridge");
        assert_eq!(asked["internal"], true);
        assert_eq!(asked["ipv6_enabled"], false);
        assert_eq!(asked["options"]["isolate"], "true");
        assert_eq!(
            asked["subnets"],
            serde_json::json!([{ "subnet": "172.30.0.0/28" }]),
            "the bridge is given no address"
        );
        assert_eq!(
            asked["labels"][super::super::RUN_NETWORK_EXECUTION_LABEL],
            EXECUTION.to_string()
        );
        assert_eq!(
            asked["labels"][super::super::RUN_NETWORK_KIND_LABEL],
            "steps"
        );
        assert!(podman.asked.try_recv().is_err(), "it was made twice");
    }

    #[tokio::test]
    async fn an_engine_without_podmans_api_is_asked_as_docker() {
        let mut docker = engine(NOT_PODMAN);
        docker
            .provider
            .create(EXECUTION, RunNetworkKind::Steps, subnet())
            .await
            .unwrap();

        assert!(docker.asked.recv().await.unwrap().0.contains("/libpod/"));
        let (path, asked) = docker.asked.recv().await.unwrap();
        assert!(path.ends_with("/networks/create"), "{path}");
        assert_eq!(asked["Internal"], true);
        assert_eq!(
            asked["Options"]["com.docker.network.bridge.gateway_mode_ipv4"],
            "isolated"
        );
    }

    /// ADR-169 R1: on Docker a run network is made from version 28 on, and an
    /// engine whose version cannot be read makes none. The refusal names the
    /// version needed.
    #[tokio::test]
    async fn a_docker_that_is_older_or_says_no_version_makes_no_run_network() {
        for (version, named) in [
            ((200, r#"{"Version":"27.5.1"}"#), "Docker 27.5.1"),
            ((200, r#"{"Version":"dev"}"#), "\"dev\""),
            ((200, "{}"), "names none"),
            (
                (500, r#"{"message":"no version today"}"#),
                "no version today",
            ),
        ] {
            for kind in [RunNetworkKind::Steps, RunNetworkKind::Services] {
                let mut docker = engine_saying(NOT_PODMAN, version);
                let refused = docker
                    .provider
                    .create(EXECUTION, kind, subnet())
                    .await
                    .unwrap_err()
                    .to_string();

                assert!(refused.contains(named), "{refused}");
                assert!(refused.contains("Docker 28 or later"), "{refused}");
                assert!(docker.asked.recv().await.unwrap().0.contains("/libpod/"));
                assert!(docker.asked.try_recv().is_err(), "a network was asked for");
            }
        }
    }

    #[tokio::test]
    async fn an_older_docker_takes_up_no_run_network_it_still_holds() {
        let docker = engine_saying(NOT_PODMAN, (200, r#"{"Version":"24.0.7"}"#));
        let refused = docker
            .provider
            .existing(EXECUTION, RunNetworkKind::Steps)
            .await
            .unwrap_err()
            .to_string();

        assert!(refused.contains("Docker 28 or later"), "{refused}");
    }

    /// Podman numbers its releases apart from Docker's, and its own API makes
    /// the network without a version being read.
    #[tokio::test]
    async fn podman_is_not_held_to_dockers_version() {
        let podman = engine_saying((200, "{}"), (200, PODMAN));
        podman.provider.check_engine().await.unwrap();
        for version in [(200, PODMAN), (500, "{}")] {
            engine_saying((200, "{}"), version)
                .provider
                .create(EXECUTION, RunNetworkKind::Steps, subnet())
                .await
                .unwrap();
        }
    }

    /// ADR-169 R1: Podman makes a run network through its own API only.
    #[tokio::test]
    async fn podman_makes_no_run_network_through_the_docker_api() {
        // The node names no socket.
        let mut unnamed = engine_saying((200, "{}"), (200, PODMAN));
        unnamed.provider.podman_socket = None;
        for refused in [
            unnamed.provider.check_engine().await.unwrap_err(),
            unnamed
                .provider
                .existing(EXECUTION, RunNetworkKind::Steps)
                .await
                .unwrap_err(),
            unnamed
                .provider
                .create(EXECUTION, RunNetworkKind::Steps, subnet())
                .await
                .unwrap_err(),
        ] {
            let refused = refused.to_string();
            assert!(
                refused.contains("spec.runtime.container_socket_path"),
                "{refused}"
            );
        }
        assert!(unnamed.asked.try_recv().is_err(), "a network was asked for");

        // The Podman at the socket has no such API.
        let mut older = engine_saying(NOT_PODMAN, (200, PODMAN));
        let refused = older
            .provider
            .create(EXECUTION, RunNetworkKind::Steps, subnet())
            .await
            .unwrap_err()
            .to_string();
        assert!(refused.contains("Podman 4 or later"), "{refused}");
        assert!(older.asked.recv().await.unwrap().0.contains("/libpod/"));
        assert!(older.asked.try_recv().is_err(), "a network was asked for");
    }

    #[tokio::test]
    async fn a_network_podman_refuses_is_refused_with_its_reason() {
        let mut podman = engine((500, r#"{"message":"subnet is already used"}"#));
        let refused = podman
            .provider
            .create(EXECUTION, RunNetworkKind::Steps, subnet())
            .await
            .unwrap_err();

        assert!(
            refused.to_string().contains("subnet is already used"),
            "{refused}"
        );
        podman.asked.recv().await.unwrap();
        assert!(
            podman.asked.try_recv().is_err(),
            "it was asked for again as Docker's"
        );
    }
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The edge daemon as a runner of its tenant's isolated runs (ADR-117, Update
//! of 2026-12-23; DEC-117 clauses 10 and 11; zaru ITEM-907): its engine, the
//! orders it takes, and the streams it opens to the orchestrator.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use aegis_orchestrator_core::infrastructure::aegis_edge_run_proto as wire;
use aegis_orchestrator_core::infrastructure::edge::edge_runs::{
    FromEdge, ToEdge, RECONNECT_WITHIN,
};
use aegis_orchestrator_core::infrastructure::edge::run_host::RunHost;
use aegis_orchestrator_core::infrastructure::edge::runs_on_host::{
    RunKeeper, RunStream, RunStreamDialer,
};
use aegis_orchestrator_core::infrastructure::edge::runs_orders::{
    ticket_to_sign, EdgeRunOrder, OrderReader,
};
use aegis_orchestrator_core::infrastructure::edge::runs_wire::Outbound;
use aegis_orchestrator_core::infrastructure::runtime::connect_container_runtime;
use anyhow::Context;
use chrono::Utc;
use ed25519_dalek::Signer;
use futures::StreamExt;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tracing::{info, warn};
use wire::edge_run_network_client::EdgeRunNetworkClient;

use crate::commands::edge::{grpc, pinned_keys};

/// Where the runs' directories are, under the edge's state directory. Short:
/// a Unix socket's path holds 107 bytes, and each run's name takes 32.
const RUNS_DIR: &str = "nets";

/// How long the orchestrator has to accept a run's stream.
const ACCEPTS_WITHIN: Duration = Duration::from_secs(15);

/// The messages of a run that wait for its stream.
const MESSAGES: usize = 64;

/// This host's runs.
#[derive(Clone)]
pub struct EdgeRunner {
    keeper: Arc<RunKeeper>,
    orders: Arc<OrderReader>,
    state_dir: PathBuf,
}

impl std::fmt::Debug for EdgeRunner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EdgeRunner").finish_non_exhaustive()
    }
}

impl EdgeRunner {
    /// Run containers on the rootless engine at `socket`, for the orchestrator at
    /// `controller_endpoint`. `node_id` is this edge's own, which whatever is
    /// made here is labelled with. What an earlier daemon left is removed
    /// before this answers, so before any order is taken.
    pub async fn start(
        socket: &str,
        state_dir: &Path,
        controller_endpoint: &str,
        node_id: &str,
    ) -> anyhow::Result<Self> {
        let docker = connect_container_runtime(Some(socket)).context("the container engine")?;
        let image = crate::daemon::run_networks::default_sidecar_image();
        let api = socket.strip_prefix("unix://").unwrap_or(socket).into();
        let host = RunHost::new(docker, state_dir.join(RUNS_DIR), image, Some(api))
            .await
            .context("this host's runs")?;
        let host = Arc::new(host.of_host(node_id));
        let removed = host.remove_left_runs().await;
        info!(removed, "edge daemon: this host is ready for isolated runs");
        // The first run waits for this pull if it comes before its end.
        let pulling = host.clone();
        tokio::spawn(async move {
            if let Err(e) = pulling.have_sidecar_image().await {
                warn!(error = %e, "edge daemon: the image of the runs' network sidecar is not here yet");
            }
        });
        let dialer = Arc::new(ControllerDialer {
            controller_endpoint: controller_endpoint.to_string(),
            state_dir: state_dir.to_path_buf(),
        });
        Ok(Self {
            keeper: Arc::new(RunKeeper::new(Arc::new(host), dialer, RECONNECT_WITHIN)),
            orders: Arc::new(OrderReader::in_dir(state_dir, Utc::now().timestamp())),
            state_dir: state_dir.to_path_buf(),
        })
    }

    /// Do what the order in `args` says, or answer in a sentence why not.
    /// `node_id` is this edge's own.
    pub async fn obey(&self, node_id: &str, args: &serde_json::Value) -> Result<(), String> {
        self.take(node_id, args, false).await
    }

    /// [`Self::obey`] on a host that drains: it still stops a container,
    /// removes a service network and ends a run, and takes nothing new.
    pub async fn obey_draining(
        &self,
        node_id: &str,
        args: &serde_json::Value,
    ) -> Result<(), String> {
        self.take(node_id, args, true).await
    }

    async fn take(
        &self,
        node_id: &str,
        args: &serde_json::Value,
        draining: bool,
    ) -> Result<(), String> {
        let pinned = pinned_keys::held(&self.state_dir)
            .map_err(|e| format!("this host cannot read its orchestrator's keys: {e:#}"))?;
        let order = self.orders.read(pinned.as_deref(), node_id, args)?;
        let ends = matches!(
            order,
            EdgeRunOrder::Stop { .. } | EdgeRunOrder::Close { .. } | EdgeRunOrder::Leave { .. }
        );
        if draining && !ends {
            return Err("this host is draining and takes nothing new".to_string());
        }
        match order {
            EdgeRunOrder::Open { order, ticket } => self.keeper.open(&order, ticket).await,
            EdgeRunOrder::Files { part } => self.keeper.take_files(part).await,
            EdgeRunOrder::Run { order } => self.keeper.run(*order),
            EdgeRunOrder::Stop { step } => {
                self.keeper.stop(step);
                Ok(())
            }
            EdgeRunOrder::Close { run } => {
                self.keeper.close(run);
                Ok(())
            }
            EdgeRunOrder::Join { order } => self.keeper.join(&order).await,
            EdgeRunOrder::Leave { run, service } => self.keeper.leave(run, service).await,
        }
    }
}

/// Opens a run's stream at the controller this edge is enrolled with.
struct ControllerDialer {
    controller_endpoint: String,
    state_dir: PathBuf,
}

#[async_trait::async_trait]
impl RunStreamDialer for ControllerDialer {
    async fn dial(&self, ticket: &str) -> Result<RunStream, String> {
        tokio::time::timeout(ACCEPTS_WITHIN, self.open(ticket))
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("no answer within {ACCEPTS_WITHIN:?}")))
            .map_err(|e| format!("{e:#}"))
    }
}

impl ControllerDialer {
    async fn open(&self, ticket: &str) -> anyhow::Result<RunStream> {
        // Read each time: the node's key may have been rotated.
        let key = grpc::load_signing_key(&self.state_dir)?;
        let hello = wire::FromEdge {
            message: Some(wire::from_edge::Message::Hello(wire::Hello {
                ticket: ticket.to_string(),
                signature: key.sign(&ticket_to_sign(ticket)).to_bytes().to_vec(),
            })),
        };
        let channel = grpc::connect_controller_watched(&self.controller_endpoint).await?;
        let (out, waiting) = mpsc::channel::<FromEdge>(MESSAGES);
        let messages = ReceiverStream::new(waiting).map(wire::FromEdge::from);
        let outbound = Outbound(futures::stream::iter([hello]).chain(messages).boxed());
        let mut inbound = EdgeRunNetworkClient::new(channel)
            .carry(tonic::Request::new(outbound))
            .await
            .context("open the run's stream")?
            .into_inner();
        let first = inbound.message().await.context("open the run's stream")?;
        let first = first.and_then(|message| message.message);
        if !matches!(first, Some(wire::to_edge::Message::Accepted(_))) {
            anyhow::bail!("the orchestrator did not accept the run's stream");
        }
        let inbound = inbound.map(|message| match message {
            Ok(message) => ToEdge::try_from(message),
            Err(status) => Err(status.to_string()),
        });
        Ok(RunStream {
            out,
            inbound: inbound.boxed(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aegis_orchestrator_core::domain::edge_run::{
        ContainerEnd, ContainerOrder, RunFiles, RunOrder, ServiceNetworkOrder,
    };
    use aegis_orchestrator_core::domain::node_config::SealConfig;
    use aegis_orchestrator_core::infrastructure::edge::run_host::OpenRun;
    use aegis_orchestrator_core::infrastructure::edge::runs_on_host::HostEngine;
    use aegis_orchestrator_core::infrastructure::edge::runs_orders::{
        order_args, USED_ORDERS_FILE,
    };
    use aegis_orchestrator_core::infrastructure::seal::signature::SecurityTokenIssuer;
    use futures::future::BoxFuture;
    use parking_lot::Mutex;
    use uuid::Uuid;

    /// A test key, used by no deployment.
    const TEST_RSA_PRIVATE_PEM: &str =
        include_str!("../../../orchestrator/core/tests/fixtures/seal-test-rsa.pem");

    /// Counts the stops it is told; the test asks for nothing else.
    #[derive(Clone, Default)]
    struct Stops(Arc<Mutex<Vec<Uuid>>>);

    #[async_trait::async_trait]
    impl HostEngine for Stops {
        async fn open(&self, _: &RunOrder) -> Result<OpenRun, String> {
            unimplemented!("no run is opened")
        }
        async fn take_files(&self, _: RunFiles) -> Result<(), String> {
            unimplemented!("no run is here to have files")
        }
        fn accept(&self, _: ContainerOrder) -> Result<BoxFuture<'static, ContainerEnd>, String> {
            unimplemented!("no container is run")
        }
        fn stop(&self, step: Uuid) {
            self.0.lock().push(step);
        }
        async fn close(&self, _: Uuid) -> Result<(), String> {
            unimplemented!("no run is closed")
        }
        async fn join(&self, _: &ServiceNetworkOrder) -> Result<(), String> {
            unimplemented!("no run is here to have services")
        }
        async fn leave(&self, _: Uuid, _: u32) -> Result<(), String> {
            unimplemented!("no run is here to have services")
        }
    }

    struct NoStream;

    #[async_trait::async_trait]
    impl RunStreamDialer for NoStream {
        async fn dial(&self, _: &str) -> Result<RunStream, String> {
            unimplemented!("no run is opened")
        }
    }

    /// An ordinary command may run on a host that was given no keys. A run's
    /// order never does.
    #[tokio::test]
    async fn a_host_without_its_orchestrators_keys_obeys_no_order() {
        let issuer = SecurityTokenIssuer::new(
            TEST_RSA_PRIVATE_PEM,
            "https://c.example",
            &SealConfig::default(),
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(USED_ORDERS_FILE), r#"{"ended":0,"ids":{}}"#).unwrap();
        let stops = Stops::default();
        let engine = Arc::new(stops.clone());
        let runner = EdgeRunner {
            keeper: Arc::new(RunKeeper::new(engine, Arc::new(NoStream), RECONNECT_WITHIN)),
            orders: Arc::new(OrderReader::in_dir(dir.path(), Utc::now().timestamp())),
            state_dir: dir.path().to_path_buf(),
        };
        let step = Uuid::new_v4();
        let args = order_args(&issuer, "edge-1", EdgeRunOrder::Stop { step })
            .await
            .unwrap();
        assert!(runner.obey("edge-1", &args).await.is_err());
        assert!(stops.0.lock().is_empty());

        let mut keys = issuer.jwks();
        keys["iss"] = serde_json::json!("https://c.example");
        pinned_keys::pin(dir.path(), &keys.to_string()).unwrap();
        assert_eq!(runner.obey("edge-1", &args).await, Ok(()));
        assert!(runner.obey("edge-1", &args).await.is_err());
        assert_eq!(*stops.0.lock(), [step]);

        // Files are for a run that is here, and there is none.
        let part = RunFiles {
            run: Uuid::new_v4(),
            tree: "a".repeat(64),
            first: true,
            last: true,
            files: Vec::new(),
        };
        let args = order_args(&issuer, "edge-1", EdgeRunOrder::Files { part })
            .await
            .unwrap();
        let refused = runner.obey("edge-1", &args).await.unwrap_err();
        assert!(refused.contains("has no run"), "{refused}");

        // A host that drains ends what it has and takes nothing new.
        let args = order_args(&issuer, "edge-1", EdgeRunOrder::Stop { step })
            .await
            .unwrap();
        assert_eq!(runner.obey_draining("edge-1", &args).await, Ok(()));
        assert_eq!(*stops.0.lock(), [step, step]);
        let args = order_args(&issuer, "edge-1", open_order(Uuid::new_v4()))
            .await
            .unwrap();
        let refused = runner.obey_draining("edge-1", &args).await.unwrap_err();
        assert!(refused.contains("draining"), "{refused}");
    }

    fn open_order(run: Uuid) -> EdgeRunOrder {
        let order = serde_json::json!({
            "run": run, "steps": "10.90.0.0/28", "services": "10.90.0.16/28",
        });
        EdgeRunOrder::Open {
            order: serde_json::from_value(order).expect("an order"),
            ticket: "the ticket".to_string(),
        }
    }

    /// Answers one request as a rootless Podman does that has every image,
    /// and says which it was.
    async fn podman_answers(mut conn: tokio::net::UnixStream) -> std::io::Result<String> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(conn.read_u8().await?);
        }
        let head = String::from_utf8_lossy(&head).to_lowercase();
        let length = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .and_then(|length| length.trim().parse().ok())
            .unwrap_or(0);
        conn.read_exact(&mut vec![0u8; length]).await?;
        let asked = head.lines().next().unwrap_or_default().to_string();
        let body = if asked.contains("/info") {
            r#"{"SecurityOptions":["name=rootless"]}"#
        } else if asked.contains("/version") {
            r#"{"Version":"5.4.0","Components":[{"Name":"Podman Engine","Version":"5.4.0"}]}"#
        } else if asked.contains("/containers/create") {
            r#"{"Id":"c","Warnings":[]}"#
        } else if asked.starts_with("get ") && asked.contains("/json") {
            "[]"
        } else {
            "{}"
        };
        let answer = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        );
        conn.write_all(answer.as_bytes()).await?;
        Ok(asked)
    }

    /// What starts here is what the daemon starts: it asks the engine at the
    /// socket it is given, and makes a run's networks through Podman's own
    /// API there.
    #[tokio::test]
    async fn a_runner_starts_on_the_engine_at_its_socket() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("engine");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let asked: Arc<Mutex<Vec<String>>> = Arc::default();
        let heard = asked.clone();
        tokio::spawn(async move {
            while let Ok((conn, _)) = listener.accept().await {
                let heard = heard.clone();
                tokio::spawn(async move {
                    if let Ok(line) = podman_answers(conn).await {
                        heard.lock().push(line);
                    }
                });
            }
        });
        let state = dir.path().join("edge");
        std::fs::create_dir(&state).unwrap();
        std::fs::write(state.join(USED_ORDERS_FILE), r#"{"ended":0,"ids":{}}"#).unwrap();
        let issuer = SecurityTokenIssuer::new(
            TEST_RSA_PRIVATE_PEM,
            "https://c.example",
            &SealConfig::default(),
        )
        .unwrap();
        let mut keys = issuer.jwks();
        keys["iss"] = serde_json::json!("https://c.example");
        pinned_keys::pin(&state, &keys.to_string()).unwrap();
        let runner = EdgeRunner::start(
            socket.to_str().unwrap(),
            &state,
            "https://controller.example.test",
            "edge-1",
        )
        .await
        .expect("the host is a runner");

        let run = Uuid::new_v4();
        let control = state
            .join(RUNS_DIR)
            .join(run.simple().to_string())
            .join("control");
        let sidecar = tokio::spawn(async move {
            loop {
                if let Ok(stream) = tokio::net::UnixStream::connect(&control).await {
                    return stream;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        let args = order_args(&issuer, "edge-1", open_order(run))
            .await
            .unwrap();
        assert_eq!(runner.obey("edge-1", &args).await, Ok(()));
        let _sidecar = sidecar.await.unwrap();
        let asked = asked.lock().clone();
        let networks = asked
            .iter()
            .filter(|line| line.contains("/libpod/networks/create"))
            .count();
        assert_eq!(networks, 2, "{asked:#?}");
    }
}

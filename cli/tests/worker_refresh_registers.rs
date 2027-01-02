// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A worker registers again after each token refresh (zaru ITEM-1849).
//!
//! Attesting leaves a node's place in routing as it was (AEGIS ADR-059,
//! Update of 2026-12-23), so a worker the health sweep took out of routing
//! comes back only by registering. It refreshes its token by attesting again,
//! and must register then too, or a pause of a minute would keep it out of
//! work until it is restarted.
//!
//! Its heartbeat tells the controller how many runs it has and how busy its
//! server's CPUs are.

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use parking_lot::Mutex;
use prost::Message;
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tokio_stream::Stream;
use tonic::transport::Server;
use tonic::{Request, Response, Status, Streaming};
use uuid::Uuid;

use aegis_orchestrator::daemon::worker_lifecycle::WorkerLifecycle;
use aegis_orchestrator_core::domain::cluster::NodeId;
use aegis_orchestrator_core::infrastructure::aegis_cluster_proto as proto;
use aegis_orchestrator_core::infrastructure::cluster::NodeClusterClient;
use proto::node_cluster_service_server::{NodeClusterService, NodeClusterServiceServer};

/// A controller that admits the worker, refuses its second registration, and
/// records each call.
#[derive(Clone, Default)]
struct Controller {
    calls: Arc<Mutex<Vec<&'static str>>>,
    heartbeats: Arc<Mutex<Vec<proto::NodeHeartbeatInner>>>,
    /// What each next heartbeat is answered with, the last one first.
    orders: Arc<Mutex<Vec<bool>>>,
}

impl Controller {
    fn called(&self, call: &'static str) -> usize {
        let mut calls = self.calls.lock();
        calls.push(call);
        calls.iter().filter(|c| **c == call).count()
    }

    fn count(&self, call: &str) -> usize {
        self.calls.lock().iter().filter(|c| **c == call).count()
    }
}

/// A node token that expires in an hour; the worker only decodes it.
fn token(node_id: &str) -> String {
    let now = chrono::Utc::now().timestamp();
    let claims = serde_json::json!({
        "sub": node_id,
        "role": "worker",
        "cap_hash": "",
        "iat": now,
        "exp": now + 3600,
    });
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
    format!("e30.{encoded}.c2ln")
}

#[async_trait]
impl NodeClusterService for Controller {
    async fn attest_node(
        &self,
        _r: Request<proto::AttestNodeRequest>,
    ) -> Result<Response<proto::AttestNodeResponse>, Status> {
        Ok(Response::new(proto::AttestNodeResponse {
            challenge_nonce: vec![7; 32],
            challenge_id: Uuid::new_v4().to_string(),
        }))
    }
    async fn challenge_node(
        &self,
        r: Request<proto::ChallengeNodeRequest>,
    ) -> Result<Response<proto::ChallengeNodeResponse>, Status> {
        self.called("attest");
        Ok(Response::new(proto::ChallengeNodeResponse {
            node_security_token: token(&r.into_inner().node_id),
            expires_at: None,
        }))
    }
    async fn register_node(
        &self,
        _r: Request<proto::RegisterNodeRequest>,
    ) -> Result<Response<proto::RegisterNodeResponse>, Status> {
        if self.called("register") == 2 {
            return Err(Status::unavailable("the registry is down"));
        }
        Ok(Response::new(proto::RegisterNodeResponse {
            accepted: true,
            cluster_id: Uuid::new_v4().to_string(),
            message: String::new(),
        }))
    }
    async fn heartbeat(
        &self,
        r: Request<proto::NodeHeartbeatRequest>,
    ) -> Result<Response<proto::NodeHeartbeatResponse>, Status> {
        let envelope = r.into_inner().envelope.expect("a sealed heartbeat");
        let inner = proto::NodeHeartbeatInner::decode(&envelope.payload[..]).expect("a heartbeat");
        self.heartbeats.lock().push(inner);
        let drain = self.orders.lock().pop();
        Ok(Response::new(proto::NodeHeartbeatResponse {
            pending_commands: drain
                .map(|drain| proto::NodeCommand {
                    command: Some(proto::node_command::Command::Drain(proto::DrainCommand {
                        drain,
                    })),
                })
                .into_iter()
                .collect(),
        }))
    }
    async fn deregister_node(
        &self,
        _r: Request<proto::DeregisterNodeRequest>,
    ) -> Result<Response<proto::DeregisterNodeResponse>, Status> {
        Err(Status::unimplemented("deregister_node"))
    }
    async fn route_execution(
        &self,
        _r: Request<proto::RouteExecutionRequest>,
    ) -> Result<Response<proto::RouteExecutionResponse>, Status> {
        Err(Status::unimplemented("route_execution"))
    }
    async fn forward_execution(
        &self,
        _r: Request<proto::ForwardExecutionRequest>,
    ) -> Result<Response<proto::ForwardExecutionResponse>, Status> {
        Err(Status::unimplemented("forward_execution"))
    }
    async fn sync_config(
        &self,
        _r: Request<proto::SyncConfigRequest>,
    ) -> Result<Response<proto::SyncConfigResponse>, Status> {
        Err(Status::unimplemented("sync_config"))
    }
    async fn push_config(
        &self,
        _r: Request<proto::PushConfigRequest>,
    ) -> Result<Response<proto::PushConfigResponse>, Status> {
        Err(Status::unimplemented("push_config"))
    }
    async fn list_peers(
        &self,
        _r: Request<proto::ListPeersRequest>,
    ) -> Result<Response<proto::ListPeersResponse>, Status> {
        Err(Status::unimplemented("list_peers"))
    }
    type ConnectEdgeStream = Pin<Box<dyn Stream<Item = Result<proto::EdgeCommand, Status>> + Send>>;
    async fn connect_edge(
        &self,
        _r: Request<Streaming<proto::EdgeEvent>>,
    ) -> Result<Response<Self::ConnectEdgeStream>, Status> {
        Err(Status::unimplemented("connect_edge"))
    }
    async fn rotate_edge_key(
        &self,
        _r: Request<proto::RotateEdgeKeyRequest>,
    ) -> Result<Response<proto::RotateEdgeKeyResponse>, Status> {
        Err(Status::unimplemented("rotate_edge_key"))
    }
    async fn issue_enrollment_token(
        &self,
        _r: Request<proto::IssueEnrollmentTokenRequest>,
    ) -> Result<Response<proto::IssueEnrollmentTokenResponse>, Status> {
        Err(Status::unimplemented("issue_enrollment_token"))
    }

    async fn probe(
        &self,
        _r: Request<proto::ProbeRequest>,
    ) -> Result<Response<proto::ProbeResponse>, Status> {
        Err(Status::unimplemented("probe"))
    }

    async fn fence(
        &self,
        _r: Request<proto::FenceRequest>,
    ) -> Result<Response<proto::FenceResponse>, Status> {
        Err(Status::unimplemented("fence"))
    }

    async fn cancel_execution(
        &self,
        _r: Request<proto::CancelExecutionRequest>,
    ) -> Result<Response<proto::CancelExecutionResponse>, Status> {
        Err(Status::unimplemented("cancel_execution"))
    }

    type StreamClusterEventsStream =
        Pin<Box<dyn Stream<Item = Result<proto::ClusterEventEnvelope, Status>> + Send>>;

    async fn stream_cluster_events(
        &self,
        _r: Request<proto::StreamClusterEventsRequest>,
    ) -> Result<Response<Self::StreamClusterEventsStream>, Status> {
        Err(Status::unimplemented("stream_cluster_events"))
    }
    async fn invoke_edge_tool(
        &self,
        _r: Request<proto::InvokeEdgeToolRequest>,
    ) -> Result<Response<proto::InvokeEdgeToolResponse>, Status> {
        Err(Status::unimplemented("invoke_edge_tool"))
    }
    async fn cancel_fleet_command(
        &self,
        _r: Request<proto::CancelFleetCommandRequest>,
    ) -> Result<Response<proto::CancelFleetCommandResponse>, Status> {
        Err(Status::unimplemented("cancel_fleet_command"))
    }
}

/// AEGIS ADR-152, Update `node-drain-2027-01-01`, O4: the worker obeys each
/// order and says so in its next heartbeat.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_obeys_a_drain_and_its_end_and_reports_itself_so() {
    let controller = Controller::default();
    *controller.orders.lock() = vec![false, true];
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
    let address = listener.local_addr().expect("its address");
    tokio::spawn(
        Server::builder()
            .add_service(NodeClusterServiceServer::new(controller.clone()))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    let key = Arc::new(ed25519_dalek::SigningKey::from_bytes(&[5; 32]));
    let node_id = NodeId(Uuid::new_v4());
    let (orders, mut ordered) = tokio::sync::watch::channel(false);
    let worker = WorkerLifecycle::new(
        NodeClusterClient::new(format!("http://{address}"), key.clone(), node_id),
        node_id,
        proto::NodeRole::Worker as i32,
        proto::NodeCapabilities::default(),
        "127.0.0.1:50057".to_string(),
        Duration::from_millis(20),
        Duration::ZERO,
        key,
        "admission-token".to_string(),
        Arc::new(|| 1),
    )
    .obeys_drains(Arc::new(orders));
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let running = tokio::spawn(worker.run(stopped));
    tokio::time::timeout(Duration::from_secs(10), async {
        ordered.wait_for(|drain| *drain).await.expect("the drain");
        ordered.wait_for(|drain| !*drain).await.expect("its end");
        while controller.heartbeats.lock().len() < 4 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the worker obeys");
    stop.send(true).expect("the worker is running");
    running.await.expect("no panic").expect("a clean stop");

    let told: Vec<_> = controller.heartbeats.lock()[..3]
        .iter()
        .map(|beat| beat.status())
        .collect();
    use proto::NodeStatus::{Active, Draining};
    assert_eq!(told, [Active, Draining, Active]);
}

/// The token is due for a refresh on every heartbeat, because its margin is
/// longer than its life. The worker registers after it attests again, and
/// again after a registration that failed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_registers_again_after_it_refreshes_its_token() {
    let controller = Controller::default();
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
    let address = listener.local_addr().expect("its address");
    tokio::spawn(
        Server::builder()
            .add_service(NodeClusterServiceServer::new(controller.clone()))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );

    let key = Arc::new(ed25519_dalek::SigningKey::from_bytes(&[5; 32]));
    let node_id = NodeId(Uuid::new_v4());
    let worker = WorkerLifecycle::new(
        NodeClusterClient::new(format!("http://{address}"), key.clone(), node_id),
        node_id,
        proto::NodeRole::Worker as i32,
        proto::NodeCapabilities::default(),
        "127.0.0.1:50057".to_string(),
        Duration::from_millis(20),
        Duration::from_secs(7200),
        key,
        "admission-token".to_string(),
        Arc::new(|| 3),
    );
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let running = tokio::spawn(worker.run(stopped));

    let registered_again = tokio::time::timeout(Duration::from_secs(10), async {
        while controller.count("register") < 3 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    stop.send(true).expect("the worker is running");
    running.await.expect("no panic").expect("a clean stop");

    assert!(
        controller.count("attest") >= 2,
        "the worker did not refresh its token"
    );
    assert!(
        registered_again.is_ok(),
        "the worker attested again and did not register: {:?}",
        controller.calls.lock()
    );
    let heartbeats = controller.heartbeats.lock();
    assert!(!heartbeats.is_empty(), "the worker sent no heartbeat");
    for heartbeat in heartbeats.iter() {
        assert_eq!(heartbeat.active_executions, 3, "its runs");
        #[cfg(target_os = "linux")]
        assert!(
            (0.0..=100.0).contains(&heartbeat.cpu_utilization_percent),
            "its server's CPU: {}",
            heartbeat.cpu_utilization_percent
        );
    }
}

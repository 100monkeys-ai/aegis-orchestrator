// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! ADR-117 SEV-3-A — in-process tonic round-trip for the ConnectEdge bidi
//! stream.
//!
//! Strategy: stand up the orchestrator-side `ConnectEdgeService` behind a
//! tonic server bound to a loopback TCP port, connect a tonic `Channel` to
//! that port, and drive Hello → InvokeTool → CommandResult through the real
//! wire format. The server stub implements only the `connect_edge` RPC; all
//! other methods on `NodeClusterService` return `Status::unimplemented`.
//!
//! The previous edge-mode integration test (`edge_mode.rs`) drives the
//! ConnectEdgeService directly without ever touching tonic. This file
//! complements it by asserting that the proto encoding round-trips cleanly
//! — catches regressions in canonical envelope payloads, stream framing,
//! and the `EdgeConnectionRegistry` semantics that are invisible to the
//! in-memory composition test.

mod carbon_forge_support;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use prost_types::Struct;
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio_stream::wrappers::TcpListenerStream;
use tokio_stream::Stream;
use tonic::transport::Server;
use tonic::{Request, Response, Status, Streaming};
use uuid::Uuid;

use aegis_orchestrator_core::application::cluster::NodeTokenIssuer;
use aegis_orchestrator_core::application::edge::connect_edge::ConnectEdgeService;
use aegis_orchestrator_core::domain::cluster::NodePeerStatus;
use aegis_orchestrator_core::domain::edge::{
    EdgeCapabilities, EdgeConnectionState, EdgeDaemon, EdgeDaemonRepository,
};
use aegis_orchestrator_core::domain::shared_kernel::{NodeId, TenantId};
use aegis_orchestrator_core::infrastructure::aegis_cluster_proto::{
    edge_command::Command as OutCmd,
    edge_event::Event as InEv,
    node_cluster_service_client::NodeClusterServiceClient,
    node_cluster_service_server::{NodeClusterService, NodeClusterServiceServer},
    AttestNodeRequest, AttestNodeResponse, ChallengeNodeRequest, ChallengeNodeResponse,
    DeregisterNodeRequest, DeregisterNodeResponse, EdgeCapabilities as ProtoEdgeCapabilities,
    EdgeCommand, EdgeEvent, EdgeResult, ForwardExecutionRequest, HelloEvent, InvokeToolCommand,
    IssueEnrollmentTokenRequest, IssueEnrollmentTokenResponse, ListPeersRequest, ListPeersResponse,
    NodeCapabilities as ProtoNodeCapabilities, NodeHeartbeatRequest, NodeHeartbeatResponse,
    NodeRole as ProtoNodeRole, PushConfigRequest, PushConfigResponse, RegisterNodeRequest,
    RegisterNodeResponse, RotateEdgeKeyRequest, RotateEdgeKeyResponse, RouteExecutionRequest,
    RouteExecutionResponse, SealEnvelope, SealNodeEnvelope, SyncConfigRequest, SyncConfigResponse,
};
use aegis_orchestrator_core::infrastructure::cluster::node_envelope::{seal, NodeEnvelopeVerifier};
use aegis_orchestrator_core::infrastructure::edge::EdgeConnectionRegistry;

/// In-memory `EdgeDaemonRepository` test double for the in-process tonic
/// round-trip suite; mutations fake persistence behind a `Mutex<HashMap>`.
#[derive(Default)]
struct StubEdgeRepo {
    edges: Mutex<HashMap<NodeId, EdgeDaemon>>,
}

#[async_trait]
impl EdgeDaemonRepository for StubEdgeRepo {
    async fn update_public_key(
        &self,
        _: &aegis_orchestrator_core::domain::shared_kernel::NodeId,
        _: &[u8],
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn upsert(&self, edge: &EdgeDaemon) -> anyhow::Result<()> {
        self.edges.lock().await.insert(edge.node_id, edge.clone());
        Ok(())
    }
    async fn get(&self, node_id: &NodeId) -> anyhow::Result<Option<EdgeDaemon>> {
        Ok(self.edges.lock().await.get(node_id).cloned())
    }
    async fn list_by_tenant(&self, tenant_id: &TenantId) -> anyhow::Result<Vec<EdgeDaemon>> {
        Ok(self
            .edges
            .lock()
            .await
            .values()
            .filter(|e| &e.tenant_id == tenant_id)
            .cloned()
            .collect())
    }
    async fn list_all(&self) -> anyhow::Result<Vec<EdgeDaemon>> {
        Ok(self.edges.lock().await.values().cloned().collect())
    }
    async fn update_status(&self, node_id: &NodeId, status: NodePeerStatus) -> anyhow::Result<()> {
        if let Some(e) = self.edges.lock().await.get_mut(node_id) {
            e.status = status;
        }
        Ok(())
    }
    async fn record_heartbeat(&self, node_id: &NodeId) -> anyhow::Result<()> {
        if let Some(e) = self.edges.lock().await.get_mut(node_id) {
            e.status = NodePeerStatus::Active;
        }
        Ok(())
    }
    async fn update_tags(&self, node_id: &NodeId, tags: &[String]) -> anyhow::Result<()> {
        if let Some(e) = self.edges.lock().await.get_mut(node_id) {
            e.capabilities.tags = tags.to_vec();
        }
        Ok(())
    }
    async fn update_display_name(
        &self,
        node_id: &NodeId,
        display_name: &str,
    ) -> anyhow::Result<()> {
        if let Some(e) = self.edges.lock().await.get_mut(node_id) {
            e.display_name = display_name.to_string();
        }
        Ok(())
    }
    async fn update_capabilities(
        &self,
        node_id: &NodeId,
        capabilities: &EdgeCapabilities,
    ) -> anyhow::Result<()> {
        if let Some(e) = self.edges.lock().await.get_mut(node_id) {
            e.capabilities = capabilities.clone();
        }
        Ok(())
    }
    async fn delete(&self, node_id: &NodeId) -> anyhow::Result<()> {
        self.edges.lock().await.remove(node_id);
        Ok(())
    }
}

/// Minimal `NodeClusterService` impl: only `connect_edge` is wired; every
/// other RPC returns `Status::unimplemented`. Sufficient for round-trip
/// coverage of the edge mode bidi surface — accidental coupling to other
/// RPCs in tests will surface as an `unimplemented` status.
struct EdgeOnlyClusterService {
    connect_edge: Arc<ConnectEdgeService>,
}

#[async_trait]
impl NodeClusterService for EdgeOnlyClusterService {
    async fn attest_node(
        &self,
        _r: Request<AttestNodeRequest>,
    ) -> Result<Response<AttestNodeResponse>, Status> {
        Err(Status::unimplemented("attest_node"))
    }
    async fn challenge_node(
        &self,
        _r: Request<ChallengeNodeRequest>,
    ) -> Result<Response<ChallengeNodeResponse>, Status> {
        Err(Status::unimplemented("challenge_node"))
    }
    async fn register_node(
        &self,
        _r: Request<RegisterNodeRequest>,
    ) -> Result<Response<RegisterNodeResponse>, Status> {
        Err(Status::unimplemented("register_node"))
    }
    async fn heartbeat(
        &self,
        _r: Request<NodeHeartbeatRequest>,
    ) -> Result<Response<NodeHeartbeatResponse>, Status> {
        Err(Status::unimplemented("heartbeat"))
    }
    async fn deregister_node(
        &self,
        _r: Request<DeregisterNodeRequest>,
    ) -> Result<Response<DeregisterNodeResponse>, Status> {
        Err(Status::unimplemented("deregister_node"))
    }
    async fn route_execution(
        &self,
        _r: Request<RouteExecutionRequest>,
    ) -> Result<Response<RouteExecutionResponse>, Status> {
        Err(Status::unimplemented("route_execution"))
    }

    async fn forward_execution(
        &self,
        _r: Request<ForwardExecutionRequest>,
    ) -> Result<
        Response<
            aegis_orchestrator_core::infrastructure::aegis_cluster_proto::ForwardExecutionResponse,
        >,
        Status,
    > {
        Err(Status::unimplemented("forward_execution"))
    }

    async fn sync_config(
        &self,
        _r: Request<SyncConfigRequest>,
    ) -> Result<Response<SyncConfigResponse>, Status> {
        Err(Status::unimplemented("sync_config"))
    }
    async fn push_config(
        &self,
        _r: Request<PushConfigRequest>,
    ) -> Result<Response<PushConfigResponse>, Status> {
        Err(Status::unimplemented("push_config"))
    }
    async fn list_peers(
        &self,
        _r: Request<ListPeersRequest>,
    ) -> Result<Response<ListPeersResponse>, Status> {
        Err(Status::unimplemented("list_peers"))
    }

    type ConnectEdgeStream = Pin<Box<dyn Stream<Item = Result<EdgeCommand, Status>> + Send>>;
    async fn connect_edge(
        &self,
        request: Request<Streaming<EdgeEvent>>,
    ) -> Result<Response<Self::ConnectEdgeStream>, Status> {
        let svc = self.connect_edge.clone();
        aegis_orchestrator_core::infrastructure::edge::grpc_stream::handle_connect_edge(
            svc, request,
        )
        .await
    }

    async fn rotate_edge_key(
        &self,
        _r: Request<RotateEdgeKeyRequest>,
    ) -> Result<Response<RotateEdgeKeyResponse>, Status> {
        Err(Status::unimplemented("rotate_edge_key"))
    }

    async fn issue_enrollment_token(
        &self,
        _r: Request<IssueEnrollmentTokenRequest>,
    ) -> Result<Response<IssueEnrollmentTokenResponse>, Status> {
        Err(Status::unimplemented(
            "test mock does not implement issue_enrollment_token",
        ))
    }

    async fn probe(
        &self,
        _r: Request<aegis_orchestrator_core::infrastructure::aegis_cluster_proto::ProbeRequest>,
    ) -> Result<
        Response<aegis_orchestrator_core::infrastructure::aegis_cluster_proto::ProbeResponse>,
        Status,
    > {
        Err(Status::unimplemented("test mock does not implement probe"))
    }

    async fn fence(
        &self,
        _r: Request<aegis_orchestrator_core::infrastructure::aegis_cluster_proto::FenceRequest>,
    ) -> Result<
        Response<aegis_orchestrator_core::infrastructure::aegis_cluster_proto::FenceResponse>,
        Status,
    > {
        Err(Status::unimplemented("test mock does not implement fence"))
    }

    async fn cancel_execution(
        &self,
        _r: tonic::Request<
            aegis_orchestrator_core::infrastructure::aegis_cluster_proto::CancelExecutionRequest,
        >,
    ) -> Result<
        tonic::Response<
            aegis_orchestrator_core::infrastructure::aegis_cluster_proto::CancelExecutionResponse,
        >,
        tonic::Status,
    > {
        Err(tonic::Status::unimplemented("cancel_execution"))
    }

    type StreamClusterEventsStream = Pin<
        Box<
            dyn Stream<
                    Item = Result<
                        aegis_orchestrator_core::infrastructure::aegis_cluster_proto::ClusterEventEnvelope,
                        Status,
                    >,
                > + Send,
        >,
    >;

    async fn stream_cluster_events(
        &self,
        _r: Request<
            aegis_orchestrator_core::infrastructure::aegis_cluster_proto::StreamClusterEventsRequest,
        >,
    ) -> Result<Response<Self::StreamClusterEventsStream>, Status> {
        Err(Status::unimplemented("stream_cluster_events"))
    }
    async fn invoke_edge_tool(
        &self,
        _r: tonic::Request<
            aegis_orchestrator_core::infrastructure::aegis_cluster_proto::InvokeEdgeToolRequest,
        >,
    ) -> Result<
        tonic::Response<
            aegis_orchestrator_core::infrastructure::aegis_cluster_proto::InvokeEdgeToolResponse,
        >,
        tonic::Status,
    > {
        Err(tonic::Status::unimplemented("invoke_edge_tool"))
    }
    async fn cancel_fleet_command(
        &self,
        _r: tonic::Request<aegis_orchestrator_core::infrastructure::aegis_cluster_proto::CancelFleetCommandRequest>,
    ) -> Result<tonic::Response<aegis_orchestrator_core::infrastructure::aegis_cluster_proto::CancelFleetCommandResponse>, tonic::Status>{
        Err(tonic::Status::unimplemented("cancel_fleet_command"))
    }
}

mod keyed_transit {
    //! A Transit stand-in that really verifies: it signs with a keyed digest
    //! and accepts only that signature, so the envelope verifier's token
    //! check is exercised, not bypassed.
    use aegis_orchestrator_core::domain::secrets::{
        DomainDynamicSecret, SecretStore, SecretsError, SensitiveString,
    };
    use async_trait::async_trait;
    use base64::Engine;
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;

    pub struct KeyedTransit;

    #[async_trait]
    impl SecretStore for KeyedTransit {
        async fn read(
            &self,
            _: &str,
            _: &str,
        ) -> Result<HashMap<String, SensitiveString>, SecretsError> {
            unimplemented!("test stub")
        }
        async fn write(
            &self,
            _: &str,
            _: &str,
            _: HashMap<String, SensitiveString>,
        ) -> Result<(), SecretsError> {
            unimplemented!("test stub")
        }
        async fn generate_dynamic(
            &self,
            _: &str,
            _: &str,
        ) -> Result<DomainDynamicSecret, SecretsError> {
            unimplemented!("test stub")
        }
        async fn renew_lease(
            &self,
            _: &str,
            _: std::time::Duration,
        ) -> Result<std::time::Duration, SecretsError> {
            unimplemented!("test stub")
        }
        async fn revoke_lease(&self, _: &str) -> Result<(), SecretsError> {
            unimplemented!("test stub")
        }
        async fn transit_sign(&self, key: &str, data: &[u8]) -> Result<String, SecretsError> {
            let mac = Sha256::new()
                .chain_update(key.as_bytes())
                .chain_update(data)
                .finalize();
            Ok(format!(
                "vault:v1:{}",
                base64::engine::general_purpose::STANDARD.encode(mac)
            ))
        }
        async fn transit_verify(
            &self,
            key: &str,
            data: &[u8],
            signature: &str,
        ) -> Result<bool, SecretsError> {
            Ok(signature == self.transit_sign(key, data).await?)
        }
        async fn transit_encrypt(&self, _: &str, _: &[u8]) -> Result<String, SecretsError> {
            unimplemented!("test stub")
        }
        async fn transit_decrypt(&self, _: &str, _: &str) -> Result<Vec<u8>, SecretsError> {
            unimplemented!("test stub")
        }
    }
}

const EDGE_TOKEN_KEY: &str = "edge-enrollment-token";

/// The key every test edge enrolled.
fn edge_signing_key() -> ed25519_dalek::SigningKey {
    ed25519_dalek::SigningKey::from_bytes(&[7u8; 32])
}

/// The envelope verifier of the server under test.
fn envelope_verifier() -> Arc<NodeEnvelopeVerifier> {
    Arc::new(NodeEnvelopeVerifier::new(
        Arc::new(keyed_transit::KeyedTransit),
        EDGE_TOKEN_KEY.to_string(),
    ))
}

/// A `NodeSecurityToken` for `node_id`, signed by the test Transit key.
async fn edge_token(node_id: NodeId, tenant: &TenantId) -> String {
    let claims = serde_json::json!({
        "sub": node_id.0.to_string(),
        "role": "edge",
        "tid": tenant.as_str(),
        "iat": Utc::now().timestamp(),
        "exp": Utc::now().timestamp() + 3600,
    });
    NodeTokenIssuer::new(
        Arc::new(keyed_transit::KeyedTransit),
        EDGE_TOKEN_KEY.to_string(),
    )
    .issue(&claims)
    .await
    .expect("issue test token")
}

/// Builds a minimal `EdgeDaemon` for the in-process tonic round-trip
/// suite — same shape as the `make_edge` helper in `edge_mode.rs` but
/// kept local (and named differently to reflect the different signature)
/// to avoid a `tests/common` module just for two integration files.
fn make_test_edge(node_id: NodeId, tenant: &TenantId) -> EdgeDaemon {
    EdgeDaemon {
        node_id,
        tenant_id: tenant.clone(),
        public_key: edge_signing_key().verifying_key().to_bytes().to_vec(),
        capabilities: EdgeCapabilities {
            os: "linux".into(),
            arch: "x86_64".into(),
            local_tools: vec!["shell".into()],
            mount_points: vec![],
            custom_labels: Default::default(),
            tags: vec![],
        },
        status: NodePeerStatus::Active,
        connection: EdgeConnectionState::Disconnected { since: Utc::now() },
        last_heartbeat_at: None,
        enrolled_at: Utc::now(),
        display_name: String::new(),
    }
}

/// Bind a loopback listener (IPv4 with IPv6 fallback) and serve only the
/// `connect_edge` RPC. Returns the URL and a shutdown sender.
async fn spawn_edge_only_server(
    edge_repo: Arc<dyn EdgeDaemonRepository>,
    registry: EdgeConnectionRegistry,
) -> (String, tokio::sync::oneshot::Sender<()>) {
    let listener = match TcpListener::bind("127.0.0.1:0").await {
        Ok(l) => l,
        Err(v4_err) => match TcpListener::bind("[::1]:0").await {
            Ok(l) => l,
            Err(v6_err) => panic!("failed to bind 127.0.0.1:0 ({v4_err}) and [::1]:0 ({v6_err})"),
        },
    };
    let addr: SocketAddr = listener.local_addr().expect("local_addr");
    let url = format!("http://{addr}");
    let (tx, rx) = tokio::sync::oneshot::channel();
    let connect_svc = Arc::new(ConnectEdgeService::new(
        edge_repo,
        registry,
        envelope_verifier(),
    ));
    tokio::spawn(async move {
        let incoming = TcpListenerStream::new(listener);
        let _ = Server::builder()
            .add_service(NodeClusterServiceServer::new(EdgeOnlyClusterService {
                connect_edge: connect_svc,
            }))
            .serve_with_incoming_shutdown(incoming, async {
                let _ = rx.await;
            })
            .await;
    });
    (url, tx)
}

/// Test 1 — Hello → InvokeTool → CommandResult round-trip.
///
/// Asserts:
/// * The daemon-side Hello frame parses on the server.
/// * The server's `EdgeConnectionRegistry::register` records the daemon.
/// * Dispatching an `InvokeToolCommand` via the registered sender reaches
///   the client over the real tonic Channel.
/// * The client-emitted `CommandResultEvent` resolves the pending oneshot
///   on the server, completing the round-trip.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hello_invoke_tool_command_result_round_trip() {
    let edge_repo: Arc<dyn EdgeDaemonRepository> = Arc::new(StubEdgeRepo::default());
    let registry = EdgeConnectionRegistry::new();
    let tenant = TenantId::new("tenant-a").unwrap();
    let node_id = NodeId::new();
    edge_repo
        .upsert(&make_test_edge(node_id, &tenant))
        .await
        .unwrap();

    let (url, _shutdown) = spawn_edge_only_server(edge_repo.clone(), registry.clone()).await;
    let channel = tonic::transport::Channel::from_shared(url)
        .unwrap()
        .connect()
        .await
        .expect("connect to in-process server");
    let mut client = NodeClusterServiceClient::new(channel);

    // Outbound stream from daemon → server.
    let (out_tx, out_rx) = tokio::sync::mpsc::channel::<EdgeEvent>(8);
    let outbound = tokio_stream::wrappers::ReceiverStream::new(out_rx);

    let token = edge_token(node_id, &tenant).await;
    let hello = EdgeEvent {
        event: Some(InEv::Hello(HelloEvent {
            envelope: Some(seal(
                &edge_signing_key(),
                token.clone(),
                b"hello-payload".to_vec(),
            )),
            capabilities: Some(ProtoEdgeCapabilities {
                os: "linux".into(),
                arch: "x86_64".into(),
                local_tools: vec!["shell".into()],
                mount_points: vec![],
                custom_labels: Default::default(),
                tags: vec![],
                node_capabilities: None,
            }),
            stream_id: Uuid::new_v4().to_string(),
            last_seen_command_id: None,
        })),
    };
    out_tx.send(hello).await.expect("send hello");

    let response = client
        .connect_edge(tonic::Request::new(outbound))
        .await
        .expect("connect_edge RPC accepted");
    let mut inbound_cmds = response.into_inner();

    // Wait for the server to register the daemon (Hello processing is async
    // inside handle_connect_edge → ConnectEdgeService::handle_stream).
    let mut sender = None;
    for _ in 0..50 {
        if let Some(s) = registry.get(&node_id) {
            sender = Some(s);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let sender = sender.expect("server registered the edge connection");

    // Dispatch an InvokeTool through the registry. This is the path the
    // orchestrator's DispatchToEdgeService uses; we exercise it directly so
    // we can verify the wire format flows through tonic without depending on
    // the full dispatch use-case.
    let command_id = Uuid::new_v4();
    let pending = registry.pending().clone();
    let pending_rx = pending.register(command_id, node_id);
    let invoke = EdgeCommand {
        command: Some(OutCmd::InvokeTool(InvokeToolCommand {
            command_id: command_id.to_string(),
            security_context_name: "ctx".into(),
            seal_envelope: Some(SealEnvelope {
                user_security_token: "a.b.c".into(),
                tenant_id: tenant.as_str().to_string(),
                security_context_name: "ctx".into(),
                payload: Some(Struct::default()),
                signature: vec![],
            }),
            tool_name: "cmd.run".into(),
            args: Some(Struct::default()),
            deadline: Some(prost_types::Duration {
                seconds: 5,
                nanos: 0,
            }),
        })),
    };
    sender
        .send(invoke)
        .await
        .expect("server enqueued InvokeTool");

    // Daemon side: receive the InvokeTool over the tonic stream.
    let received = tokio::time::timeout(Duration::from_secs(2), inbound_cmds.message())
        .await
        .expect("received within 2s")
        .expect("no transport error")
        .expect("non-empty message");
    let cmd_id_received = match received.command {
        Some(OutCmd::InvokeTool(i)) => i.command_id,
        other => panic!("expected InvokeTool, got {other:?}"),
    };
    assert_eq!(
        cmd_id_received,
        command_id.to_string(),
        "InvokeTool command_id round-trips through the real wire encoding"
    );

    // Daemon → server CommandResult (also exercising the wire format).
    let result_event = EdgeEvent {
        event: Some(InEv::CommandResult(
            aegis_orchestrator_core::infrastructure::aegis_cluster_proto::CommandResultEvent {
                envelope: Some(seal(
                    &edge_signing_key(),
                    token.clone(),
                    command_id.to_string().into_bytes(),
                )),
                command_id: command_id.to_string(),
                result: Some(EdgeResult {
                    ok: true,
                    exit_code: 0,
                    stdout: b"ok\n".to_vec(),
                    stderr: vec![],
                    structured_result: None,
                    error_kind: String::new(),
                    error_message: String::new(),
                }),
            },
        )),
    };
    out_tx.send(result_event).await.expect("send CommandResult");

    // Server side: pending registry must resolve.
    let resolved = tokio::time::timeout(Duration::from_secs(2), pending_rx)
        .await
        .expect("resolved within 2s")
        .expect("oneshot recv ok");
    let result = resolved.expect("server-side dispatch result Ok");
    assert!(result.ok);
    assert_eq!(result.stdout, b"ok\n");
}

/// Test 2 — drop-guard semantics when the daemon disconnects.
///
/// Dropping the daemon-side `EdgeConnectionGuard` must:
///   1. Remove the registered sender from `EdgeConnectionRegistry`.
///   2. Resolve every pending `oneshot` registered against that node with
///      `EdgeRouterError::EdgeDisconnected`.
///
/// Implemented directly against `EdgeConnectionRegistry` /
/// `PendingEdgeCalls` (no tonic round-trip required), since the guard's
/// invariants are independent of the gRPC layer — they only depend on the
/// `Drop` impl firing once the daemon-side sender is dropped.
#[tokio::test]
async fn drop_guard_resolves_pending_with_edge_disconnected() {
    use aegis_orchestrator_core::domain::edge::EdgeRouterError;
    use tokio::sync::mpsc;

    let registry = EdgeConnectionRegistry::new();
    let node_id = NodeId(Uuid::new_v4());
    let (tx, _rx) = mpsc::channel(8);

    // Register the connection — this hands back the drop-guard.
    let guard = registry.register(node_id, tx);
    assert!(
        registry.get(&node_id).is_some(),
        "registry must contain node after register"
    );

    // Register a pending RPC against the node.
    let cmd_id = Uuid::new_v4();
    let pending_rx = registry.pending().register(cmd_id, node_id);

    // Dropping the guard must (a) remove the registry entry and
    // (b) resolve every pending oneshot with EdgeDisconnected.
    drop(guard);
    assert!(
        registry.get(&node_id).is_none(),
        "registry entry must be removed on drop"
    );

    let resolved = tokio::time::timeout(Duration::from_secs(2), pending_rx)
        .await
        .expect("pending oneshot must resolve within 2s")
        .expect("oneshot recv ok");
    match resolved {
        Err(EdgeRouterError::EdgeDisconnected) => {}
        other => panic!("expected EdgeDisconnected, got {other:?}"),
    }
}

/// Test 3 — the server registers no edge whose Hello does not open: not one
/// signed by a key other than the one the edge enrolled, not one bearing a
/// token Transit did not sign, and not the same Hello presented twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mismatched_signature_rejected() {
    let edge_repo: Arc<dyn EdgeDaemonRepository> = Arc::new(StubEdgeRepo::default());
    let registry = EdgeConnectionRegistry::new();
    let tenant = TenantId::new("tenant-a").unwrap();
    let node_id = NodeId::new();
    edge_repo
        .upsert(&make_test_edge(node_id, &tenant))
        .await
        .unwrap();
    let (url, _shutdown) = spawn_edge_only_server(edge_repo.clone(), registry.clone()).await;
    let token = edge_token(node_id, &tenant).await;

    let stranger = ed25519_dalek::SigningKey::from_bytes(&[8u8; 32]);
    let mut unsigned_token: Vec<&str> = token.split('.').collect();
    unsigned_token[2] = "AAAA";
    let unsigned_token = unsigned_token.join(".");
    let good = seal(
        &edge_signing_key(),
        token.clone(),
        b"hello-payload".to_vec(),
    );

    // The genuine Hello opens, so the refusals below are the verifier's.
    assert!(hello_registers(&url, &registry, node_id, good.clone()).await);
    for refused in [
        seal(&stranger, token.clone(), b"hello-payload".to_vec()),
        seal(
            &edge_signing_key(),
            unsigned_token,
            b"hello-payload".to_vec(),
        ),
        good,
    ] {
        assert!(
            !hello_registers(&url, &registry, node_id, refused).await,
            "a Hello that does not open must not register the edge"
        );
    }
}

/// Open a ConnectEdge stream with `envelope` as its Hello; true when the
/// server registered the edge. The stream is closed before returning.
async fn hello_registers(
    url: &str,
    registry: &EdgeConnectionRegistry,
    node_id: NodeId,
    envelope: SealNodeEnvelope,
) -> bool {
    let channel = tonic::transport::Channel::from_shared(url.to_string())
        .unwrap()
        .connect()
        .await
        .expect("connect to in-process server");
    let mut client = NodeClusterServiceClient::new(channel);
    let (out_tx, out_rx) = tokio::sync::mpsc::channel::<EdgeEvent>(8);
    out_tx
        .send(EdgeEvent {
            event: Some(InEv::Hello(HelloEvent {
                envelope: Some(envelope),
                capabilities: None,
                stream_id: Uuid::new_v4().to_string(),
                last_seen_command_id: None,
            })),
        })
        .await
        .expect("send hello");
    let response = client
        .connect_edge(tonic::Request::new(
            tokio_stream::wrappers::ReceiverStream::new(out_rx),
        ))
        .await
        .expect("ConnectEdge accepted");
    let mut registered = false;
    for _ in 0..25 {
        if registry.get(&node_id).is_some() {
            registered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    drop(out_tx);
    drop(response);
    for _ in 0..50 {
        if registry.get(&node_id).is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    registered
}

// ─────────────────────────────────────────────────────────────────────────────
// Production-handler wiring regression: ADR-117 §B/§C
//
// These tests pin the wiring of `ConnectEdgeService` / `RotateEdgeKeyService`
// into the *production* `NodeClusterServiceHandler` (not the
// `EdgeOnlyClusterService` stub used above). Both RPCs must dispatch when
// `with_edge_services` has been called and must return
// `Status::failed_precondition("edge mode disabled on this node")` otherwise.
//
// Background: prior to this commit, `with_edge_services` was never called
// from `cli/src/daemon/server.rs`; both RPCs returned FailedPrecondition in
// production even though the use cases existed. The negative-path tests
// also pin the absent-services fallback so the guard cannot be silently
// removed in a future refactor.
// ─────────────────────────────────────────────────────────────────────────────

mod prod_handler_stubs {
    //! Minimal no-op trait stubs sufficient to construct the production
    //! `NodeClusterServiceHandler`. `connect_edge` / `rotate_edge_key` only
    //! read the edge-service fields — none of the cluster use cases or their
    //! dependencies are reached, so every method here is `unimplemented!`.

    use async_trait::async_trait;
    use std::collections::HashMap;
    use std::sync::Arc;

    use aegis_orchestrator_core::application::cluster::{
        AttestNodeUseCase, ChallengeNodeUseCase, ForwardExecutionUseCase, HeartbeatUseCase,
        PushConfigUseCase, RegisterNodeUseCase, RouteExecutionUseCase, SyncConfigUseCase,
    };
    use aegis_orchestrator_core::domain::cluster::{
        ClusterEnrolmentTokenError, ClusterEnrolmentTokenRepository, ConfigLayerRepository,
        ConfigScope, ConfigSnapshot, ConfigType, MergedConfig, NodeCapabilityAdvertisement,
        NodeChallenge, NodeChallengeRepository, NodeCluster, NodeClusterRepository,
        NodeConfigAssignment, NodePeer, NodePeerStatus, NodeRegistryRepository, NodeRouter,
        NodeRouterError, RegisteredNode, ResourceSnapshot, RuntimeRegistryAssignment,
    };
    use aegis_orchestrator_core::domain::secrets::{SecretStore, SecretsError};
    use aegis_orchestrator_core::domain::shared_kernel::NodeId;

    pub struct NoOpClusterRepo;

    #[async_trait]
    impl NodeClusterRepository for NoOpClusterRepo {
        async fn upsert_peer(&self, _peer: &NodePeer) -> anyhow::Result<()> {
            unimplemented!("test stub")
        }
        async fn find_peer(&self, _node_id: &NodeId) -> anyhow::Result<Option<NodePeer>> {
            // AttestNode reads it for every non-Edge role (ITEM-76): no
            // node has been admitted.
            Ok(None)
        }
        async fn list_peers_by_status(
            &self,
            _status: NodePeerStatus,
        ) -> anyhow::Result<Vec<NodePeer>> {
            unimplemented!("test stub")
        }
        async fn record_heartbeat(
            &self,
            _node_id: &NodeId,
            _snapshot: ResourceSnapshot,
        ) -> anyhow::Result<()> {
            unimplemented!("test stub")
        }
        async fn mark_unhealthy(
            &self,
            _: &NodeId,
            _: aegis_orchestrator_core::domain::cluster_membership::DutyFence,
        ) -> anyhow::Result<bool> {
            unimplemented!("test stub")
        }
        async fn start_drain(&self, _node_id: &NodeId) -> anyhow::Result<()> {
            unimplemented!("test stub")
        }
        async fn deregister(&self, _node_id: &NodeId, _reason: &str) -> anyhow::Result<()> {
            unimplemented!("test stub")
        }
        async fn get_config_version(&self, _node_id: &NodeId) -> anyhow::Result<Option<String>> {
            unimplemented!("test stub")
        }
        async fn record_config_version(
            &self,
            _node_id: &NodeId,
            _hash: &str,
        ) -> anyhow::Result<()> {
            unimplemented!("test stub")
        }
        async fn list_all_peers(&self) -> anyhow::Result<Vec<NodePeer>> {
            unimplemented!("test stub")
        }
        async fn count_by_status(&self) -> anyhow::Result<HashMap<NodePeerStatus, usize>> {
            unimplemented!("test stub")
        }
    }

    pub struct NoOpChallengeRepo;
    #[async_trait]
    impl NodeChallengeRepository for NoOpChallengeRepo {
        async fn save_challenge(&self, _c: &NodeChallenge) -> anyhow::Result<()> {
            unimplemented!("test stub")
        }
        async fn get_challenge(&self, _id: &uuid::Uuid) -> anyhow::Result<Option<NodeChallenge>> {
            unimplemented!("test stub")
        }
        async fn delete_challenge(&self, _id: &uuid::Uuid) -> anyhow::Result<()> {
            unimplemented!("test stub")
        }
        async fn delete_expired_challenges(&self) -> anyhow::Result<u64> {
            unimplemented!("test stub")
        }
        async fn count_pending_challenges(
            &self,
            _node_id: &NodeId,
        ) -> anyhow::Result<aegis_orchestrator_core::domain::cluster::PendingChallengeCounts>
        {
            unimplemented!("test stub")
        }
    }

    pub struct NoOpEnrolmentTokenRepo;
    #[async_trait]
    impl ClusterEnrolmentTokenRepository for NoOpEnrolmentTokenRepo {
        async fn redeem(
            &self,
            _token: &str,
            _presented_node_id: &NodeId,
            _presented_role: aegis_orchestrator_core::domain::cluster::NodeRole,
        ) -> Result<NodeId, ClusterEnrolmentTokenError> {
            unimplemented!("test stub")
        }
    }

    pub struct NoOpRegistryRepo;
    #[async_trait]
    impl NodeRegistryRepository for NoOpRegistryRepo {
        async fn find_registered_node(
            &self,
            _node_id: &NodeId,
        ) -> anyhow::Result<Option<RegisteredNode>> {
            Ok(None)
        }
        async fn set_decommissioned(
            &self,
            _node_id: &NodeId,
            _decommissioned: bool,
            _operator: &str,
        ) -> anyhow::Result<Option<RegisteredNode>> {
            unimplemented!("test stub")
        }
        async fn list_registered_nodes(&self) -> anyhow::Result<Vec<RegisteredNode>> {
            unimplemented!("test stub")
        }
        async fn upsert_registered_node(&self, _node: &RegisteredNode) -> anyhow::Result<()> {
            Ok(())
        }
        async fn assign_config(&self, _assignment: &NodeConfigAssignment) -> anyhow::Result<()> {
            Ok(())
        }
        async fn get_config_assignments(
            &self,
            _node_id: &NodeId,
        ) -> anyhow::Result<Vec<NodeConfigAssignment>> {
            unimplemented!("test stub")
        }
        async fn assign_runtime_registry(
            &self,
            _assignment: &RuntimeRegistryAssignment,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn get_runtime_registry_assignments(
            &self,
            _node_id: &NodeId,
        ) -> anyhow::Result<Vec<RuntimeRegistryAssignment>> {
            Ok(vec![])
        }
    }

    pub struct NoOpRouter;
    impl NodeRouter for NoOpRouter {
        fn select_worker(
            &self,
            _required: &NodeCapabilityAdvertisement,
            _cluster: &NodeCluster,
        ) -> Result<aegis_orchestrator_core::domain::cluster::ExecutionRoute, NodeRouterError>
        {
            unimplemented!("test stub")
        }
    }

    pub struct NoOpConfigRepo;
    #[async_trait]
    impl ConfigLayerRepository for NoOpConfigRepo {
        async fn get_layer(
            &self,
            _scope: &ConfigScope,
            _scope_key: &str,
            _config_type: &ConfigType,
        ) -> anyhow::Result<Option<ConfigSnapshot>> {
            unimplemented!("test stub")
        }
        async fn upsert_layer(
            &self,
            _scope: &ConfigScope,
            _scope_key: &str,
            _config_type: &ConfigType,
            _payload: serde_json::Value,
        ) -> anyhow::Result<ConfigSnapshot> {
            unimplemented!("test stub")
        }
        async fn get_merged_config(
            &self,
            _node_id: &NodeId,
            _tenant_id: Option<&str>,
            _config_type: &ConfigType,
        ) -> anyhow::Result<MergedConfig> {
            unimplemented!("test stub")
        }
        async fn list_layers(
            &self,
            _config_type: &ConfigType,
        ) -> anyhow::Result<Vec<ConfigSnapshot>> {
            unimplemented!("test stub")
        }
        async fn delete_layer(
            &self,
            _scope: &ConfigScope,
            _scope_key: &str,
            _config_type: &ConfigType,
        ) -> anyhow::Result<bool> {
            unimplemented!("test stub")
        }
    }

    pub struct NoOpSecretStore;
    #[async_trait]
    impl SecretStore for NoOpSecretStore {
        async fn read(
            &self,
            _: &str,
            _: &str,
        ) -> Result<
            HashMap<String, aegis_orchestrator_core::domain::secrets::SensitiveString>,
            SecretsError,
        > {
            unimplemented!("test stub")
        }
        async fn write(
            &self,
            _: &str,
            _: &str,
            _: HashMap<String, aegis_orchestrator_core::domain::secrets::SensitiveString>,
        ) -> Result<(), SecretsError> {
            unimplemented!("test stub")
        }
        async fn generate_dynamic(
            &self,
            _: &str,
            _: &str,
        ) -> Result<aegis_orchestrator_core::domain::secrets::DomainDynamicSecret, SecretsError>
        {
            unimplemented!("test stub")
        }
        async fn renew_lease(
            &self,
            _: &str,
            _: std::time::Duration,
        ) -> Result<std::time::Duration, SecretsError> {
            unimplemented!("test stub")
        }
        async fn revoke_lease(&self, _: &str) -> Result<(), SecretsError> {
            unimplemented!("test stub")
        }
        async fn transit_sign(&self, _: &str, _: &[u8]) -> Result<String, SecretsError> {
            unimplemented!("test stub")
        }
        async fn transit_verify(&self, _: &str, _: &[u8], _: &str) -> Result<bool, SecretsError> {
            unimplemented!("test stub")
        }
        async fn transit_encrypt(&self, _: &str, _: &[u8]) -> Result<String, SecretsError> {
            unimplemented!("test stub")
        }
        async fn transit_decrypt(&self, _: &str, _: &str) -> Result<Vec<u8>, SecretsError> {
            unimplemented!("test stub")
        }
    }

    /// Tuple of stubbed cluster use cases produced by [`build_use_cases`].
    /// Aliased to keep the function signature within clippy's type-complexity
    /// threshold; the production handler consumes these in fixed order.
    pub type ClusterUseCaseBundle = (
        Arc<AttestNodeUseCase>,
        Arc<ChallengeNodeUseCase>,
        Arc<RegisterNodeUseCase>,
        Arc<HeartbeatUseCase>,
        Arc<RouteExecutionUseCase>,
        Arc<ForwardExecutionUseCase>,
        Arc<SyncConfigUseCase>,
        Arc<PushConfigUseCase>,
        Arc<dyn NodeClusterRepository>,
    );

    /// Build a fully-stubbed bundle of cluster use cases for the production
    /// handler. None of them are reachable from the edge RPCs under test.
    pub fn build_use_cases() -> ClusterUseCaseBundle {
        let cluster_repo: Arc<dyn NodeClusterRepository> = Arc::new(NoOpClusterRepo);
        let challenge_repo: Arc<dyn NodeChallengeRepository> = Arc::new(NoOpChallengeRepo);
        let enrolment_token_repo: Arc<dyn ClusterEnrolmentTokenRepository> =
            Arc::new(NoOpEnrolmentTokenRepo);
        let registry_repo: Arc<dyn NodeRegistryRepository> = Arc::new(NoOpRegistryRepo);
        let router: Arc<dyn NodeRouter> = Arc::new(NoOpRouter);
        let config_repo: Arc<dyn ConfigLayerRepository> = Arc::new(NoOpConfigRepo);
        let secret_store: Arc<dyn SecretStore> = Arc::new(NoOpSecretStore);
        let controller_node_id = NodeId::new();

        let attest_uc = Arc::new(AttestNodeUseCase::new(
            challenge_repo.clone(),
            enrolment_token_repo,
            cluster_repo.clone(),
            registry_repo.clone(),
        ));
        let challenge_uc = Arc::new(ChallengeNodeUseCase::new(
            challenge_repo,
            cluster_repo.clone(),
            registry_repo.clone(),
            secret_store,
            "edge-enrollment-token".to_string(),
        ));
        let register_uc = Arc::new(RegisterNodeUseCase::new(
            cluster_repo.clone(),
            registry_repo,
            controller_node_id,
        ));
        let heartbeat_uc = Arc::new(HeartbeatUseCase::new(cluster_repo.clone()));
        let route_uc = Arc::new(RouteExecutionUseCase::new(
            cluster_repo.clone(),
            router,
            controller_node_id,
        ));
        // ForwardExecutionUseCase needs an ExecutionService — we never reach
        // it from connect_edge / rotate_edge_key, but constructing the
        // handler still requires a value. Use a no-op stub.
        let exec_svc: Arc<dyn aegis_orchestrator_core::application::execution::ExecutionService> =
            Arc::new(NoOpExecutionService);
        let forward_uc = Arc::new(ForwardExecutionUseCase::new(exec_svc));
        let sync_config_uc = Arc::new(SyncConfigUseCase::new(
            Arc::new(NoOpConfigRepo),
            cluster_repo.clone(),
        ));
        let push_config_uc = Arc::new(PushConfigUseCase::new(config_repo));

        (
            attest_uc,
            challenge_uc,
            register_uc,
            heartbeat_uc,
            route_uc,
            forward_uc,
            sync_config_uc,
            push_config_uc,
            cluster_repo,
        )
    }

    pub struct NoOpExecutionService;
    #[async_trait]
    impl aegis_orchestrator_core::application::execution::ExecutionService for NoOpExecutionService {
        async fn start_execution(
            &self,
            _agent_id: aegis_orchestrator_core::domain::agent::AgentId,
            _input: aegis_orchestrator_core::domain::execution::ExecutionInput,
            _security_context_name: String,
            _identity: Option<&aegis_orchestrator_core::domain::iam::UserIdentity>,
        ) -> anyhow::Result<aegis_orchestrator_core::domain::execution::ExecutionId> {
            unimplemented!("test stub")
        }
        async fn start_execution_with_id(
            &self,
            _execution_id: aegis_orchestrator_core::domain::execution::ExecutionId,
            _agent_id: aegis_orchestrator_core::domain::agent::AgentId,
            _input: aegis_orchestrator_core::domain::execution::ExecutionInput,
            _security_context_name: String,
            _identity: Option<&aegis_orchestrator_core::domain::iam::UserIdentity>,
        ) -> anyhow::Result<aegis_orchestrator_core::domain::execution::ExecutionId> {
            unimplemented!("test stub")
        }
        async fn start_child_execution(
            &self,
            _agent_id: aegis_orchestrator_core::domain::agent::AgentId,
            _input: aegis_orchestrator_core::domain::execution::ExecutionInput,
            _parent_execution_id: aegis_orchestrator_core::domain::execution::ExecutionId,
        ) -> anyhow::Result<aegis_orchestrator_core::domain::execution::ExecutionId> {
            unimplemented!("test stub")
        }
        async fn get_execution_for_tenant(
            &self,
            _tenant_id: &aegis_orchestrator_core::domain::shared_kernel::TenantId,
            _id: aegis_orchestrator_core::domain::execution::ExecutionId,
        ) -> anyhow::Result<aegis_orchestrator_core::domain::execution::Execution> {
            unimplemented!("test stub")
        }
        async fn get_execution_unscoped(
            &self,
            _id: aegis_orchestrator_core::domain::execution::ExecutionId,
        ) -> anyhow::Result<aegis_orchestrator_core::domain::execution::Execution> {
            unimplemented!("test stub")
        }
        async fn get_iterations_for_tenant(
            &self,
            _tenant_id: &aegis_orchestrator_core::domain::shared_kernel::TenantId,
            _exec_id: aegis_orchestrator_core::domain::execution::ExecutionId,
        ) -> anyhow::Result<Vec<aegis_orchestrator_core::domain::execution::Iteration>> {
            unimplemented!("test stub")
        }
        async fn cancel_execution_for_tenant(
            &self,
            _tenant_id: &aegis_orchestrator_core::domain::shared_kernel::TenantId,
            _id: aegis_orchestrator_core::domain::execution::ExecutionId,
        ) -> anyhow::Result<()> {
            unimplemented!("test stub")
        }
        async fn stream_execution(
            &self,
            _id: aegis_orchestrator_core::domain::execution::ExecutionId,
        ) -> anyhow::Result<
            std::pin::Pin<
                Box<
                    dyn tokio_stream::Stream<
                            Item = anyhow::Result<
                                aegis_orchestrator_core::domain::events::ExecutionEvent,
                            >,
                        > + Send,
                >,
            >,
        > {
            unimplemented!("test stub")
        }
        async fn stream_agent_events(
            &self,
            _id: aegis_orchestrator_core::domain::agent::AgentId,
        ) -> anyhow::Result<
            std::pin::Pin<
                Box<
                    dyn tokio_stream::Stream<
                            Item = anyhow::Result<
                                aegis_orchestrator_core::infrastructure::event_bus::DomainEvent,
                            >,
                        > + Send,
                >,
            >,
        > {
            unimplemented!("test stub")
        }
        async fn list_executions_for_tenant(
            &self,
            _tenant_id: &aegis_orchestrator_core::domain::shared_kernel::TenantId,
            _agent_id: Option<aegis_orchestrator_core::domain::agent::AgentId>,
            _workflow_id: Option<aegis_orchestrator_core::domain::workflow::WorkflowId>,
            _limit: usize,
            _offset: usize,
        ) -> anyhow::Result<Vec<aegis_orchestrator_core::domain::execution::Execution>> {
            unimplemented!("test stub")
        }
        async fn delete_execution_for_tenant(
            &self,
            _tenant_id: &aegis_orchestrator_core::domain::shared_kernel::TenantId,
            _id: aegis_orchestrator_core::domain::execution::ExecutionId,
        ) -> anyhow::Result<()> {
            unimplemented!("test stub")
        }
        async fn record_llm_interaction(
            &self,
            _execution_id: aegis_orchestrator_core::domain::execution::ExecutionId,
            _iteration: u8,
            _interaction: aegis_orchestrator_core::domain::execution::LlmInteraction,
        ) -> anyhow::Result<()> {
            unimplemented!("test stub")
        }
        async fn store_iteration_trajectory(
            &self,
            _execution_id: aegis_orchestrator_core::domain::execution::ExecutionId,
            _iteration: u8,
            _trajectory: Vec<aegis_orchestrator_core::domain::execution::TrajectoryStep>,
        ) -> anyhow::Result<()> {
            unimplemented!("test stub")
        }
    }
}

/// Build a production `NodeClusterServiceHandler` with all use cases stubbed.
/// Only `connect_edge` / `rotate_edge_key` are exercised by the regression
/// tests below — the stubs panic for any other code path.
fn build_prod_handler(
    edge_repo: Arc<dyn EdgeDaemonRepository>,
    registry: EdgeConnectionRegistry,
    wire_edge: bool,
) -> aegis_orchestrator_core::infrastructure::cluster::grpc_server::NodeClusterServiceHandler {
    use aegis_orchestrator_core::application::edge::connect_edge::ConnectEdgeService;
    use aegis_orchestrator_core::application::edge::rotate_edge_key::RotateEdgeKeyService;
    use aegis_orchestrator_core::infrastructure::cluster::grpc_server::NodeClusterServiceHandler;

    let (
        attest_uc,
        challenge_uc,
        register_uc,
        heartbeat_uc,
        route_uc,
        forward_uc,
        sync_config_uc,
        push_config_uc,
        cluster_repo,
    ) = prod_handler_stubs::build_use_cases();

    let mut handler = NodeClusterServiceHandler::new(
        attest_uc,
        challenge_uc,
        register_uc,
        heartbeat_uc,
        route_uc,
        Some(forward_uc),
        sync_config_uc,
        push_config_uc,
        cluster_repo,
        envelope_verifier(),
    );
    if wire_edge {
        let connect_svc = Arc::new(ConnectEdgeService::new(
            edge_repo.clone(),
            registry,
            envelope_verifier(),
        ));
        let rotate_svc = Arc::new(RotateEdgeKeyService::with_default_ttl(
            edge_repo,
            Arc::new(prod_handler_stubs::NoOpSecretStore),
            "edge-enrollment-token".to_string(),
        ));
        handler = handler.with_edge_services(connect_svc, rotate_svc);
    }
    handler
}

/// Spawn the *production* `NodeClusterServiceHandler` (not the
/// `EdgeOnlyClusterService` stub) bound to a loopback TCP port. Returns the
/// URL and a shutdown sender.
async fn spawn_prod_handler_server(
    edge_repo: Arc<dyn EdgeDaemonRepository>,
    registry: EdgeConnectionRegistry,
    wire_edge: bool,
) -> (String, tokio::sync::oneshot::Sender<()>) {
    use aegis_orchestrator_core::infrastructure::aegis_cluster_proto::node_cluster_service_server::NodeClusterServiceServer;

    let listener = match TcpListener::bind("127.0.0.1:0").await {
        Ok(l) => l,
        Err(v4_err) => match TcpListener::bind("[::1]:0").await {
            Ok(l) => l,
            Err(v6_err) => panic!("failed to bind 127.0.0.1:0 ({v4_err}) and [::1]:0 ({v6_err})"),
        },
    };
    let addr: SocketAddr = listener.local_addr().expect("local_addr");
    let url = format!("http://{addr}");
    let (tx, rx) = tokio::sync::oneshot::channel();
    let handler = build_prod_handler(edge_repo, registry, wire_edge);
    tokio::spawn(async move {
        let incoming = TcpListenerStream::new(listener);
        let _ = Server::builder()
            .add_service(NodeClusterServiceServer::new(handler))
            .serve_with_incoming_shutdown(incoming, async {
                let _ = rx.await;
            })
            .await;
    });
    (url, tx)
}

/// Regression: ConnectEdge dispatches to `ConnectEdgeService` when
/// `with_edge_services` has been called. Prior to this commit the production
/// handler was constructed in `cli/src/daemon/server.rs` without ever
/// calling `with_edge_services`, so this RPC always returned
/// `Status::failed_precondition("edge mode disabled on this node")`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_edge_dispatches_when_edge_services_wired() {
    let edge_repo: Arc<dyn EdgeDaemonRepository> = Arc::new(StubEdgeRepo::default());
    let registry = EdgeConnectionRegistry::new();
    let tenant = TenantId::new("tenant-a").unwrap();
    let node_id = NodeId::new();
    edge_repo
        .upsert(&make_test_edge(node_id, &tenant))
        .await
        .unwrap();

    let (url, _shutdown) =
        spawn_prod_handler_server(edge_repo, registry.clone(), /* wire_edge */ true).await;
    let channel = tonic::transport::Channel::from_shared(url)
        .unwrap()
        .connect()
        .await
        .expect("connect to in-process server");
    let mut client = NodeClusterServiceClient::new(channel);

    let (out_tx, out_rx) = tokio::sync::mpsc::channel::<EdgeEvent>(8);
    let outbound = tokio_stream::wrappers::ReceiverStream::new(out_rx);

    let token = edge_token(node_id, &tenant).await;
    out_tx
        .send(EdgeEvent {
            event: Some(InEv::Hello(HelloEvent {
                envelope: Some(seal(&edge_signing_key(), token, b"hello-payload".to_vec())),
                capabilities: Some(ProtoEdgeCapabilities {
                    os: "linux".into(),
                    arch: "x86_64".into(),
                    local_tools: vec!["shell".into()],
                    mount_points: vec![],
                    custom_labels: Default::default(),
                    tags: vec![],
                    node_capabilities: None,
                }),
                stream_id: Uuid::new_v4().to_string(),
                last_seen_command_id: None,
            })),
        })
        .await
        .expect("send hello");

    // The RPC must be accepted (i.e. NOT FailedPrecondition). The bidi
    // stream then proceeds asynchronously inside the server.
    let response = client
        .connect_edge(tonic::Request::new(outbound))
        .await
        .expect("ConnectEdge accepted when edge services are wired");
    drop(response);

    // Verify the registry observed the daemon — proves we dispatched into
    // ConnectEdgeService::handle_stream and not into the FailedPrecondition
    // fallback.
    let mut registered = false;
    for _ in 0..50 {
        if registry.get(&node_id).is_some() {
            registered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        registered,
        "production handler must register the daemon when with_edge_services is called"
    );
}

/// Regression: ConnectEdge returns `Status::failed_precondition` when
/// `with_edge_services` has NOT been called. Pins the existing fallback so a
/// future contributor can't accidentally remove the guard.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_edge_returns_failed_precondition_without_edge_services() {
    let edge_repo: Arc<dyn EdgeDaemonRepository> = Arc::new(StubEdgeRepo::default());
    let registry = EdgeConnectionRegistry::new();

    let (url, _shutdown) =
        spawn_prod_handler_server(edge_repo, registry, /* wire_edge */ false).await;
    let channel = tonic::transport::Channel::from_shared(url)
        .unwrap()
        .connect()
        .await
        .expect("connect to in-process server");
    let mut client = NodeClusterServiceClient::new(channel);

    let (out_tx, out_rx) = tokio::sync::mpsc::channel::<EdgeEvent>(1);
    let outbound = tokio_stream::wrappers::ReceiverStream::new(out_rx);
    drop(out_tx); // close immediately — we never get past handler entry.

    let err = client
        .connect_edge(tonic::Request::new(outbound))
        .await
        .expect_err("ConnectEdge must fail when edge services are not wired");
    assert_eq!(
        err.code(),
        tonic::Code::FailedPrecondition,
        "expected FailedPrecondition, got {err:?}"
    );
    assert_eq!(err.message(), "edge mode disabled on this node");
}

/// Regression: RotateEdgeKey dispatches to `RotateEdgeKeyService` when
/// `with_edge_services` has been called. We do not assert success of the
/// rotation itself (the stub `SecretStore` panics on `transit_sign`); we
/// only assert that the call is dispatched past the FailedPrecondition
/// guard. Any non-FailedPrecondition error proves the wiring is correct.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rotate_edge_key_dispatches_when_edge_services_wired() {
    let edge_repo: Arc<dyn EdgeDaemonRepository> = Arc::new(StubEdgeRepo::default());
    let registry = EdgeConnectionRegistry::new();

    let (url, _shutdown) =
        spawn_prod_handler_server(edge_repo, registry, /* wire_edge */ true).await;
    let channel = tonic::transport::Channel::from_shared(url)
        .unwrap()
        .connect()
        .await
        .expect("connect to in-process server");
    let mut client = NodeClusterServiceClient::new(channel);

    let req = RotateEdgeKeyRequest {
        current_envelope: None,
        new_public_key: vec![0; 32],
        signature_with_new_key: vec![0; 64],
    };
    let res = client.rotate_edge_key(tonic::Request::new(req)).await;
    match res {
        Ok(_) => {} // surprise success — also fine, wiring is in place.
        Err(status) => {
            assert_ne!(
                status.code(),
                tonic::Code::FailedPrecondition,
                "RotateEdgeKey must dispatch past FailedPrecondition when wired; got {status:?}"
            );
        }
    }
}

/// zaru ITEM-1864: controller keys that no read answers.
struct UnreadableControllerKeys;

#[async_trait]
impl aegis_orchestrator_core::infrastructure::edge::ControllerKeys for UnreadableControllerKeys {
    async fn document(&self) -> anyhow::Result<String> {
        anyhow::bail!("the keys cannot be read")
    }
    async fn statement(&self) -> anyhow::Result<Option<String>> {
        anyhow::bail!("the keys cannot be read")
    }
}

/// zaru ITEM-1864: an enrolled edge gets its new token also while the
/// controller's keys cannot be read; the answer then carries no keys. A
/// refused renewal would cut a working edge off when its token runs out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_renewal_is_answered_without_keys_when_they_cannot_be_read() {
    use aegis_orchestrator_core::application::edge::rotate_edge_key::RotateEdgeKeyService;
    use aegis_orchestrator_core::infrastructure::aegis_cluster_proto::RotateEdgeKeyInner;
    use aegis_orchestrator_core::infrastructure::edge::command_seal::CONTROLLER_KEYS_METADATA;
    use ed25519_dalek::Signer;
    use prost::Message;

    let edge_repo: Arc<dyn EdgeDaemonRepository> = Arc::new(StubEdgeRepo::default());
    let registry = EdgeConnectionRegistry::new();
    let tenant = TenantId::new("tenant-a").unwrap();
    let node_id = NodeId::new();
    edge_repo
        .upsert(&make_test_edge(node_id, &tenant))
        .await
        .unwrap();
    let handler = build_prod_handler(
        edge_repo.clone(),
        registry.clone(),
        /* wire_edge */ false,
    )
    .with_edge_services(
        Arc::new(ConnectEdgeService::new(
            edge_repo.clone(),
            registry,
            envelope_verifier(),
        )),
        Arc::new(RotateEdgeKeyService::with_default_ttl(
            edge_repo,
            Arc::new(keyed_transit::KeyedTransit),
            EDGE_TOKEN_KEY.to_string(),
        )),
    )
    .with_controller_keys(Arc::new(UnreadableControllerKeys));

    let key = edge_signing_key();
    let public_key = key.verifying_key().to_bytes().to_vec();
    let nonce = vec![5u8; 32];
    let payload = RotateEdgeKeyInner {
        node_id: node_id.0.to_string(),
        new_public_key: public_key.clone(),
        nonce: nonce.clone(),
    }
    .encode_to_vec();
    let proof = RotateEdgeKeyService::rotation_challenge(&node_id, &public_key, &nonce);
    let renewed = handler
        .rotate_edge_key(Request::new(RotateEdgeKeyRequest {
            current_envelope: Some(SealNodeEnvelope {
                node_security_token: edge_token(node_id, &tenant).await,
                signature: key.sign(&payload).to_bytes().to_vec(),
                payload,
                issued_at_ms: 0,
                nonce: Vec::new(),
            }),
            new_public_key: public_key,
            signature_with_new_key: key.sign(&proof).to_bytes().to_vec(),
        }))
        .await
        .expect("a renewal needs no keys");
    assert!(
        renewed.metadata().get(CONTROLLER_KEYS_METADATA).is_none(),
        "no keys are offered that were not read"
    );
    assert!(
        !renewed.into_inner().node_security_token.is_empty(),
        "the edge has its new token"
    );
}

/// Regression: RotateEdgeKey returns `Status::failed_precondition` when
/// `with_edge_services` has NOT been called.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rotate_edge_key_returns_failed_precondition_without_edge_services() {
    let edge_repo: Arc<dyn EdgeDaemonRepository> = Arc::new(StubEdgeRepo::default());
    let registry = EdgeConnectionRegistry::new();

    let (url, _shutdown) =
        spawn_prod_handler_server(edge_repo, registry, /* wire_edge */ false).await;
    let channel = tonic::transport::Channel::from_shared(url)
        .unwrap()
        .connect()
        .await
        .expect("connect to in-process server");
    let mut client = NodeClusterServiceClient::new(channel);

    let req = RotateEdgeKeyRequest {
        current_envelope: None,
        new_public_key: vec![0; 32],
        signature_with_new_key: vec![0; 64],
    };
    let err = client
        .rotate_edge_key(tonic::Request::new(req))
        .await
        .expect_err("RotateEdgeKey must fail when edge services are not wired");
    assert_eq!(
        err.code(),
        tonic::Code::FailedPrecondition,
        "expected FailedPrecondition, got {err:?}"
    );
    assert_eq!(err.message(), "edge mode disabled on this node");
}

// ─────────────────────────────────────────────────────────────────────────────
// node_id strict-UUID contract regression coverage
//
// `NodeClusterServiceHandler::attest_node` / `challenge_node` parse `node_id`
// via `NodeId::from_string` → `Uuid::parse_str` and reject anything that
// isn't a UUID with `Status::invalid_argument`. Pinning the contract here
// prevents a future contributor from loosening the parse to accept arbitrary
// strings (which would re-enable the CLI bug where the operator's friendly
// name like "BEASTLY1" was sent verbatim as `node_id`).
// ─────────────────────────────────────────────────────────────────────────────

/// AttestNode rejects a non-UUID `node_id` with InvalidArgument before any
/// use-case dispatch. Operator-supplied display labels (Zaru "BEASTLY1",
/// auto-generated "edge-abc12345") are NOT identifiers and must not pass
/// the parse boundary.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attest_node_rejects_non_uuid_node_id() {
    let edge_repo: Arc<dyn EdgeDaemonRepository> = Arc::new(StubEdgeRepo::default());
    let registry = EdgeConnectionRegistry::new();
    let (url, _shutdown) =
        spawn_prod_handler_server(edge_repo, registry, /* wire_edge */ false).await;
    let channel = tonic::transport::Channel::from_shared(url)
        .unwrap()
        .connect()
        .await
        .expect("connect to in-process server");
    let mut client = NodeClusterServiceClient::new(channel);

    let req = AttestNodeRequest {
        node_id: "BEASTLY1".to_string(),
        role: ProtoNodeRole::Edge as i32,
        public_key: vec![0u8; 32],
        capabilities: Some(ProtoNodeCapabilities::default()),
        grpc_address: String::new(),
        enrolment_token: String::new(),
    };
    let err = client
        .attest_node(tonic::Request::new(req))
        .await
        .expect_err("AttestNode must reject a non-UUID node_id");
    assert_eq!(
        err.code(),
        tonic::Code::InvalidArgument,
        "expected InvalidArgument, got {err:?}"
    );
    assert!(
        err.message().contains("Invalid NodeId"),
        "error must surface 'Invalid NodeId', got: {}",
        err.message()
    );
}

/// ChallengeNode rejects a non-UUID `node_id` with InvalidArgument. Mirrors
/// the AttestNode guard — both handlers are gates on the same UUID contract
/// and the pair must never drift.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn challenge_node_rejects_non_uuid_node_id() {
    let edge_repo: Arc<dyn EdgeDaemonRepository> = Arc::new(StubEdgeRepo::default());
    let registry = EdgeConnectionRegistry::new();
    let (url, _shutdown) =
        spawn_prod_handler_server(edge_repo, registry, /* wire_edge */ false).await;
    let channel = tonic::transport::Channel::from_shared(url)
        .unwrap()
        .connect()
        .await
        .expect("connect to in-process server");
    let mut client = NodeClusterServiceClient::new(channel);

    let req = ChallengeNodeRequest {
        challenge_id: Uuid::new_v4().to_string(),
        node_id: "edge-abc12345".to_string(),
        challenge_signature: vec![0u8; 64],
        bootstrap_proof: None,
    };
    let err = client
        .challenge_node(tonic::Request::new(req))
        .await
        .expect_err("ChallengeNode must reject a non-UUID node_id");
    assert_eq!(
        err.code(),
        tonic::Code::InvalidArgument,
        "expected InvalidArgument, got {err:?}"
    );
    assert!(
        err.message().contains("Invalid node_id"),
        "error must surface 'Invalid node_id', got: {}",
        err.message()
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// NodeRole proto-to-domain mapping regression coverage
//
// `NodeClusterServiceHandler::attest_node` translates the inbound proto
// `NodeRole` to the domain enum before constructing `AppAttestNodeRequest`.
// Prior to this commit the `match` had explicit arms only for
// Controller / Worker / Hybrid; Edge, RelayCoordinator, and Unspecified all
// fell through `_ => DomainNodeRole::Worker`. That silently rewrote Edge to
// Worker, so the admission gate at `attest_node.rs:49-53` (which exempts
// Edge from the enrolment-token requirement per ADR-117) never saw the real
// role and rejected legitimate edge daemons with PermissionDenied.
//
// These tests pin all three paths: Edge passes the gate without an enrolment
// token, Worker still requires one, and Unspecified is rejected at the
// adapter boundary.
// ─────────────────────────────────────────────────────────────────────────────

mod node_role_mapping_stubs {
    //! Variant of `prod_handler_stubs` that swaps in working in-memory
    //! `NodeChallengeRepository` and `ClusterEnrolmentTokenRepository`
    //! implementations, so `AttestNodeUseCase::execute` can run end-to-end
    //! without panicking on a `NoOpChallengeRepo`.

    use async_trait::async_trait;
    use parking_lot::Mutex as ParkingMutex;
    use std::collections::HashMap;
    use std::sync::Arc;

    use aegis_orchestrator_core::application::cluster::{
        AttestNodeUseCase, ChallengeNodeUseCase, ForwardExecutionUseCase, HeartbeatUseCase,
        PushConfigUseCase, RegisterNodeUseCase, RouteExecutionUseCase, SyncConfigUseCase,
    };
    use aegis_orchestrator_core::domain::cluster::{
        ClusterEnrolmentTokenError, ClusterEnrolmentTokenRepository, NodeChallenge,
        NodeChallengeRepository, NodeClusterRepository,
    };
    use aegis_orchestrator_core::domain::shared_kernel::NodeId;

    use super::prod_handler_stubs;

    /// In-memory challenge repo: stores challenges in a `Mutex<HashMap>`.
    /// Required for the AttestNode happy-path tests because the use case
    /// calls `save_challenge` once admission passes.
    pub struct InMemoryChallengeRepo {
        pub saved: ParkingMutex<HashMap<uuid::Uuid, NodeChallenge>>,
    }

    impl Default for InMemoryChallengeRepo {
        fn default() -> Self {
            Self {
                saved: ParkingMutex::new(HashMap::new()),
            }
        }
    }

    #[async_trait]
    impl NodeChallengeRepository for InMemoryChallengeRepo {
        async fn save_challenge(&self, challenge: &NodeChallenge) -> anyhow::Result<()> {
            self.saved
                .lock()
                .insert(challenge.challenge_id, challenge.clone());
            Ok(())
        }
        async fn get_challenge(
            &self,
            challenge_id: &uuid::Uuid,
        ) -> anyhow::Result<Option<NodeChallenge>> {
            Ok(self.saved.lock().get(challenge_id).cloned())
        }
        async fn delete_challenge(&self, challenge_id: &uuid::Uuid) -> anyhow::Result<()> {
            self.saved.lock().remove(challenge_id);
            Ok(())
        }
        async fn delete_expired_challenges(&self) -> anyhow::Result<u64> {
            let mut saved = self.saved.lock();
            let before = saved.len();
            saved.retain(|_, c| !c.is_expired());
            Ok((before - saved.len()) as u64)
        }
        async fn count_pending_challenges(
            &self,
            node_id: &NodeId,
        ) -> anyhow::Result<aegis_orchestrator_core::domain::cluster::PendingChallengeCounts>
        {
            let saved = self.saved.lock();
            let live = saved.values().filter(|c| !c.is_expired());
            Ok(
                aegis_orchestrator_core::domain::cluster::PendingChallengeCounts {
                    for_node: live.clone().filter(|c| &c.node_id == node_id).count() as u64,
                    total: live.count() as u64,
                },
            )
        }
    }

    /// In-memory enrolment-token repo. Only the AttestNode Worker-path test
    /// invokes it indirectly; the empty-token branch in the use case
    /// short-circuits before touching this repo so `redeem` always returns
    /// `NotFound`.
    pub struct InMemoryEnrolmentRepo;

    #[async_trait]
    impl ClusterEnrolmentTokenRepository for InMemoryEnrolmentRepo {
        async fn redeem(
            &self,
            _token: &str,
            _presented_node_id: &NodeId,
            _presented_role: aegis_orchestrator_core::domain::cluster::NodeRole,
        ) -> Result<NodeId, ClusterEnrolmentTokenError> {
            Err(ClusterEnrolmentTokenError::NotFound)
        }
    }

    /// Aggregate of cluster use cases plus the underlying in-memory challenge
    /// repo handle, returned from `build_use_cases_with_real_attest`. Modeled
    /// as a struct rather than a tuple to keep clippy's `type_complexity`
    /// lint happy.
    pub struct RealAttestUseCases {
        pub attest_uc: Arc<AttestNodeUseCase>,
        pub challenge_uc: Arc<ChallengeNodeUseCase>,
        pub register_uc: Arc<RegisterNodeUseCase>,
        pub heartbeat_uc: Arc<HeartbeatUseCase>,
        pub route_uc: Arc<RouteExecutionUseCase>,
        pub forward_uc: Arc<ForwardExecutionUseCase>,
        pub sync_config_uc: Arc<SyncConfigUseCase>,
        pub push_config_uc: Arc<PushConfigUseCase>,
        pub cluster_repo: Arc<dyn NodeClusterRepository>,
        pub challenge_repo: Arc<InMemoryChallengeRepo>,
    }

    /// Build a fully-wired bundle of cluster use cases where AttestNode has
    /// a working challenge repo + enrolment-token repo. Other use cases keep
    /// the no-op stubs from `prod_handler_stubs` since they are never
    /// reached by the NodeRole-mapping tests.
    pub fn build_use_cases_with_real_attest() -> RealAttestUseCases {
        use aegis_orchestrator_core::domain::cluster::{
            ConfigLayerRepository, NodeRegistryRepository, NodeRouter,
        };
        use aegis_orchestrator_core::domain::secrets::SecretStore;

        let cluster_repo: Arc<dyn NodeClusterRepository> =
            Arc::new(prod_handler_stubs::NoOpClusterRepo);
        let challenge_repo_concrete: Arc<InMemoryChallengeRepo> =
            Arc::new(InMemoryChallengeRepo::default());
        let challenge_repo: Arc<dyn NodeChallengeRepository> = challenge_repo_concrete.clone();
        let enrolment_token_repo: Arc<dyn ClusterEnrolmentTokenRepository> =
            Arc::new(InMemoryEnrolmentRepo);
        let registry_repo: Arc<dyn NodeRegistryRepository> =
            Arc::new(prod_handler_stubs::NoOpRegistryRepo);
        let router: Arc<dyn NodeRouter> = Arc::new(prod_handler_stubs::NoOpRouter);
        let config_repo: Arc<dyn ConfigLayerRepository> =
            Arc::new(prod_handler_stubs::NoOpConfigRepo);
        let secret_store: Arc<dyn SecretStore> = Arc::new(prod_handler_stubs::NoOpSecretStore);
        let controller_node_id = NodeId::new();

        let attest_uc = Arc::new(AttestNodeUseCase::new(
            challenge_repo.clone(),
            enrolment_token_repo,
            cluster_repo.clone(),
            registry_repo.clone(),
        ));
        let challenge_uc = Arc::new(ChallengeNodeUseCase::new(
            challenge_repo,
            cluster_repo.clone(),
            registry_repo.clone(),
            secret_store,
            "edge-enrollment-token".to_string(),
        ));
        let register_uc = Arc::new(RegisterNodeUseCase::new(
            cluster_repo.clone(),
            registry_repo,
            controller_node_id,
        ));
        let heartbeat_uc = Arc::new(HeartbeatUseCase::new(cluster_repo.clone()));
        let route_uc = Arc::new(RouteExecutionUseCase::new(
            cluster_repo.clone(),
            router,
            controller_node_id,
        ));
        let exec_svc: Arc<dyn aegis_orchestrator_core::application::execution::ExecutionService> =
            Arc::new(prod_handler_stubs::NoOpExecutionService);
        let forward_uc = Arc::new(ForwardExecutionUseCase::new(exec_svc));
        let sync_config_uc = Arc::new(SyncConfigUseCase::new(
            Arc::new(prod_handler_stubs::NoOpConfigRepo),
            cluster_repo.clone(),
        ));
        let push_config_uc = Arc::new(PushConfigUseCase::new(config_repo));

        RealAttestUseCases {
            attest_uc,
            challenge_uc,
            register_uc,
            heartbeat_uc,
            route_uc,
            forward_uc,
            sync_config_uc,
            push_config_uc,
            cluster_repo,
            challenge_repo: challenge_repo_concrete,
        }
    }
}

/// Build a `NodeClusterServiceHandler` with a real in-memory challenge repo
/// behind `AttestNodeUseCase`. Returns the handler plus a handle to the
/// challenge repo so tests can assert on persisted challenges.
fn build_handler_with_real_attest() -> (
    aegis_orchestrator_core::infrastructure::cluster::grpc_server::NodeClusterServiceHandler,
    Arc<node_role_mapping_stubs::InMemoryChallengeRepo>,
) {
    use aegis_orchestrator_core::infrastructure::cluster::grpc_server::NodeClusterServiceHandler;

    let bundle = node_role_mapping_stubs::build_use_cases_with_real_attest();

    let handler = NodeClusterServiceHandler::new(
        bundle.attest_uc,
        bundle.challenge_uc,
        bundle.register_uc,
        bundle.heartbeat_uc,
        bundle.route_uc,
        Some(bundle.forward_uc),
        bundle.sync_config_uc,
        bundle.push_config_uc,
        bundle.cluster_repo,
        envelope_verifier(),
    );
    (handler, bundle.challenge_repo)
}

async fn spawn_attest_server() -> (
    String,
    tokio::sync::oneshot::Sender<()>,
    Arc<node_role_mapping_stubs::InMemoryChallengeRepo>,
) {
    use aegis_orchestrator_core::infrastructure::aegis_cluster_proto::node_cluster_service_server::NodeClusterServiceServer;

    let (handler, challenge_repo) = build_handler_with_real_attest();
    let listener = match TcpListener::bind("127.0.0.1:0").await {
        Ok(l) => l,
        Err(v4_err) => match TcpListener::bind("[::1]:0").await {
            Ok(l) => l,
            Err(v6_err) => panic!("failed to bind 127.0.0.1:0 ({v4_err}) and [::1]:0 ({v6_err})"),
        },
    };
    let addr: SocketAddr = listener.local_addr().expect("local_addr");
    let url = format!("http://{addr}");
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let incoming = TcpListenerStream::new(listener);
        let _ = Server::builder()
            .add_service(NodeClusterServiceServer::new(handler))
            .serve_with_incoming_shutdown(incoming, async {
                let _ = rx.await;
            })
            .await;
    });
    (url, tx, challenge_repo)
}

/// Regression: an Edge daemon hitting `AttestNode` with an empty
/// enrolment_token must NOT be rejected by the cluster admission gate. Prior
/// to this commit, `grpc_server.rs:197-208` translated proto NodeRole::Edge
/// to DomainNodeRole::Worker via a catch-all arm; the admission gate at
/// `attest_node.rs:49-53` exempts Edge but never saw the real role and
/// rejected the request with PermissionDenied.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attest_node_accepts_edge_role_without_enrolment_token() {
    let (url, _shutdown, challenge_repo) = spawn_attest_server().await;
    let channel = tonic::transport::Channel::from_shared(url)
        .unwrap()
        .connect()
        .await
        .expect("connect to in-process server");
    let mut client = NodeClusterServiceClient::new(channel);

    let node_id = NodeId::new();
    let req = AttestNodeRequest {
        node_id: node_id.0.to_string(),
        role: ProtoNodeRole::Edge as i32,
        public_key: vec![0u8; 32],
        capabilities: Some(ProtoNodeCapabilities::default()),
        grpc_address: String::new(),
        enrolment_token: String::new(),
    };
    let resp = client
        .attest_node(tonic::Request::new(req))
        .await
        .expect("Edge attest must succeed without enrolment_token");
    let inner = resp.into_inner();
    assert_eq!(
        inner.challenge_nonce.len(),
        32,
        "challenge_nonce must be 32 bytes (two UUIDv4 concatenated)"
    );
    assert!(
        !challenge_repo.saved.lock().is_empty(),
        "AttestNode must persist a challenge for Edge role"
    );
}

/// ITEM-23 (ADR-059 §2.2): `AttestNode` is public and unauthenticated for
/// the Edge role. Past the per-node cap of unredeemed challenges it must
/// answer `ResourceExhausted` (not `Internal`) and persist no row.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attest_node_edge_past_challenge_cap_is_resource_exhausted() {
    let (url, _shutdown, challenge_repo) = spawn_attest_server().await;
    let channel = tonic::transport::Channel::from_shared(url)
        .unwrap()
        .connect()
        .await
        .expect("connect to in-process server");
    let mut client = NodeClusterServiceClient::new(channel);

    let node_id = NodeId::new();
    let req = || AttestNodeRequest {
        node_id: node_id.0.to_string(),
        role: ProtoNodeRole::Edge as i32,
        public_key: vec![0u8; 32],
        capabilities: Some(ProtoNodeCapabilities::default()),
        grpc_address: String::new(),
        enrolment_token: String::new(),
    };
    for i in 0..5 {
        client
            .attest_node(tonic::Request::new(req()))
            .await
            .unwrap_or_else(|s| panic!("attest {} within the cap must succeed: {s}", i + 1));
    }
    let status = client
        .attest_node(tonic::Request::new(req()))
        .await
        .expect_err("a sixth unredeemed Edge challenge for one node must be refused");
    assert_eq!(
        status.code(),
        tonic::Code::ResourceExhausted,
        "unexpected status: {status}"
    );
    assert_eq!(
        challenge_repo.saved.lock().len(),
        5,
        "a refused attest must not persist a challenge"
    );
}

/// A field past its limit is the caller's mistake: `InvalidArgument`, and no
/// row.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attest_node_field_past_its_limit_is_invalid_argument() {
    let (url, _shutdown, challenge_repo) = spawn_attest_server().await;
    let channel = tonic::transport::Channel::from_shared(url)
        .unwrap()
        .connect()
        .await
        .expect("connect to in-process server");
    let mut client = NodeClusterServiceClient::new(channel);

    let req = AttestNodeRequest {
        node_id: NodeId::new().0.to_string(),
        role: ProtoNodeRole::Edge as i32,
        public_key: vec![0u8; 32],
        capabilities: Some(ProtoNodeCapabilities::default()),
        grpc_address: "a".repeat(301),
        enrolment_token: String::new(),
    };
    let status = client
        .attest_node(tonic::Request::new(req))
        .await
        .expect_err("an address past its limit must be refused");
    assert_eq!(
        status.code(),
        tonic::Code::InvalidArgument,
        "unexpected status: {status}"
    );
    assert!(challenge_repo.saved.lock().is_empty());
}

/// Regression: pins the worker admission gate. A Worker-role attest with an
/// empty enrolment_token must surface `PermissionDenied("missing
/// enrolment_token")`. Prior to the inbound-mapping fix this path was
/// already correct; the test exists to ensure the gate stays in place after
/// the fix and that fixing the Edge mapping did not loosen the Worker path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attest_node_rejects_worker_role_without_enrolment_token() {
    let (url, _shutdown, _challenge_repo) = spawn_attest_server().await;
    let channel = tonic::transport::Channel::from_shared(url)
        .unwrap()
        .connect()
        .await
        .expect("connect to in-process server");
    let mut client = NodeClusterServiceClient::new(channel);

    let node_id = NodeId::new();
    let req = AttestNodeRequest {
        node_id: node_id.0.to_string(),
        role: ProtoNodeRole::Worker as i32,
        public_key: vec![0u8; 32],
        capabilities: Some(ProtoNodeCapabilities::default()),
        grpc_address: String::new(),
        enrolment_token: String::new(),
    };
    let err = client
        .attest_node(tonic::Request::new(req))
        .await
        .expect_err("Worker attest must reject empty enrolment_token");
    assert_eq!(
        err.code(),
        tonic::Code::PermissionDenied,
        "expected PermissionDenied, got {err:?}"
    );
    assert!(
        err.message().contains("missing enrolment_token"),
        "error must surface 'missing enrolment_token', got: {}",
        err.message()
    );
}

/// Regression: the gRPC adapter must reject `NodeRole::Unspecified` at the
/// proto-to-domain mapping boundary with InvalidArgument. Replaces the
/// pre-fix silent fallback that mapped Unspecified to DomainNodeRole::Worker.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attest_node_rejects_unspecified_role() {
    let (url, _shutdown, _challenge_repo) = spawn_attest_server().await;
    let channel = tonic::transport::Channel::from_shared(url)
        .unwrap()
        .connect()
        .await
        .expect("connect to in-process server");
    let mut client = NodeClusterServiceClient::new(channel);

    let node_id = NodeId::new();
    let req = AttestNodeRequest {
        node_id: node_id.0.to_string(),
        role: ProtoNodeRole::Unspecified as i32,
        public_key: vec![0u8; 32],
        capabilities: Some(ProtoNodeCapabilities::default()),
        grpc_address: String::new(),
        enrolment_token: String::new(),
    };
    let err = client
        .attest_node(tonic::Request::new(req))
        .await
        .expect_err("Unspecified role must be rejected at the adapter boundary");
    assert_eq!(
        err.code(),
        tonic::Code::InvalidArgument,
        "expected InvalidArgument, got {err:?}"
    );
    assert!(
        err.message().contains("invalid NodeRole"),
        "error must surface 'invalid NodeRole', got: {}",
        err.message()
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// aegis-architecture ITEM-76 (ADR-059 §2.2, §8): a dedicated worker's token
// refresh, driven through the worker's own client against the production
// `NodeClusterServiceHandler`.
//
// The worker refreshes its `NodeSecurityToken` before it expires by attesting
// again. It used to re-present its single-use enrolment token, which was
// redeemed at admission, so the controller refused the refresh and the worker
// dropped out of the cluster an hour after it joined. The worker now calls
// `NodeClusterClient::refresh_token`, which presents no enrolment token and
// signs the challenge with the node key the controller pinned on its peer
// row at admission. These tests admit a worker the production way (AttestNode
// redeems the token, ChallengeNode pins the key), then refresh it: the refresh
// is accepted by the pinned key alone, redeems nothing, and a worker with no
// peer row (deregistered, or never admitted) is refused for want of a token.
// ─────────────────────────────────────────────────────────────────────────────

/// zaru ITEM-2138: what the server answers an edge that enrols or renews, over
/// the wire, with the production handler and its use cases.
mod key_statement_in_answers {
    use super::carbon_forge_support::{SEAL_ISSUER, SEAL_PRIVATE_PEM};
    use super::*;
    use aegis_orchestrator_core::application::cluster::ChallengeNodeUseCase;
    use aegis_orchestrator_core::application::edge::dispatch_to_edge::DispatchToEdgeService;
    use aegis_orchestrator_core::application::edge::enroll_edge::EnrollEdgeService;
    use aegis_orchestrator_core::application::edge::rotate_edge_key::RotateEdgeKeyService;
    use aegis_orchestrator_core::domain::edge::{
        EnrollmentTokenClaims, EnrollmentTokenError, EnrollmentTokenRepository,
    };
    use aegis_orchestrator_core::domain::edge_enrollment::MachineChoice;
    use aegis_orchestrator_core::domain::node_config::SealConfig;
    use aegis_orchestrator_core::infrastructure::aegis_cluster_proto::{
        challenge_node_request::BootstrapProof, RotateEdgeKeyInner,
    };
    use aegis_orchestrator_core::infrastructure::cluster::grpc_server::NodeClusterServiceHandler;
    use aegis_orchestrator_core::infrastructure::edge::command_seal::{
        EdgeCommandSigner, CONTROLLER_KEYS_METADATA, CONTROLLER_KEY_STATEMENT_METADATA,
    };
    use aegis_orchestrator_core::infrastructure::edge::ControllerKeys;
    use aegis_orchestrator_core::infrastructure::seal::key_statement::take_key_statement;
    use aegis_orchestrator_core::infrastructure::seal::signature::SecurityTokenIssuer;
    use base64::Engine;
    use ed25519_dalek::Signer;
    use prost::Message;
    use tonic::metadata::MetadataMap;

    const ENROLMENT_ISSUER: &str = "https://relay.example.test";

    fn signer() -> EdgeCommandSigner {
        let issuer =
            SecurityTokenIssuer::new(SEAL_PRIVATE_PEM, SEAL_ISSUER, &SealConfig::default())
                .expect("the test SEAL key");
        EdgeCommandSigner::new(Arc::new(issuer))
    }

    /// What a relay reads from core.
    struct ReadFromCore(EdgeCommandSigner);

    #[async_trait]
    impl ControllerKeys for ReadFromCore {
        async fn document(&self) -> anyhow::Result<String> {
            Ok(self.0.pinned_keys_document())
        }
        async fn statement(&self) -> anyhow::Result<Option<String>> {
            self.0
                .key_statement(Utc::now().timestamp())
                .await
                .map(Some)
        }
    }

    struct AnyEnrolmentToken;

    #[async_trait]
    impl EnrollmentTokenRepository for AnyEnrolmentToken {
        async fn redeem(
            &self,
            _: Uuid,
            _: &TenantId,
            _: &str,
            _: chrono::DateTime<Utc>,
        ) -> Result<(), EnrollmentTokenError> {
            Ok(())
        }
    }

    /// The handler of a node that serves edges, before it is given any keys.
    fn handler() -> (NodeClusterServiceHandler, Arc<dyn EdgeDaemonRepository>) {
        let transit = Arc::new(keyed_transit::KeyedTransit);
        let edge_repo: Arc<dyn EdgeDaemonRepository> = Arc::new(StubEdgeRepo::default());
        let bundle = node_role_mapping_stubs::build_use_cases_with_real_attest();
        let challenge = ChallengeNodeUseCase::new(
            bundle.challenge_repo,
            bundle.cluster_repo.clone(),
            Arc::new(prod_handler_stubs::NoOpRegistryRepo),
            transit.clone(),
            EDGE_TOKEN_KEY.to_string(),
        )
        .with_enroll_edge_service(Arc::new(EnrollEdgeService::new(
            edge_repo.clone(),
            Arc::new(AnyEnrolmentToken),
            transit.clone(),
            EDGE_TOKEN_KEY.to_string(),
            ENROLMENT_ISSUER.to_string(),
        )));
        let handler = NodeClusterServiceHandler::new(
            bundle.attest_uc,
            Arc::new(challenge),
            bundle.register_uc,
            bundle.heartbeat_uc,
            bundle.route_uc,
            Some(bundle.forward_uc),
            bundle.sync_config_uc,
            bundle.push_config_uc,
            bundle.cluster_repo,
            envelope_verifier(),
        )
        .with_edge_services(
            Arc::new(ConnectEdgeService::new(
                edge_repo.clone(),
                EdgeConnectionRegistry::new(),
                envelope_verifier(),
            )),
            Arc::new(RotateEdgeKeyService::with_default_ttl(
                edge_repo.clone(),
                transit,
                EDGE_TOKEN_KEY.to_string(),
            )),
        );
        (handler, edge_repo)
    }

    async fn enrolment_token() -> String {
        let now = Utc::now().timestamp();
        NodeTokenIssuer::new(
            Arc::new(keyed_transit::KeyedTransit),
            EDGE_TOKEN_KEY.to_string(),
        )
        .issue(&EnrollmentTokenClaims {
            tid: "tenant-a".to_string(),
            sub: "an edge".to_string(),
            jti: Uuid::new_v4(),
            exp: now + 600,
            nbf: now - 60,
            aud: "edge-enrollment".to_string(),
            iss: ENROLMENT_ISSUER.to_string(),
            cep: "relay.example.test:443".to_string(),
            issued_by: None,
            machine: MachineChoice::default(),
        })
        .await
        .expect("issue the enrolment token")
    }

    /// The metadata an edge gets with its enrolment and with its renewal.
    async fn enrol_and_renew(handler: NodeClusterServiceHandler) -> [MetadataMap; 2] {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("local_addr"));
        let (_shutdown, stopped) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let _ = Server::builder()
                .add_service(NodeClusterServiceServer::new(handler))
                .serve_with_incoming_shutdown(TcpListenerStream::new(listener), async {
                    let _ = stopped.await;
                })
                .await;
        });
        let mut client = NodeClusterServiceClient::connect(url)
            .await
            .expect("connect to in-process server");

        let key = edge_signing_key();
        let public_key = key.verifying_key().to_bytes().to_vec();
        let node_id = NodeId::new();
        let challenge = client
            .attest_node(Request::new(AttestNodeRequest {
                node_id: node_id.0.to_string(),
                role: ProtoNodeRole::Edge as i32,
                public_key: public_key.clone(),
                capabilities: Some(ProtoNodeCapabilities::default()),
                grpc_address: String::new(),
                enrolment_token: String::new(),
            }))
            .await
            .expect("AttestNode")
            .into_inner();
        let enrolled = client
            .challenge_node(Request::new(ChallengeNodeRequest {
                challenge_id: challenge.challenge_id,
                node_id: node_id.0.to_string(),
                challenge_signature: key.sign(&challenge.challenge_nonce).to_bytes().to_vec(),
                bootstrap_proof: Some(BootstrapProof::EnrollmentToken(enrolment_token().await)),
            }))
            .await
            .expect("ChallengeNode");
        let enrolment = enrolled.metadata().clone();

        let nonce = vec![5u8; 32];
        let payload = RotateEdgeKeyInner {
            node_id: node_id.0.to_string(),
            new_public_key: public_key.clone(),
            nonce: nonce.clone(),
        }
        .encode_to_vec();
        let proof = RotateEdgeKeyService::rotation_challenge(&node_id, &public_key, &nonce);
        let renewed = client
            .rotate_edge_key(Request::new(RotateEdgeKeyRequest {
                current_envelope: Some(SealNodeEnvelope {
                    node_security_token: enrolled.into_inner().node_security_token,
                    signature: key.sign(&payload).to_bytes().to_vec(),
                    payload,
                    issued_at_ms: 0,
                    nonce: Vec::new(),
                }),
                new_public_key: public_key,
                signature_with_new_key: key.sign(&proof).to_bytes().to_vec(),
            }))
            .await
            .expect("RotateEdgeKey");
        [enrolment, renewed.metadata().clone()]
    }

    /// Each answer carries the keys and a statement that those keys verify.
    fn assert_stated(answers: [MetadataMap; 2]) {
        for (answer, metadata) in ["ChallengeNode", "RotateEdgeKey"].iter().zip(answers) {
            let sent = |name: &str| {
                metadata
                    .get(name)
                    .unwrap_or_else(|| panic!("{answer} carries no {name}"))
                    .to_str()
                    .unwrap()
                    .to_string()
            };
            let keys = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(sent(CONTROLLER_KEYS_METADATA))
                .unwrap();
            let keys = String::from_utf8(keys).unwrap();
            assert_eq!(keys, signer().pinned_keys_document(), "{answer}");
            let statement = sent(CONTROLLER_KEY_STATEMENT_METADATA);
            take_key_statement(&keys, &statement, Utc::now().timestamp())
                .unwrap_or_else(|e| panic!("the statement {answer} carries: {e}"));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn core_states_its_keys_at_enrolment_and_at_renewal() {
        let (handler, edge_repo) = handler();
        let dispatch = DispatchToEdgeService::new(edge_repo, EdgeConnectionRegistry::new());
        dispatch.set_command_signer(Arc::new(signer()));
        assert_stated(enrol_and_renew(handler.with_edge_dispatch(Arc::new(dispatch))).await);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_relay_passes_the_statement_on_at_enrolment_and_at_renewal() {
        let (handler, _) = handler();
        let handler = handler.with_controller_keys(Arc::new(ReadFromCore(signer())));
        assert_stated(enrol_and_renew(handler).await);
    }
}

mod worker_token_refresh {
    use std::collections::HashMap;
    use std::net::SocketAddr;
    use std::sync::Arc;

    use async_trait::async_trait;
    use parking_lot::Mutex;
    use tokio::net::TcpListener;
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::transport::Server;

    use aegis_orchestrator_core::application::cluster::{
        AttestNodeUseCase, ChallengeNodeUseCase, ForwardExecutionUseCase, HeartbeatUseCase,
        PushConfigUseCase, RegisterNodeUseCase, RouteExecutionRequest, RouteExecutionUseCase,
        SyncConfigUseCase,
    };
    use aegis_orchestrator_core::domain::agent::AgentId;
    use aegis_orchestrator_core::domain::cluster::{
        ClusterEnrolmentTokenError, ClusterEnrolmentTokenRepository, NodeCapabilityAdvertisement,
        NodeChallengeRepository, NodeClusterRepository, NodePeer, NodePeerStatus, NodeRole,
        NodeSecurityToken, ResourceSnapshot,
    };
    use aegis_orchestrator_core::domain::execution::ExecutionId;
    use aegis_orchestrator_core::domain::shared_kernel::{NodeId, TenantId};
    use aegis_orchestrator_core::infrastructure::aegis_cluster_proto::{
        node_cluster_service_server::NodeClusterServiceServer,
        NodeCapabilities as ProtoNodeCapabilities, NodeRole as ProtoNodeRole,
    };
    use aegis_orchestrator_core::infrastructure::cluster::{
        NodeClusterClient, NodeClusterServiceHandler, RoundRobinNodeRouter,
    };

    use super::node_role_mapping_stubs::InMemoryChallengeRepo;
    use super::{envelope_verifier, keyed_transit, prod_handler_stubs, EDGE_TOKEN_KEY};

    const ADMISSION_TOKEN: &str = "worker-admission-token";
    const WORKER_ADDRESS: &str = "127.0.0.1:50057";

    /// The controller's peer rows: `ChallengeNode` pins each admitted
    /// node's key here and `AttestNode` reads it back on a refresh.
    #[derive(Default)]
    struct PeerRows {
        peers: Mutex<Vec<NodePeer>>,
    }

    impl PeerRows {
        fn pinned_key(&self, node_id: &NodeId) -> Option<Vec<u8>> {
            self.peers
                .lock()
                .iter()
                .find(|p| &p.node_id == node_id)
                .map(|p| p.public_key.clone())
        }

        fn set_status(&self, node_id: &NodeId, status: NodePeerStatus) {
            for peer in self.peers.lock().iter_mut() {
                if &peer.node_id == node_id {
                    peer.status = status;
                }
            }
        }
    }

    #[async_trait]
    impl NodeClusterRepository for PeerRows {
        async fn upsert_peer(&self, peer: &NodePeer) -> anyhow::Result<()> {
            let mut peers = self.peers.lock();
            peers.retain(|p| p.node_id != peer.node_id);
            peers.push(peer.clone());
            Ok(())
        }
        async fn find_peer(&self, node_id: &NodeId) -> anyhow::Result<Option<NodePeer>> {
            Ok(self
                .peers
                .lock()
                .iter()
                .find(|p| &p.node_id == node_id)
                .cloned())
        }
        async fn list_peers_by_status(
            &self,
            status: NodePeerStatus,
        ) -> anyhow::Result<Vec<NodePeer>> {
            let peers = self.peers.lock();
            Ok(peers
                .iter()
                .filter(|p| p.status == status)
                .cloned()
                .collect())
        }
        async fn record_heartbeat(
            &self,
            _node_id: &NodeId,
            _snapshot: ResourceSnapshot,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn mark_unhealthy(
            &self,
            _: &NodeId,
            _: aegis_orchestrator_core::domain::cluster_membership::DutyFence,
        ) -> anyhow::Result<bool> {
            Ok(false)
        }
        async fn start_drain(&self, _node_id: &NodeId) -> anyhow::Result<()> {
            Ok(())
        }
        async fn deregister(&self, node_id: &NodeId, _reason: &str) -> anyhow::Result<()> {
            self.peers.lock().retain(|p| &p.node_id != node_id);
            Ok(())
        }
        async fn get_config_version(&self, _node_id: &NodeId) -> anyhow::Result<Option<String>> {
            Ok(None)
        }
        async fn record_config_version(
            &self,
            _node_id: &NodeId,
            _hash: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn list_all_peers(&self) -> anyhow::Result<Vec<NodePeer>> {
            Ok(self.peers.lock().clone())
        }
        async fn count_by_status(&self) -> anyhow::Result<HashMap<NodePeerStatus, usize>> {
            Ok(HashMap::new())
        }
    }

    /// One single-use admission token bound to one node, recording every
    /// token the controller tried to redeem.
    struct SingleUseAdmissionToken {
        bound_node: NodeId,
        redeemed: Mutex<bool>,
        presented: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl ClusterEnrolmentTokenRepository for SingleUseAdmissionToken {
        async fn redeem(
            &self,
            token: &str,
            presented_node_id: &NodeId,
            _presented_role: NodeRole,
        ) -> Result<NodeId, ClusterEnrolmentTokenError> {
            self.presented.lock().push(token.to_string());
            let mut redeemed = self.redeemed.lock();
            if token != ADMISSION_TOKEN || *redeemed || presented_node_id != &self.bound_node {
                return Err(ClusterEnrolmentTokenError::NotFound);
            }
            *redeemed = true;
            Ok(self.bound_node)
        }
    }

    struct Controller {
        url: String,
        peers: Arc<PeerRows>,
        admission: Arc<SingleUseAdmissionToken>,
        _shutdown: tokio::sync::oneshot::Sender<()>,
    }

    /// Serves the production handler with real `AttestNode` and
    /// `ChallengeNode` use cases over the in-memory peer rows, a Transit
    /// stand-in that signs, and one admission token bound to `worker`.
    async fn spawn_controller(worker: NodeId) -> Controller {
        let peers = Arc::new(PeerRows::default());
        let admission = Arc::new(SingleUseAdmissionToken {
            bound_node: worker,
            redeemed: Mutex::new(false),
            presented: Mutex::new(Vec::new()),
        });
        let cluster_repo: Arc<dyn NodeClusterRepository> = peers.clone();
        let challenge_repo: Arc<dyn NodeChallengeRepository> =
            Arc::new(InMemoryChallengeRepo::default());
        let controller_node_id = NodeId::new();

        let attest_uc = Arc::new(AttestNodeUseCase::new(
            challenge_repo.clone(),
            admission.clone(),
            cluster_repo.clone(),
            Arc::new(prod_handler_stubs::NoOpRegistryRepo),
        ));
        let challenge_uc = Arc::new(ChallengeNodeUseCase::new(
            challenge_repo,
            cluster_repo.clone(),
            Arc::new(prod_handler_stubs::NoOpRegistryRepo),
            Arc::new(keyed_transit::KeyedTransit),
            EDGE_TOKEN_KEY.to_string(),
        ));
        let register_uc = Arc::new(RegisterNodeUseCase::new(
            cluster_repo.clone(),
            Arc::new(prod_handler_stubs::NoOpRegistryRepo),
            controller_node_id,
        ));
        let heartbeat_uc = Arc::new(HeartbeatUseCase::new(cluster_repo.clone()));
        let route_uc = Arc::new(RouteExecutionUseCase::new(
            cluster_repo.clone(),
            Arc::new(prod_handler_stubs::NoOpRouter),
            controller_node_id,
        ));
        let forward_uc = Arc::new(ForwardExecutionUseCase::new(Arc::new(
            prod_handler_stubs::NoOpExecutionService,
        )));
        let sync_config_uc = Arc::new(SyncConfigUseCase::new(
            Arc::new(prod_handler_stubs::NoOpConfigRepo),
            cluster_repo.clone(),
        ));
        let push_config_uc = Arc::new(PushConfigUseCase::new(Arc::new(
            prod_handler_stubs::NoOpConfigRepo,
        )));
        let handler = NodeClusterServiceHandler::new(
            attest_uc,
            challenge_uc,
            register_uc,
            heartbeat_uc,
            route_uc,
            Some(forward_uc),
            sync_config_uc,
            push_config_uc,
            cluster_repo,
            envelope_verifier(),
        );

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind 127.0.0.1:0");
        let addr: SocketAddr = listener.local_addr().expect("local_addr");
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let _ = Server::builder()
                .add_service(NodeClusterServiceServer::new(handler))
                .serve_with_incoming_shutdown(TcpListenerStream::new(listener), async {
                    let _ = rx.await;
                })
                .await;
        });
        Controller {
            url: format!("http://{addr}"),
            peers,
            admission,
            _shutdown: tx,
        }
    }

    fn worker_key(seed: u8) -> Arc<ed25519_dalek::SigningKey> {
        Arc::new(ed25519_dalek::SigningKey::from_bytes(&[seed; 32]))
    }

    async fn connected_client(
        controller: &Controller,
        key: Arc<ed25519_dalek::SigningKey>,
        node_id: NodeId,
    ) -> NodeClusterClient {
        let mut client = NodeClusterClient::new(controller.url.clone(), key, node_id);
        client.connect().await.expect("connect to the controller");
        client
    }

    /// Admits `node_id` as a dedicated worker the way `WorkerLifecycle::run`
    /// does on startup: AttestNode with the admission token, then
    /// ChallengeNode, which pins `key` on the node's peer row.
    async fn admit(client: &mut NodeClusterClient, key: &ed25519_dalek::SigningKey) {
        client
            .attest_and_challenge(
                ProtoNodeRole::Worker as i32,
                key.verifying_key().to_bytes().to_vec(),
                ProtoNodeCapabilities::default(),
                WORKER_ADDRESS.to_string(),
                ADMISSION_TOKEN.to_string(),
            )
            .await
            .expect("admission with the unredeemed token must succeed");
    }

    /// ITEM-76: an admitted worker's refresh presents no enrolment token,
    /// is challenged against the key pinned at its admission, and is
    /// accepted with a fresh `NodeSecurityToken` for the same node and role.
    /// Nothing is redeemed: the admission token was spent once, at
    /// admission. The same node id under another key is not refreshed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn admitted_worker_refreshes_by_its_pinned_key_without_an_enrolment_token() {
        let node_id = NodeId::new();
        let controller = spawn_controller(node_id).await;
        let key = worker_key(11);
        let mut worker = connected_client(&controller, key.clone(), node_id).await;
        admit(&mut worker, &key).await;
        let pinned = key.verifying_key().to_bytes().to_vec();
        assert_eq!(
            controller.peers.pinned_key(&node_id),
            Some(pinned.clone()),
            "ChallengeNode must pin the worker's key at admission"
        );

        let refreshed = worker
            .refresh_token(
                ProtoNodeRole::Worker as i32,
                ProtoNodeCapabilities::default(),
                WORKER_ADDRESS.to_string(),
            )
            .await
            .expect("an admitted worker's refresh must be accepted by its pinned key");

        let claims = NodeSecurityToken(refreshed.as_str().into())
            .claims()
            .expect("the refreshed token must decode");
        assert_eq!(claims.node_id, node_id, "refreshed token names the worker");
        assert_eq!(
            claims.role,
            NodeRole::Worker,
            "refreshed token keeps the role"
        );
        assert!(
            worker.token_expires_at().await.is_some(),
            "the worker must hold the refreshed token"
        );
        assert_eq!(
            *controller.admission.presented.lock(),
            vec![ADMISSION_TOKEN.to_string()],
            "only the admission may present a token; the refresh must present none"
        );
        assert_eq!(
            controller.peers.pinned_key(&node_id),
            Some(pinned),
            "a refresh must not change the pinned key"
        );

        let impostor_key = worker_key(12);
        let mut impostor = connected_client(&controller, impostor_key, node_id).await;
        let err = impostor
            .refresh_token(
                ProtoNodeRole::Worker as i32,
                ProtoNodeCapabilities::default(),
                WORKER_ADDRESS.to_string(),
            )
            .await
            .expect_err("a refresh signed by a key other than the pinned one must be refused");
        assert!(
            format!("{err:#}").contains("missing enrolment_token"),
            "another key is a new admission and needs a token, got: {err:#}"
        );
    }

    /// Whether the controller's router gives `node_id` work now.
    async fn is_given_work(controller: &Controller, node_id: NodeId) -> bool {
        RouteExecutionUseCase::new(
            controller.peers.clone(),
            Arc::new(RoundRobinNodeRouter::new()),
            NodeId::new(),
        )
        .execute(RouteExecutionRequest {
            execution_id: ExecutionId::new(),
            agent_id: AgentId::new(),
            required_capabilities: NodeCapabilityAdvertisement::default(),
            preferred_tags: vec![],
            tenant_id: TenantId::consumer(),
        })
        .await
        .is_ok_and(|route| route.target_node_id == node_id)
    }

    async fn refresh(worker: &mut NodeClusterClient) {
        worker
            .refresh_token(
                ProtoNodeRole::Worker as i32,
                ProtoNodeCapabilities::default(),
                WORKER_ADDRESS.to_string(),
            )
            .await
            .expect("the pinned key refreshes the token");
    }

    async fn register(worker: &mut NodeClusterClient) {
        worker
            .register(ProtoNodeCapabilities::default(), WORKER_ADDRESS.to_string())
            .await
            .expect("an attested worker registers");
    }

    /// zaru ITEM-1849 (ADR-059, Update of 2026-12-23): a node is given work
    /// only once `RegisterNode` accepted it. Attesting, attesting again and
    /// heartbeats do not make it routable, and a registered node that attests
    /// again to refresh its token stays routable.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_node_is_given_work_only_once_it_has_registered() {
        let node_id = NodeId::new();
        let controller = spawn_controller(node_id).await;
        let key = worker_key(31);
        let mut worker = connected_client(&controller, key.clone(), node_id).await;

        admit(&mut worker, &key).await;
        assert!(!is_given_work(&controller, node_id).await, "attested only");
        worker.heartbeat(0.0, 0).await.expect("a heartbeat");
        refresh(&mut worker).await;
        assert!(
            !is_given_work(&controller, node_id).await,
            "attested twice, with a heartbeat, and never registered"
        );

        register(&mut worker).await;
        assert!(is_given_work(&controller, node_id).await, "registered");
        refresh(&mut worker).await;
        assert!(
            is_given_work(&controller, node_id).await,
            "a refresh took a registered node out of routing"
        );
    }

    /// zaru ITEM-1849: a registered node keeps its status when it attests
    /// again, so one the health sweep took out comes back by registering.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unhealthy_node_comes_back_by_registering_not_by_attesting() {
        let node_id = NodeId::new();
        let controller = spawn_controller(node_id).await;
        let key = worker_key(32);
        let mut worker = connected_client(&controller, key.clone(), node_id).await;
        admit(&mut worker, &key).await;
        register(&mut worker).await;

        controller
            .peers
            .set_status(&node_id, NodePeerStatus::Unhealthy);
        refresh(&mut worker).await;
        assert!(!is_given_work(&controller, node_id).await, "attested again");
        register(&mut worker).await;
        assert!(is_given_work(&controller, node_id).await, "registered again");
    }

    /// ITEM-76: a worker with no peer row has no pinned key, so its refresh,
    /// which presents no token, is refused as an admission without one. The
    /// deregistered worker's refusal names the missing token, not the
    /// redeemed one: the refresh does not re-present its spent token.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn worker_without_a_peer_row_is_refused_a_refresh_without_a_token() {
        let node_id = NodeId::new();
        let controller = spawn_controller(node_id).await;
        let key = worker_key(21);
        let mut worker = connected_client(&controller, key.clone(), node_id).await;
        admit(&mut worker, &key).await;
        controller
            .peers
            .deregister(&node_id, "test: worker left the cluster")
            .await
            .unwrap();

        let err = worker
            .refresh_token(
                ProtoNodeRole::Worker as i32,
                ProtoNodeCapabilities::default(),
                WORKER_ADDRESS.to_string(),
            )
            .await
            .expect_err("a deregistered worker's refresh must be refused");
        assert!(
            format!("{err:#}").contains("missing enrolment_token"),
            "the refusal must name the missing token, got: {err:#}"
        );

        let stranger_id = NodeId::new();
        let mut stranger = connected_client(&controller, worker_key(22), stranger_id).await;
        let err = stranger
            .refresh_token(
                ProtoNodeRole::Worker as i32,
                ProtoNodeCapabilities::default(),
                WORKER_ADDRESS.to_string(),
            )
            .await
            .expect_err("a never-admitted worker's refresh must be refused");
        assert!(
            format!("{err:#}").contains("missing enrolment_token"),
            "the refusal must name the missing token, got: {err:#}"
        );
        assert_eq!(
            *controller.admission.presented.lock(),
            vec![ADMISSION_TOKEN.to_string()],
            "no refresh may present a token for redemption"
        );
    }
}

/// ADR-059 §2.3: `PushConfig` is the controller's RPC, taken from a
/// controller or hybrid node.
mod push_config_caller_role {
    use std::collections::HashMap;
    use std::net::SocketAddr;
    use std::sync::Arc;

    use async_trait::async_trait;
    use chrono::Utc;
    use parking_lot::Mutex;
    use prost::Message;
    use tokio::net::TcpListener;
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::transport::Server;

    use aegis_orchestrator_core::application::cluster::{NodeTokenIssuer, PushConfigUseCase};
    use aegis_orchestrator_core::domain::cluster::{
        ConfigLayerRepository, ConfigScope, ConfigSnapshot, ConfigType, MergedConfig,
        NodeCapabilityAdvertisement, NodeClusterRepository, NodePeer, NodePeerStatus, NodeRole,
        ResourceSnapshot,
    };
    use aegis_orchestrator_core::domain::shared_kernel::NodeId;
    use aegis_orchestrator_core::infrastructure::aegis_cluster_proto::{
        node_cluster_service_client::NodeClusterServiceClient,
        node_cluster_service_server::NodeClusterServiceServer, PushConfigInner, PushConfigRequest,
    };
    use aegis_orchestrator_core::infrastructure::cluster::node_envelope::seal;
    use aegis_orchestrator_core::infrastructure::cluster::NodeClusterServiceHandler;

    use super::{envelope_verifier, keyed_transit, prod_handler_stubs, EDGE_TOKEN_KEY};

    /// The cluster's peer rows, with the key and role each node registered.
    #[derive(Default)]
    struct PeerRows {
        peers: Mutex<Vec<NodePeer>>,
    }

    #[async_trait]
    impl NodeClusterRepository for PeerRows {
        async fn upsert_peer(&self, peer: &NodePeer) -> anyhow::Result<()> {
            let mut peers = self.peers.lock();
            peers.retain(|p| p.node_id != peer.node_id);
            peers.push(peer.clone());
            Ok(())
        }
        async fn find_peer(&self, node_id: &NodeId) -> anyhow::Result<Option<NodePeer>> {
            Ok(self
                .peers
                .lock()
                .iter()
                .find(|p| &p.node_id == node_id)
                .cloned())
        }
        async fn list_peers_by_status(
            &self,
            _status: NodePeerStatus,
        ) -> anyhow::Result<Vec<NodePeer>> {
            Ok(vec![])
        }
        async fn record_heartbeat(
            &self,
            _node_id: &NodeId,
            _snapshot: ResourceSnapshot,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn mark_unhealthy(
            &self,
            _: &NodeId,
            _: aegis_orchestrator_core::domain::cluster_membership::DutyFence,
        ) -> anyhow::Result<bool> {
            Ok(false)
        }
        async fn start_drain(&self, _node_id: &NodeId) -> anyhow::Result<()> {
            Ok(())
        }
        async fn deregister(&self, node_id: &NodeId, _reason: &str) -> anyhow::Result<()> {
            self.peers.lock().retain(|p| &p.node_id != node_id);
            Ok(())
        }
        async fn get_config_version(&self, _node_id: &NodeId) -> anyhow::Result<Option<String>> {
            Ok(None)
        }
        async fn record_config_version(
            &self,
            _node_id: &NodeId,
            _hash: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn list_all_peers(&self) -> anyhow::Result<Vec<NodePeer>> {
            Ok(self.peers.lock().clone())
        }
        async fn count_by_status(&self) -> anyhow::Result<HashMap<NodePeerStatus, usize>> {
            Ok(HashMap::new())
        }
    }

    /// Records the scope key of every layer a `PushConfig` writes, and
    /// stores nothing.
    #[derive(Default)]
    struct WrittenLayers(Mutex<Vec<String>>);

    #[async_trait]
    impl ConfigLayerRepository for WrittenLayers {
        async fn get_layer(
            &self,
            _scope: &ConfigScope,
            _scope_key: &str,
            _config_type: &ConfigType,
        ) -> anyhow::Result<Option<ConfigSnapshot>> {
            Ok(None)
        }
        async fn upsert_layer(
            &self,
            _scope: &ConfigScope,
            scope_key: &str,
            _config_type: &ConfigType,
            _payload: serde_json::Value,
        ) -> anyhow::Result<ConfigSnapshot> {
            self.0.lock().push(scope_key.to_string());
            Err(anyhow::anyhow!("test: the layer is recorded, not stored"))
        }
        async fn get_merged_config(
            &self,
            _node_id: &NodeId,
            _tenant_id: Option<&str>,
            _config_type: &ConfigType,
        ) -> anyhow::Result<MergedConfig> {
            Err(anyhow::anyhow!("test stub"))
        }
        async fn list_layers(
            &self,
            _config_type: &ConfigType,
        ) -> anyhow::Result<Vec<ConfigSnapshot>> {
            Ok(vec![])
        }
        async fn delete_layer(
            &self,
            _scope: &ConfigScope,
            _scope_key: &str,
            _config_type: &ConfigType,
        ) -> anyhow::Result<bool> {
            Ok(false)
        }
    }

    fn peer(node_id: NodeId, role: NodeRole, key: &ed25519_dalek::SigningKey) -> NodePeer {
        NodePeer {
            node_id,
            role,
            public_key: key.verifying_key().to_bytes().to_vec(),
            capabilities: NodeCapabilityAdvertisement::default(),
            grpc_address: "127.0.0.1:50057".to_string(),
            status: NodePeerStatus::Active,
            last_heartbeat_at: Utc::now(),
            registered_at: Utc::now(),
        }
    }

    /// A `NodeSecurityToken` for `node_id`, signed by the test Transit key.
    async fn node_token(node_id: NodeId, role: &str) -> String {
        let claims = serde_json::json!({
            "sub": node_id.0.to_string(),
            "role": role,
            "cap_hash": "",
            "iat": Utc::now().timestamp(),
            "exp": Utc::now().timestamp() + 3600,
        });
        NodeTokenIssuer::new(
            Arc::new(keyed_transit::KeyedTransit),
            EDGE_TOKEN_KEY.to_string(),
        )
        .issue(&claims)
        .await
        .expect("issue test token")
    }

    /// Serves the production handler over `peers`, its `PushConfig`
    /// writing to `layers`.
    async fn spawn(
        peers: Arc<PeerRows>,
        layers: Arc<WrittenLayers>,
    ) -> (String, tokio::sync::oneshot::Sender<()>) {
        let (
            attest_uc,
            challenge_uc,
            register_uc,
            heartbeat_uc,
            route_uc,
            forward_uc,
            sync_config_uc,
            _push_config_uc,
            _cluster_repo,
        ) = prod_handler_stubs::build_use_cases();
        let config_repo: Arc<dyn ConfigLayerRepository> = layers;
        let push_config_uc = Arc::new(PushConfigUseCase::new(config_repo));
        let cluster_repo: Arc<dyn NodeClusterRepository> = peers;
        let handler = NodeClusterServiceHandler::new(
            attest_uc,
            challenge_uc,
            register_uc,
            heartbeat_uc,
            route_uc,
            Some(forward_uc),
            sync_config_uc,
            push_config_uc,
            cluster_repo,
            envelope_verifier(),
        );
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind 127.0.0.1:0");
        let addr: SocketAddr = listener.local_addr().expect("local_addr");
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let _ = Server::builder()
                .add_service(NodeClusterServiceServer::new(handler))
                .serve_with_incoming_shutdown(TcpListenerStream::new(listener), async {
                    let _ = rx.await;
                })
                .await;
        });
        (format!("http://{addr}"), tx)
    }

    /// `from` seals a `PushConfig` for `target`'s layer and sends it.
    async fn push_config(
        url: &str,
        from: NodeId,
        key: &ed25519_dalek::SigningKey,
        role: &str,
        target: NodeId,
    ) -> Result<bool, tonic::Status> {
        let inner = PushConfigInner {
            target_node_id: target.0.to_string(),
            config_version: "v-test".to_string(),
            config_payload: br#"{"cluster":{"enabled":false}}"#.to_vec(),
            ..Default::default()
        };
        let envelope = seal(key, node_token(from, role).await, inner.encode_to_vec());
        let mut client = NodeClusterServiceClient::connect(url.to_string())
            .await
            .expect("connect to the node");
        client
            .push_config(PushConfigRequest {
                envelope: Some(envelope),
                ..Default::default()
            })
            .await
            .map(|response| response.into_inner().accepted)
    }

    struct Cluster {
        url: String,
        layers: Arc<WrittenLayers>,
        worker: (NodeId, ed25519_dalek::SigningKey),
        hybrid: (NodeId, ed25519_dalek::SigningKey),
        _shutdown: tokio::sync::oneshot::Sender<()>,
    }

    /// One worker and one hybrid peer, each with its registered key.
    async fn cluster() -> Cluster {
        let peers = Arc::new(PeerRows::default());
        let layers = Arc::new(WrittenLayers::default());
        let worker_key = ed25519_dalek::SigningKey::from_bytes(&[31u8; 32]);
        let hybrid_key = ed25519_dalek::SigningKey::from_bytes(&[32u8; 32]);
        let worker = (NodeId::new(), worker_key);
        let hybrid = (NodeId::new(), hybrid_key);
        peers
            .upsert_peer(&peer(worker.0, NodeRole::Worker, &worker.1))
            .await
            .unwrap();
        peers
            .upsert_peer(&peer(hybrid.0, NodeRole::Hybrid, &hybrid.1))
            .await
            .unwrap();
        let (url, shutdown) = spawn(peers, layers.clone()).await;
        Cluster {
            url,
            layers,
            worker,
            hybrid,
            _shutdown: shutdown,
        }
    }

    /// A worker's `PushConfig` answers unauthenticated and writes no layer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_workers_push_config_writes_no_layer() {
        let cluster = cluster().await;
        let (worker, worker_key) = &cluster.worker;
        for target in [cluster.hybrid.0, *worker] {
            let refused = push_config(&cluster.url, *worker, worker_key, "worker", target)
                .await
                .expect_err("a worker's PushConfig is refused");
            assert_eq!(
                refused.code(),
                tonic::Code::Unauthenticated,
                "{refused:?}"
            );
        }
        assert!(cluster.layers.0.lock().is_empty());
    }

    /// A hybrid node's `PushConfig` writes the target's layer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hybrid_node_pushes_a_config_layer() {
        let cluster = cluster().await;
        let (hybrid, hybrid_key) = &cluster.hybrid;
        let target = cluster.worker.0;
        let _ = push_config(&cluster.url, *hybrid, hybrid_key, "hybrid", target).await;
        assert_eq!(*cluster.layers.0.lock(), vec![target.to_string()]);
    }
}

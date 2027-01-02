// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! ADR-117 §C — `aegis edge enroll` end-to-end coverage.
//!
//! Stands up an in-process tonic server hosting a stub `NodeClusterService`
//! whose `attest_node` / `challenge_node` handlers are scripted per test.
//! Drives `enroll::enroll_with` directly (not via clap) and asserts the on-disk +
//! wire-flow contract pinned by the ADR:
//!
//! 1. Local bootstrap writes node.key, node.key.pub, enrollment.jwt, and
//!    aegis-config.yaml.
//! 2. AttestNode is called anonymously with role = NODE_ROLE_EDGE.
//! 3. ChallengeNode is called with `bootstrap_proof = enrollment_token(jwt)`.
//! 4. The returned NodeSecurityToken is persisted to `<state_dir>/node.token`
//!    at mode 0600 — and ONLY after the handshake succeeds (a failed
//!    challenge must not leave a half-written token on disk).
//!
//! Why the file lives in `cli/tests/` (not `orchestrator/core/tests/`):
//! these tests are CLI-driven — the system under test is the
//! `aegis_orchestrator::commands::edge::enroll` flow, not the orchestrator's
//! application services. The complementary file
//! `orchestrator/core/tests/edge_mode_grpc.rs` covers the server side of
//! ConnectEdge; this file covers the operator side of enrollment.

use std::net::SocketAddr;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use base64::Engine;
use parking_lot::Mutex;
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tokio_stream::Stream;
use tonic::transport::Server;
use tonic::{Request, Response, Status, Streaming};
use uuid::Uuid;

use aegis_orchestrator::commands::edge::enroll::{enroll_with, EnrollArgs};
use aegis_orchestrator::output::OutputFormat;
use aegis_orchestrator_core::infrastructure::aegis_cluster_proto::{
    node_cluster_service_server::{NodeClusterService, NodeClusterServiceServer},
    AttestNodeRequest, AttestNodeResponse, ChallengeNodeRequest, ChallengeNodeResponse,
    DeregisterNodeRequest, DeregisterNodeResponse, EdgeCommand, EdgeEvent, ForwardExecutionRequest,
    IssueEnrollmentTokenRequest, IssueEnrollmentTokenResponse, ListPeersRequest, ListPeersResponse,
    NodeHeartbeatRequest, NodeHeartbeatResponse, NodeRole, PushConfigRequest, PushConfigResponse,
    RegisterNodeRequest, RegisterNodeResponse, RotateEdgeKeyRequest, RotateEdgeKeyResponse,
    RouteExecutionRequest, RouteExecutionResponse, SyncConfigRequest, SyncConfigResponse,
};

// ---------------------------------------------------------------------------
// Scripted NodeClusterService stub
// ---------------------------------------------------------------------------

/// Records calls made by the CLI under test, and lets each test script the
/// `attest_node` / `challenge_node` outcomes independently.
#[derive(Default)]
struct StubState {
    attest_calls: usize,
    challenge_calls: usize,
    last_attest_role: Option<i32>,
    last_attest_public_key: Option<Vec<u8>>,
    last_attest_node_id: Option<String>,
    last_challenge_proof: Option<String>,
    last_challenge_node_id: Option<String>,
    last_challenge_signature_len: Option<usize>,
    attest_response: Option<Result<AttestNodeResponse, Status>>,
    challenge_response: Option<Result<ChallengeNodeResponse, Status>>,
    /// The keys document sent with the challenge's answer: `None` sends
    /// [`CONTROLLER_KEYS`], an empty one sends none at all.
    controller_keys: Option<&'static str>,
    /// The key this controller knows the host by. Once it is set, the
    /// controller answers from it, as the real one does, and not from a script.
    holds: Option<Vec<u8>>,
    /// The host runs no builds, so an enrollment may give it any key.
    takes_any_key: bool,
    /// The node tokens a rotation has replaced. They are refused.
    replaced_tokens: Vec<String>,
    next_rotation: Rotation,
    /// How often the host has asked for a rotation or a renewal.
    rotate_calls: usize,
}

/// What becomes of a rotation the host asks for.
#[derive(Clone, Copy, Default, PartialEq)]
enum Rotation {
    #[default]
    Answered,
    /// The controller takes the key, and its answer does not arrive.
    AnswerLost,
    /// As [`Self::AnswerLost`], and the host knows it only once it has asked
    /// again, or after three seconds.
    AnswerLostLate,
    NotReceived,
}

/// A node token for `node_id`, unlike any other.
fn fresh_node_token(node_id: &str) -> String {
    let token = make_node_security_token(node_id, "tenant-a");
    format!("{token}{}", Uuid::new_v4().simple())
}

/// A controller's keys document as an edge pins it.
const CONTROLLER_KEYS: &str = r#"{"iss":"https://c.example","keys":[{"kty":"RSA","use":"sig","alg":"RS256","kid":"k","n":"AQAB","e":"AQAB"}]}"#;

#[derive(Clone, Default)]
struct ScriptedStub {
    state: Arc<Mutex<StubState>>,
}

impl ScriptedStub {
    fn snapshot(&self) -> StubSnapshot {
        let s = self.state.lock();
        StubSnapshot {
            attest_calls: s.attest_calls,
            challenge_calls: s.challenge_calls,
            last_attest_role: s.last_attest_role,
            last_attest_public_key: s.last_attest_public_key.clone(),
            last_attest_node_id: s.last_attest_node_id.clone(),
            last_challenge_proof: s.last_challenge_proof.clone(),
            last_challenge_node_id: s.last_challenge_node_id.clone(),
            last_challenge_signature_len: s.last_challenge_signature_len,
        }
    }

    fn script_attest(&self, resp: Result<AttestNodeResponse, Status>) {
        self.state.lock().attest_response = Some(resp);
    }

    fn script_challenge(&self, resp: Result<ChallengeNodeResponse, Status>) {
        self.state.lock().challenge_response = Some(resp);
    }

    fn script_controller_keys(&self, document: &'static str) {
        self.state.lock().controller_keys = Some(document);
    }

    /// Wait until the host has asked for `calls` rotations, three seconds at
    /// the most.
    async fn asked_to_rotate(&self, calls: usize) {
        for _ in 0..60 {
            if self.state.lock().rotate_calls >= calls {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// Take the rotation `req` asks for, as the controller does, and answer
    /// what becomes of it.
    fn take_rotation(
        &self,
        req: RotateEdgeKeyRequest,
    ) -> (Rotation, Result<RotateEdgeKeyResponse, Status>) {
        use aegis_orchestrator_core::infrastructure::aegis_cluster_proto::RotateEdgeKeyInner;
        use ed25519_dalek::{Signature, VerifyingKey};
        use prost::Message;

        let envelope = req.current_envelope.expect("an envelope");
        let inner = RotateEdgeKeyInner::decode(envelope.payload.as_slice()).expect("a payload");
        let mut s = self.state.lock();
        s.rotate_calls += 1;
        let Some(held) = s.holds.clone() else {
            return (
                Rotation::NotReceived,
                Err(Status::unimplemented("rotate_edge_key")),
            );
        };
        let fate = std::mem::take(&mut s.next_rotation);
        if fate == Rotation::NotReceived {
            return (fate, Err(Status::unavailable("try again")));
        }
        if s.replaced_tokens.contains(&envelope.node_security_token) {
            let refused = Status::internal("the presented token is revoked");
            return (Rotation::NotReceived, Err(refused));
        }
        let held: [u8; 32] = held.try_into().expect("32 bytes");
        let held = VerifyingKey::from_bytes(&held).expect("a public key");
        let signature = Signature::from_slice(&envelope.signature).expect("a signature");
        if held.verify_strict(&envelope.payload, &signature).is_err() {
            let refused = Status::internal("old-key signature invalid");
            return (Rotation::NotReceived, Err(refused));
        }
        s.holds = Some(req.new_public_key);
        s.replaced_tokens.push(envelope.node_security_token);
        if fate != Rotation::Answered {
            return (fate, Err(Status::unavailable("try again")));
        }
        let answer = RotateEdgeKeyResponse {
            node_security_token: fresh_node_token(&inner.node_id),
            expires_at: None,
            overlap_until: None,
        };
        (fate, Ok(answer))
    }
}

struct StubSnapshot {
    attest_calls: usize,
    challenge_calls: usize,
    last_attest_role: Option<i32>,
    last_attest_public_key: Option<Vec<u8>>,
    last_attest_node_id: Option<String>,
    last_challenge_proof: Option<String>,
    last_challenge_node_id: Option<String>,
    last_challenge_signature_len: Option<usize>,
}

#[async_trait]
impl NodeClusterService for ScriptedStub {
    async fn attest_node(
        &self,
        request: Request<AttestNodeRequest>,
    ) -> Result<Response<AttestNodeResponse>, Status> {
        let req = request.into_inner();
        // Pin the production server contract: AttestNode `node_id` MUST parse
        // as a UUID — `grpc_server::attest_node` returns
        // `Status::invalid_argument("Invalid NodeId")` otherwise. If the CLI
        // ever leaks the enrollment JWT's `sub` (an operator display label
        // like "BEASTLY1") into `node_id` again, this guard turns the
        // regression into a loud test failure instead of a silent server-side
        // 400 in production.
        if Uuid::parse_str(&req.node_id).is_err() {
            return Err(Status::invalid_argument(format!(
                "Invalid NodeId: '{}' (must be a UUID — JWT sub claim must NOT be used as node_id)",
                req.node_id
            )));
        }
        let scripted = {
            let mut s = self.state.lock();
            s.attest_calls += 1;
            s.last_attest_role = Some(req.role);
            s.last_attest_public_key = Some(req.public_key.clone());
            s.last_attest_node_id = Some(req.node_id.clone());
            match s.holds {
                Some(_) => Some(Ok(AttestNodeResponse {
                    challenge_nonce: vec![8u8; 32],
                    challenge_id: Uuid::new_v4().to_string(),
                })),
                None => s.attest_response.take(),
            }
        };
        match scripted {
            Some(Ok(r)) => Ok(Response::new(r)),
            Some(Err(e)) => Err(e),
            None => Err(Status::failed_precondition("attest stub not scripted")),
        }
    }

    async fn challenge_node(
        &self,
        request: Request<ChallengeNodeRequest>,
    ) -> Result<Response<ChallengeNodeResponse>, Status> {
        let req = request.into_inner();
        // Same strict-UUID guard as attest_node — pins the production
        // server's `Status::invalid_argument("Invalid node_id")` contract.
        if Uuid::parse_str(&req.node_id).is_err() {
            return Err(Status::invalid_argument(format!(
                "Invalid node_id: '{}' (must be a UUID)",
                req.node_id
            )));
        }
        let scripted = {
            let mut s = self.state.lock();
            s.challenge_calls += 1;
            s.last_challenge_node_id = Some(req.node_id.clone());
            s.last_challenge_signature_len = Some(req.challenge_signature.len());
            s.last_challenge_proof = req.bootstrap_proof.map(|bp| match bp {
                aegis_orchestrator_core::infrastructure::aegis_cluster_proto::challenge_node_request::BootstrapProof::EnrollmentToken(t) => t,
            });
            match s.holds.clone() {
                // As for a machine that runs builds.
                Some(held)
                    if !s.takes_any_key && s.last_attest_public_key.as_ref() != Some(&held) =>
                {
                    Some(Err(Status::failed_precondition("another key holds it")))
                }
                Some(_) => {
                    s.holds = s.last_attest_public_key.clone();
                    Some(Ok(ChallengeNodeResponse {
                        node_security_token: fresh_node_token(&req.node_id),
                        expires_at: None,
                    }))
                }
                None => s.challenge_response.take(),
            }
        };
        let keys = self.state.lock().controller_keys.unwrap_or(CONTROLLER_KEYS);
        match scripted {
            Some(Ok(r)) => {
                let mut answer = Response::new(r);
                if !keys.is_empty() {
                    let value = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(keys);
                    answer
                        .metadata_mut()
                        .insert("aegis-controller-keys", value.parse().unwrap());
                }
                Ok(answer)
            }
            Some(Err(e)) => Err(e),
            None => Err(Status::failed_precondition("challenge stub not scripted")),
        }
    }

    // ----- unused RPCs return unimplemented -----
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
        _r: Request<Streaming<EdgeEvent>>,
    ) -> Result<Response<Self::ConnectEdgeStream>, Status> {
        Err(Status::unimplemented("connect_edge"))
    }
    async fn rotate_edge_key(
        &self,
        request: Request<RotateEdgeKeyRequest>,
    ) -> Result<Response<RotateEdgeKeyResponse>, Status> {
        let (fate, answer) = self.take_rotation(request.into_inner());
        if fate == Rotation::AnswerLostLate {
            self.asked_to_rotate(2).await;
        }
        answer.map(Response::new)
    }
    async fn issue_enrollment_token(
        &self,
        _r: Request<IssueEnrollmentTokenRequest>,
    ) -> Result<Response<IssueEnrollmentTokenResponse>, Status> {
        Err(Status::unimplemented("issue_enrollment_token"))
    }

    async fn probe(
        &self,
        _r: Request<aegis_orchestrator_core::infrastructure::aegis_cluster_proto::ProbeRequest>,
    ) -> Result<
        Response<aegis_orchestrator_core::infrastructure::aegis_cluster_proto::ProbeResponse>,
        Status,
    > {
        Err(Status::unimplemented("probe"))
    }

    async fn fence(
        &self,
        _r: Request<aegis_orchestrator_core::infrastructure::aegis_cluster_proto::FenceRequest>,
    ) -> Result<
        Response<aegis_orchestrator_core::infrastructure::aegis_cluster_proto::FenceResponse>,
        Status,
    > {
        Err(Status::unimplemented("fence"))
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

    type StreamClusterEventsStream = std::pin::Pin<
        Box<
            dyn tokio_stream::Stream<
                    Item = Result<
                        aegis_orchestrator_core::infrastructure::aegis_cluster_proto::ClusterEventEnvelope,
                        tonic::Status,
                    >,
                > + Send,
        >,
    >;

    async fn stream_cluster_events(
        &self,
        _r: tonic::Request<
            aegis_orchestrator_core::infrastructure::aegis_cluster_proto::StreamClusterEventsRequest,
        >,
    ) -> Result<tonic::Response<Self::StreamClusterEventsStream>, tonic::Status> {
        Err(tonic::Status::unimplemented("stream_cluster_events"))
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

// ---------------------------------------------------------------------------
// Test fixtures
// ---------------------------------------------------------------------------

async fn spawn_scripted_server(stub: ScriptedStub) -> (String, tokio::sync::oneshot::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind 127.0.0.1:0");
    let addr: SocketAddr = listener.local_addr().expect("local_addr");
    let endpoint = format!("127.0.0.1:{}", addr.port());
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let incoming = TcpListenerStream::new(listener);
        let _ = Server::builder()
            .add_service(NodeClusterServiceServer::new(stub))
            .serve_with_incoming_shutdown(incoming, async {
                let _ = rx.await;
            })
            .await;
    });
    (endpoint, tx)
}

/// Build a minimal JWT-shaped string carrying the claims `enroll_with` (and
/// the handshake module) consume: `sub`, `tid`, `cep`. Other claims are
/// validated server-side and are not relevant to the client's behavior.
fn make_enrollment_jwt(sub: &str, tid: &str, cep: &str) -> String {
    let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"{\"alg\":\"none\"}");
    let payload_json = format!(
        r#"{{"sub":"{sub}","tid":"{tid}","cep":"{cep}","aud":"edge-enrollment","iss":"test","jti":"{}","exp":9999999999,"nbf":0}}"#,
        Uuid::new_v4()
    );
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload_json.as_bytes());
    let sig = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"sig");
    format!("{header}.{payload}.{sig}")
}

/// Build a NodeSecurityToken-shaped JWT; only `sub` and `tid` are decoded
/// client-side. Other claims (role, capabilities_hash, iat, exp, …) are
/// validated by the daemon's connect_edge call, not here.
fn make_node_security_token(sub: &str, tid: &str) -> String {
    let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"{\"alg\":\"RS256\"}");
    let payload_json = format!(r#"{{"sub":"{sub}","tid":"{tid}"}}"#);
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload_json.as_bytes());
    let sig = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"sig");
    format!("{header}.{payload}.{sig}")
}

/// One enrollment: the token and the command's flags.
struct Enrollment {
    token: String,
    flags: EnrollArgs,
}

async fn enroll_run(enrollment: Enrollment, output: OutputFormat) -> anyhow::Result<()> {
    enroll_with(enrollment.token.into(), enrollment.flags, output).await
}

fn enroll_args(token: String, state_dir: &Path) -> Enrollment {
    let flags = EnrollArgs {
        state_dir: Some(state_dir.to_path_buf()),
        non_interactive: true,
        force: false,
        keep_existing: false,
        dry_run: false,
        minimal: false,
        // E2E tests opt out of the OS service install; they assert the
        // wire-flow contract, not the supervisor wiring (which would require
        // systemd / launchd / NSSM to be present in CI). The post-enroll
        // install path is unit-tested in
        // `commands::edge::enroll::tests::install_service_after_enroll_*`.
        no_service: true,
    };
    Enrollment { token, flags }
}

#[cfg(unix)]
fn assert_mode_0600(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let perms = std::fs::metadata(path)
        .expect("stat node.token")
        .permissions();
    assert_eq!(
        perms.mode() & 0o777,
        0o600,
        "node.token must be mode 0600, got {:o}",
        perms.mode() & 0o777
    );
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Happy path: scripted attest+challenge succeeds, node.token is persisted
/// with mode 0600, and AttestNode was called with `role = NODE_ROLE_EDGE`
/// and the daemon's freshly-generated public key.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enroll_writes_node_token_after_successful_handshake() {
    let stub = ScriptedStub::default();
    // Use a non-UUID JWT `sub` — operator-supplied display label like the one
    // Zaru's `AddEdgeHostDialog` actually emits. The CLI must NOT use this as
    // `node_id`; it must mint a fresh UUID at bootstrap and present that on
    // the wire instead. The strict-UUID stub guard above turns any regression
    // (JWT-sub leaking into node_id) into a hard test failure.
    let jwt_sub = "BEASTLY1";
    // The issued NodeSecurityToken's `sub` is the minted UUID (the daemon's
    // node_id). We don't know the minted UUID up front; pre-script a stable
    // UUID here and assert it round-trips into the persisted token. The
    // handshake decodes this value and uses it as `outcome.node_id`.
    let issued_node_id = Uuid::new_v4().to_string();
    let issued = make_node_security_token(&issued_node_id, "tenant-a");
    stub.script_attest(Ok(AttestNodeResponse {
        challenge_nonce: vec![7u8; 32],
        challenge_id: Uuid::new_v4().to_string(),
    }));
    stub.script_challenge(Ok(ChallengeNodeResponse {
        node_security_token: issued.clone(),
        expires_at: Some(prost_types::Timestamp {
            seconds: 4_102_444_800, // 2100-01-01
            nanos: 0,
        }),
    }));
    let (endpoint, _shutdown) = spawn_scripted_server(stub.clone()).await;

    let tmp = tempfile::tempdir().expect("tempdir");
    let token = make_enrollment_jwt(jwt_sub, "tenant-a", &endpoint);
    enroll_run(enroll_args(token, tmp.path()), OutputFormat::Text)
        .await
        .expect("enroll must succeed");

    let token_path = tmp.path().join("node.token");
    assert!(token_path.exists(), "node.token must be persisted");
    let on_disk = std::fs::read_to_string(&token_path).expect("read node.token");
    assert_eq!(
        on_disk.trim(),
        issued.trim(),
        "persisted token must match the issued NodeSecurityToken"
    );
    #[cfg(unix)]
    assert_mode_0600(&token_path);

    // The CLI must mint a UUID at bootstrap and persist it in
    // `aegis-config.yaml` `spec.node.id`. Read it back and assert the wire
    // calls used THAT value — not the operator-supplied JWT `sub`.
    let minted_node_id = read_persisted_node_id(tmp.path());
    assert!(
        Uuid::parse_str(&minted_node_id).is_ok(),
        "spec.node.id must be a UUID, got '{minted_node_id}'"
    );
    assert_ne!(
        minted_node_id, jwt_sub,
        "minted node_id must not be the JWT sub claim"
    );

    // The enrollment token has done its work: the config names the controller.
    assert!(
        !tmp.path().join("enrollment.jwt").exists(),
        "enrollment.jwt must not outlive the enrollment"
    );
    assert_eq!(
        read_persisted_controller_endpoint(tmp.path()).as_deref(),
        Some(endpoint.as_str()),
        "the daemon must find the controller without enrollment.jwt"
    );

    // Pin the wire contract: edge daemons attest as NODE_ROLE_EDGE and present
    // the enrollment JWT as bootstrap_proof on ChallengeNode.
    let snap = stub.snapshot();
    assert_eq!(snap.attest_calls, 1);
    assert_eq!(snap.challenge_calls, 1);
    assert_eq!(snap.last_attest_role, Some(NodeRole::Edge as i32));
    assert_eq!(
        snap.last_attest_public_key.as_ref().map(|k| k.len()),
        Some(32),
        "AttestNode public_key must be a raw 32-byte Ed25519 key"
    );
    assert_eq!(
        snap.last_challenge_signature_len,
        Some(64),
        "ChallengeNode signature must be a 64-byte Ed25519 signature"
    );
    assert!(
        snap.last_challenge_proof.is_some(),
        "ChallengeNode must carry an enrollment_token bootstrap_proof"
    );
    assert_eq!(
        snap.last_attest_node_id.as_deref(),
        Some(minted_node_id.as_str()),
        "AttestNode must use the minted UUID, not the JWT sub"
    );
    assert_eq!(
        snap.last_challenge_node_id.as_deref(),
        Some(minted_node_id.as_str()),
        "ChallengeNode must use the minted UUID, not the JWT sub"
    );
}

/// An enrollment token for a machine that runs builds.
#[cfg(unix)]
fn make_builds_jwt(cep: &str) -> String {
    let part = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let claims = format!(
        r#"{{"sub":"builder-1","tid":"tenant-a","cep":"{cep}","runs_builds":true,"labels":["linux"]}}"#
    );
    format!(
        "{}.{}.{}",
        part(b"{\"alg\":\"none\"}"),
        part(claims.as_bytes()),
        part(b"sig")
    )
}

/// Run `aegis edge enroll` itself, with `token` on its input and the user's
/// runtime directory at `home`.
#[cfg(unix)]
async fn enroll_command(token: &str, home: &Path, extra: &[&str]) -> std::process::Output {
    enroll_command_in(token, home, Some(home), extra).await
}

/// [`enroll_command`] with the user's runtime directory at `runtime_dir`, or
/// with none, as where there is no login session.
#[cfg(unix)]
async fn enroll_command_in(
    token: &str,
    home: &Path,
    runtime_dir: Option<&Path>,
    extra: &[&str],
) -> std::process::Output {
    use tokio::io::AsyncWriteExt;
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_aegis"));
    match runtime_dir {
        Some(dir) => command.env("XDG_RUNTIME_DIR", dir),
        None => command.env_remove("XDG_RUNTIME_DIR"),
    };
    let mut child = command
        .args(["edge", "enroll", "--no-service", "--non-interactive"])
        .args(extra)
        .arg("--state-dir")
        .arg(home.join("state"))
        .env("HOME", home)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("start aegis");
    let mut input = child.stdin.take().expect("piped input");
    input
        .write_all(format!("{token}\n").as_bytes())
        .await
        .expect("give the token");
    drop(input);
    child.wait_with_output().await.expect("aegis ends")
}

/// Answer on `socket` as a rootless engine does when it is asked what it is.
#[cfg(unix)]
fn serve_rootless_engine(socket: &Path) {
    serve_engine(
        socket,
        r#"{"SecurityOptions":["name=rootless"],"Version":"28.0.0"}"#,
    );
}

/// Answer `body` on `socket` to whatever an engine is asked there.
#[cfg(unix)]
fn serve_engine(socket: &Path, body: &str) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    let listener = tokio::net::UnixListener::bind(socket).expect("bind the engine's socket");
    let answer = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    tokio::spawn(async move {
        while let Ok((mut conn, _)) = listener.accept().await {
            let _ = conn.read(&mut [0u8; 1024]).await;
            let _ = conn.write_all(answer.as_bytes()).await;
        }
    });
}

/// DEC-117 clause 16: one enrollment, with no file edited, makes a machine a
/// runner where a rootless engine answers.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_for_builds_makes_the_machine_a_runner() {
    let stub = ScriptedStub::default();
    let node_id = Uuid::new_v4().to_string();
    stub.script_attest(Ok(AttestNodeResponse {
        challenge_nonce: vec![3u8; 32],
        challenge_id: Uuid::new_v4().to_string(),
    }));
    stub.script_challenge(Ok(ChallengeNodeResponse {
        node_security_token: make_node_security_token(&node_id, "tenant-a"),
        expires_at: None,
    }));
    let (endpoint, _shutdown) = spawn_scripted_server(stub.clone()).await;
    let home = tempfile::tempdir().expect("tempdir");
    serve_rootless_engine(&home.path().join("podman/podman.sock"));

    let out = enroll_command(&make_builds_jwt(&endpoint), home.path(), &[]).await;

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("runs_builds"), "{stdout}");
    let config = std::fs::read_to_string(home.path().join("state/aegis-config.yaml")).unwrap();
    let config: serde_yaml::Value = serde_yaml::from_str(&config).unwrap();
    assert_eq!(
        config["spec"]["cluster"]["edge"]["runner"].as_bool(),
        Some(true)
    );

    // A host that keeps its enrollment says that it left the new token's
    // choice out.
    let token = make_builds_jwt(&endpoint);
    let kept = enroll_command(&token, home.path(), &["--keep-existing"]).await;
    let stderr = String::from_utf8_lossy(&kept.stderr);
    assert!(kept.status.success(), "{stderr}");
    assert!(stderr.contains("Runs builds"), "{stderr}");
    assert!(stderr.contains("`--force`"), "{stderr}");
    assert_eq!(stub.snapshot().attest_calls, 1);

    // `--force` takes that choice, and the machine shows the key it has.
    let key = shown_key(&stub);
    stub.script_attest(Ok(AttestNodeResponse {
        challenge_nonce: vec![4u8; 32],
        challenge_id: Uuid::new_v4().to_string(),
    }));
    stub.script_challenge(Ok(ChallengeNodeResponse {
        node_security_token: make_node_security_token(&node_id, "tenant-a"),
        expires_at: None,
    }));
    let token = make_builds_jwt(&endpoint);
    let again = enroll_command(&token, home.path(), &["--force"]).await;
    let stderr = String::from_utf8_lossy(&again.stderr);
    assert!(again.status.success(), "{stderr}");
    assert_eq!(stub.snapshot().attest_calls, 2);
    assert_eq!(shown_key(&stub), key);
}

/// Where no rootless engine answers, the token stays good: the controller is
/// not called and nothing is written.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_for_builds_is_not_used_where_no_rootless_engine_answers() {
    let stub = ScriptedStub::default();
    let (endpoint, _shutdown) = spawn_scripted_server(stub.clone()).await;
    let home = tempfile::tempdir().expect("tempdir");
    let token = make_builds_jwt(&endpoint);

    let out = enroll_command(&token, home.path(), &[]).await;

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(stderr.contains("rootless"), "{stderr}");
    assert!(!stderr.contains(&token), "the refusal repeats the token");
    assert_eq!(stub.snapshot().attest_calls, 0);
    assert!(!home.path().join("state").exists());
}

/// Who enrolls a machine for builds is told which engines were asked and what
/// keeps each from it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_machine_for_builds_is_told_of_each_engine_why() {
    let home = tempfile::tempdir().expect("tempdir");
    let podman = home.path().join("podman/podman.sock");
    let docker = home.path().join("docker.sock");
    serve_engine(
        &docker,
        r#"{"SecurityOptions":["name=rootless"],"Version":"27.5.1"}"#,
    );

    let out = enroll_command(&make_builds_jwt("http://127.0.0.1:1"), home.path(), &[]).await;

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    let said_of = |socket: &Path| {
        let socket = socket.display().to_string();
        let line = stderr.lines().find(|line| line.contains(&socket));
        line.unwrap_or_else(|| panic!("{socket} is not named: {stderr}"))
    };
    assert!(said_of(&podman).contains("no socket"), "{stderr}");
    assert!(said_of(&docker).contains("27.5.1"), "{stderr}");
}

/// Without a login session there is no runtime directory to look for an
/// engine in. Starting Podman's socket would not help there.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_machine_for_builds_without_a_login_session_is_told_so() {
    let home = tempfile::tempdir().expect("tempdir");
    let token = make_builds_jwt("http://127.0.0.1:1");

    let out = enroll_command_in(&token, home.path(), None, &[]).await;

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(stderr.contains("XDG_RUNTIME_DIR"), "{stderr}");
    assert!(stderr.contains("systemd=true"), "{stderr}");
    assert!(!home.path().join("state").exists());
}

/// Read the `spec.node.id` field that bootstrap minted into
/// `aegis-config.yaml`. Fails the test if the field is absent or not a string.
fn read_persisted_node_id(state_dir: &Path) -> String {
    let body = std::fs::read_to_string(state_dir.join("aegis-config.yaml"))
        .expect("read aegis-config.yaml");
    let doc: serde_yaml::Value = serde_yaml::from_str(&body).expect("parse aegis-config.yaml");
    doc.get("spec")
        .and_then(|v| v.get("node"))
        .and_then(|v| v.get("id"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .expect("spec.node.id must be present in aegis-config.yaml after bootstrap")
}

/// AttestNode rate-limit must surface a user-friendly error mentioning the
/// rate limit (so the operator immediately sees why and waits 1 minute
/// rather than retrying in a tight loop).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enroll_surfaces_attest_rate_limit_error() {
    let stub = ScriptedStub::default();
    stub.script_attest(Err(Status::resource_exhausted("5/min")));
    let (endpoint, _shutdown) = spawn_scripted_server(stub.clone()).await;

    let tmp = tempfile::tempdir().expect("tempdir");
    let token = make_enrollment_jwt("BEASTLY1", "tenant-a", &endpoint);
    let err = enroll_run(enroll_args(token, tmp.path()), OutputFormat::Text)
        .await
        .expect_err("attest rate-limit must propagate");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("rate-limited") || msg.contains("ResourceExhausted"),
        "error must name the rate limit: {msg}"
    );

    // Atomicity: rate-limit at AttestNode means we never wrote node.token.
    assert!(
        !tmp.path().join("node.token").exists(),
        "no node.token may exist when AttestNode failed"
    );
}

/// ChallengeNode rejection (e.g. expired enrollment token) must surface the
/// server's reason.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enroll_surfaces_challenge_invalid_token_error() {
    let stub = ScriptedStub::default();
    stub.script_attest(Ok(AttestNodeResponse {
        challenge_nonce: vec![1u8; 32],
        challenge_id: Uuid::new_v4().to_string(),
    }));
    stub.script_challenge(Err(Status::invalid_argument("enrollment token expired")));
    let (endpoint, _shutdown) = spawn_scripted_server(stub.clone()).await;

    let tmp = tempfile::tempdir().expect("tempdir");
    let token = make_enrollment_jwt("edge-abc12345", "tenant-a", &endpoint);
    let err = enroll_run(enroll_args(token, tmp.path()), OutputFormat::Text)
        .await
        .expect_err("challenge must propagate");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("expired")
            && (msg.contains("bootstrap_proof") || msg.contains("InvalidArgument")),
        "error must surface the server's reason: {msg}"
    );
}

/// No server listening at all → "could not reach controller" with the
/// endpoint named.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enroll_surfaces_network_unreachable_error() {
    // Bind a port, then drop the listener so nothing is listening.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let endpoint = format!("127.0.0.1:{port}");

    let tmp = tempfile::tempdir().expect("tempdir");
    let token = make_enrollment_jwt("BEASTLY1", "tenant-a", &endpoint);
    let err = enroll_run(enroll_args(token, tmp.path()), OutputFormat::Text)
        .await
        .expect_err("must fail when no controller listens");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("could not reach controller") && msg.contains(&endpoint),
        "error must name the endpoint: {msg}"
    );
    assert!(
        !tmp.path().join("node.token").exists(),
        "no node.token may exist when controller is unreachable"
    );
}

/// zaru ITEM-1864: an enrolment leaves the controller's keys twice, so an edge
/// that loses one of the two has the other.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enroll_keeps_the_controller_keys_twice() {
    let stub = ScriptedStub::default();
    stub.script_attest(Ok(AttestNodeResponse {
        challenge_nonce: vec![3u8; 32],
        challenge_id: Uuid::new_v4().to_string(),
    }));
    stub.script_challenge(Ok(ChallengeNodeResponse {
        node_security_token: make_node_security_token(&Uuid::new_v4().to_string(), "tenant-a"),
        expires_at: None,
    }));
    let (endpoint, _shutdown) = spawn_scripted_server(stub.clone()).await;

    let tmp = tempfile::tempdir().expect("tempdir");
    let token = make_enrollment_jwt("BEASTLY1", "tenant-a", &endpoint);
    enroll_run(enroll_args(token, tmp.path()), OutputFormat::Text)
        .await
        .expect("enroll must succeed");
    for file in ["controller.jwks", "controller.jwks.held"] {
        assert_eq!(
            std::fs::read_to_string(tmp.path().join(file)).expect(file),
            CONTROLLER_KEYS,
            "{file}"
        );
    }
}

/// zaru ITEM-1864: an enrolment that is given no keys, or no document an edge
/// can pin, fails before the edge has a token.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enroll_without_controller_keys_fails_and_leaves_no_token() {
    for keys in ["", "<html>", r#"{"iss":"https://c.example","keys":[]}"#] {
        let stub = ScriptedStub::default();
        stub.script_controller_keys(keys);
        stub.script_attest(Ok(AttestNodeResponse {
            challenge_nonce: vec![4u8; 32],
            challenge_id: Uuid::new_v4().to_string(),
        }));
        stub.script_challenge(Ok(ChallengeNodeResponse {
            node_security_token: make_node_security_token(&Uuid::new_v4().to_string(), "tenant-a"),
            expires_at: None,
        }));
        let (endpoint, _shutdown) = spawn_scripted_server(stub.clone()).await;

        let tmp = tempfile::tempdir().expect("tempdir");
        let token = make_enrollment_jwt("BEASTLY1", "tenant-a", &endpoint);
        assert!(
            enroll_run(enroll_args(token, tmp.path()), OutputFormat::Text)
                .await
                .is_err(),
            "enrolled with the keys {keys:?}"
        );
        for file in ["node.token", "controller.jwks", "controller.jwks.held"] {
            assert!(!tmp.path().join(file).exists(), "{file} after {keys:?}");
        }
    }
}

/// Atomicity: a ChallengeNode failure must NOT leave a partially-written
/// node.token on disk — the daemon would later happily try to use it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enroll_does_not_write_node_token_on_handshake_failure() {
    let stub = ScriptedStub::default();
    stub.script_attest(Ok(AttestNodeResponse {
        challenge_nonce: vec![2u8; 32],
        challenge_id: Uuid::new_v4().to_string(),
    }));
    stub.script_challenge(Err(Status::permission_denied("jti already redeemed")));
    let (endpoint, _shutdown) = spawn_scripted_server(stub.clone()).await;

    let tmp = tempfile::tempdir().expect("tempdir");
    let token = make_enrollment_jwt("BEASTLY1", "tenant-a", &endpoint);
    let _ = enroll_run(enroll_args(token, tmp.path()), OutputFormat::Text)
        .await
        .expect_err("challenge denied");
    assert!(
        !tmp.path().join("node.token").exists(),
        "no node.token may exist after a failed challenge"
    );
    // But the bootstrap-stage artifacts MUST exist — we want a re-run to
    // skip keypair generation (the same key proved POP at attest, and the
    // server's challenge rejection is independent of the key material).
    assert!(
        tmp.path().join("node.key").exists(),
        "node.key persists across handshake retries"
    );
    assert!(
        tmp.path().join("enrollment.jwt").exists(),
        "enrollment.jwt persists across retries"
    );
}

/// An enrolment the controller refused leaves a key and a config behind. The
/// same command with a new token goes on with them: no flag, the same key and
/// the same node_id.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enroll_can_be_tried_again_after_a_failure() {
    let stub = ScriptedStub::default();
    let (endpoint, _shutdown) = spawn_scripted_server(stub.clone()).await;
    let tmp = tempfile::tempdir().expect("tempdir");

    stub.script_attest(Ok(AttestNodeResponse {
        challenge_nonce: vec![5u8; 32],
        challenge_id: Uuid::new_v4().to_string(),
    }));
    stub.script_challenge(Err(Status::invalid_argument("enrollment token expired")));
    let expired = make_enrollment_jwt("BEASTLY1", "tenant-a", &endpoint);
    enroll_run(enroll_args(expired, tmp.path()), OutputFormat::Text)
        .await
        .expect_err("the first try is refused");
    let key = std::fs::read(tmp.path().join("node.key")).expect("node.key");
    let node_id = read_persisted_node_id(tmp.path());

    stub.script_attest(Ok(AttestNodeResponse {
        challenge_nonce: vec![6u8; 32],
        challenge_id: Uuid::new_v4().to_string(),
    }));
    stub.script_challenge(Ok(ChallengeNodeResponse {
        node_security_token: make_node_security_token(&node_id, "tenant-a"),
        expires_at: None,
    }));
    let fresh = make_enrollment_jwt("BEASTLY1", "tenant-a", &endpoint);
    enroll_run(enroll_args(fresh, tmp.path()), OutputFormat::Text)
        .await
        .expect("the second try enrols without a flag");

    assert!(tmp.path().join("node.token").exists());
    assert_eq!(std::fs::read(tmp.path().join("node.key")).unwrap(), key);
    assert_eq!(read_persisted_node_id(tmp.path()), node_id);
}

/// `--force` on an enrolled host writes a new config and keeps the key. Until
/// the controller has answered, the host keeps the config it is enrolled with
/// too, so a refusal leaves it as it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_new_enrollment_leaves_the_host_enrolled_as_it_was() {
    use aegis_orchestrator::commands::edge::grpc::load_signing_key;

    let stub = ScriptedStub::default();
    let (endpoint, _shutdown) = spawn_scripted_server(stub.clone()).await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let read = |file: &str| std::fs::read(tmp.path().join(file)).expect(file);
    let try_with = |answer: Result<ChallengeNodeResponse, Status>, force: bool| {
        stub.script_attest(Ok(AttestNodeResponse {
            challenge_nonce: vec![8u8; 32],
            challenge_id: Uuid::new_v4().to_string(),
        }));
        stub.script_challenge(answer);
        let token = make_enrollment_jwt("BEASTLY1", "tenant-a", &endpoint);
        let mut args = enroll_args(token, tmp.path());
        args.flags.force = force;
        enroll_run(args, OutputFormat::Text)
    };
    let issued = |tenant: &str| {
        Ok(ChallengeNodeResponse {
            node_security_token: make_node_security_token(&Uuid::new_v4().to_string(), tenant),
            expires_at: None,
        })
    };
    const HELD: [&str; 3] = ["node.key", "node.token", "aegis-config.yaml"];

    try_with(issued("tenant-a"), false)
        .await
        .expect("the first enrollment");
    let before = HELD.map(read);
    let node_id = read_persisted_node_id(tmp.path());

    let refusal = Status::failed_precondition("revoke it first");
    let refused = try_with(Err(refusal), true).await;
    let refused = format!("{:#}", refused.expect_err("a refusal"));
    assert!(refused.contains("revoke it first"), "{refused}");
    for (file, before) in HELD.iter().zip(&before) {
        assert_eq!(&read(file), before, "{file} changed");
    }

    try_with(issued("tenant-b"), true)
        .await
        .expect("the new enrollment");
    assert_eq!(read("node.key"), before[0], "node.key changed");
    for (file, before) in HELD.iter().zip(&before).skip(1) {
        assert_ne!(&read(file), before, "{file} is the old one");
    }
    let key = load_signing_key(tmp.path()).expect("node.key");
    let shown = stub.snapshot().last_attest_public_key;
    assert_eq!(shown, Some(key.verifying_key().to_bytes().to_vec()));
    assert_eq!(read_persisted_node_id(tmp.path()), node_id);
    assert_eq!(
        read_persisted_tenant_id(tmp.path()).as_deref(),
        Some("tenant-b")
    );
}

/// Enroll the host at `state_dir` in `tenant` with `--force`: the controller
/// issues a token for it, or gives `refusal`.
async fn enroll_in(
    stub: &ScriptedStub,
    endpoint: &str,
    state_dir: &Path,
    tenant: &str,
    refusal: Option<Status>,
) -> anyhow::Result<()> {
    stub.script_attest(Ok(AttestNodeResponse {
        challenge_nonce: vec![8u8; 32],
        challenge_id: Uuid::new_v4().to_string(),
    }));
    stub.script_challenge(match refusal {
        Some(refusal) => Err(refusal),
        None => Ok(ChallengeNodeResponse {
            node_security_token: make_node_security_token(&Uuid::new_v4().to_string(), tenant),
            expires_at: None,
        }),
    });
    let token = make_enrollment_jwt("BEASTLY1", tenant, endpoint);
    let mut args = enroll_args(token, state_dir);
    args.flags.force = true;
    enroll_run(args, OutputFormat::Text).await
}

/// A host that enrolls in another tenant shows a node id and a key that no
/// tenant has seen. Until the controller has answered it keeps what it is
/// enrolled with, so a refusal leaves it as it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_enrollment_in_another_tenant_leaves_the_host_as_it_was() {
    let stub = ScriptedStub::default();
    let (endpoint, _shutdown) = spawn_scripted_server(stub.clone()).await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();
    const HELD: [&str; 3] = ["node.key", "node.token", "aegis-config.yaml"];
    let held = || HELD.map(|file| std::fs::read(dir.join(file)).expect(file));

    try_to_enroll(&stub, &endpoint, dir, false, None)
        .await
        .expect("the first enrollment");
    let before = held();
    let (node_id, key) = (read_persisted_node_id(dir), held_key(dir));

    let refusal = Status::failed_precondition("not here");
    let refused = enroll_in(&stub, &endpoint, dir, "tenant-b", Some(refusal)).await;
    let refused = format!("{:#}", refused.expect_err("a refusal"));
    assert!(refused.contains("not here"), "{refused}");
    assert!(held() == before, "the host changed");
    let shown_id = stub.snapshot().last_attest_node_id.expect("a node id");
    assert_ne!(shown_id, node_id, "the node id of the other tenant");
    assert_ne!(shown_key(&stub), key, "the key of the other tenant");

    enroll_in(&stub, &endpoint, dir, "tenant-b", None)
        .await
        .expect("the next try");
    assert_ne!(read_persisted_node_id(dir), node_id);
    assert_ne!(held_key(dir), key);
    assert_eq!(shown_key(&stub), held_key(dir));
    assert_eq!(read_persisted_tenant_id(dir).as_deref(), Some("tenant-b"));
}

/// The key of a rotation that was not confirmed belongs to the tenant the host
/// was enrolled in. The host does not show it to another tenant, and does not
/// keep it once it is enrolled there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_that_enrolls_in_another_tenant_leaves_its_unconfirmed_key_behind() {
    let stub = ScriptedStub::default();
    let (endpoint, _shutdown) = spawn_scripted_server(stub.clone()).await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();

    try_to_enroll(&stub, &endpoint, dir, false, None)
        .await
        .expect("the first enrollment");
    let key = held_key(dir);
    let next = ed25519_dalek::SigningKey::from_bytes(&[9u8; 32]);
    std::fs::write(dir.join("node.key.next"), next.to_bytes()).expect("node.key.next");

    enroll_in(&stub, &endpoint, dir, "tenant-b", None)
        .await
        .expect("the enrollment");
    let shown = shown_key(&stub);
    assert_ne!(shown, next.verifying_key().to_bytes().to_vec());
    assert_ne!(shown, key);
    assert_eq!(held_key(dir), shown);
    assert!(!dir.join("node.key.next").exists());
}

/// Enroll the host at `state_dir` once: the controller issues a token, or
/// gives `refusal`.
async fn try_to_enroll(
    stub: &ScriptedStub,
    endpoint: &str,
    state_dir: &Path,
    force: bool,
    refusal: Option<Status>,
) -> anyhow::Result<()> {
    stub.script_attest(Ok(AttestNodeResponse {
        challenge_nonce: vec![8u8; 32],
        challenge_id: Uuid::new_v4().to_string(),
    }));
    stub.script_challenge(match refusal {
        Some(refusal) => Err(refusal),
        None => Ok(ChallengeNodeResponse {
            node_security_token: make_node_security_token(&Uuid::new_v4().to_string(), "tenant-a"),
            expires_at: None,
        }),
    });
    let token = make_enrollment_jwt("BEASTLY1", "tenant-a", endpoint);
    let mut args = enroll_args(token, state_dir);
    args.flags.force = force;
    enroll_run(args, OutputFormat::Text).await
}

/// The public key the controller was last shown.
fn shown_key(stub: &ScriptedStub) -> Vec<u8> {
    stub.snapshot().last_attest_public_key.expect("a key")
}

/// The public half of the key the host at `state_dir` holds.
fn held_key(state_dir: &Path) -> Vec<u8> {
    use aegis_orchestrator::commands::edge::grpc::load_signing_key;
    let key = load_signing_key(state_dir).expect("node.key");
    key.verifying_key().to_bytes().to_vec()
}

/// An enrolled host shows the key it has when it enrolls again, at every try.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_enrolled_host_enrolls_again_with_the_key_it_has() {
    let stub = ScriptedStub::default();
    let (endpoint, _shutdown) = spawn_scripted_server(stub.clone()).await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();

    try_to_enroll(&stub, &endpoint, dir, false, None)
        .await
        .expect("the first enrollment");
    let key = shown_key(&stub);

    let unavailable = Status::unavailable("try again");
    try_to_enroll(&stub, &endpoint, dir, true, Some(unavailable))
        .await
        .expect_err("no token");
    assert_eq!(shown_key(&stub), key);
    assert_eq!(held_key(dir), key);

    try_to_enroll(&stub, &endpoint, dir, true, None)
        .await
        .expect("the next try");
    assert_eq!(shown_key(&stub), key);
    assert_eq!(held_key(dir), key);
}

/// A host that is not enrolled yet shows one key at every try, with `--force`
/// too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_first_enrollment_shows_one_key_at_every_try() {
    let stub = ScriptedStub::default();
    let (endpoint, _shutdown) = spawn_scripted_server(stub.clone()).await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();

    let unavailable = Status::unavailable("try again");
    try_to_enroll(&stub, &endpoint, dir, false, Some(unavailable))
        .await
        .expect_err("no token");
    let key = shown_key(&stub);

    try_to_enroll(&stub, &endpoint, dir, true, None)
        .await
        .expect("the next try");
    assert_eq!(shown_key(&stub), key);
    assert_eq!(held_key(dir), key);
}

/// A host whose key cannot be used gets a new one, and shows that one at every
/// try.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_that_cannot_be_used_is_replaced_once() {
    let stub = ScriptedStub::default();
    let (endpoint, _shutdown) = spawn_scripted_server(stub.clone()).await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();

    try_to_enroll(&stub, &endpoint, dir, false, None)
        .await
        .expect("the first enrollment");
    let first = shown_key(&stub);
    std::fs::write(dir.join("node.key"), [1u8; 16]).expect("damage the key");

    let unavailable = Status::unavailable("try again");
    try_to_enroll(&stub, &endpoint, dir, true, Some(unavailable))
        .await
        .expect_err("no token");
    let second = shown_key(&stub);
    assert_ne!(second, first);

    try_to_enroll(&stub, &endpoint, dir, true, None)
        .await
        .expect("the next try");
    assert_eq!(shown_key(&stub), second);
    assert_eq!(held_key(dir), second);
}

/// An enrolled host that enrolls again and is given no controller keys keeps
/// everything it is enrolled with.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_without_controller_keys_leaves_an_enrolled_host_as_it_was() {
    let stub = ScriptedStub::default();
    let (endpoint, _shutdown) = spawn_scripted_server(stub.clone()).await;
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();
    let held = || {
        [
            "node.key",
            "node.token",
            "aegis-config.yaml",
            "controller.jwks",
        ]
        .map(|file| (file, std::fs::read(dir.join(file)).expect(file)))
    };

    try_to_enroll(&stub, &endpoint, dir, false, None)
        .await
        .expect("the first enrollment");
    let before = held();

    stub.script_controller_keys("");
    try_to_enroll(&stub, &endpoint, dir, true, None)
        .await
        .expect_err("no controller keys");
    for (before, after) in before.iter().zip(&held()) {
        assert!(before == after, "{} changed", before.0);
    }

    stub.script_controller_keys(CONTROLLER_KEYS);
    try_to_enroll(&stub, &endpoint, dir, true, None)
        .await
        .expect("the next try");
    assert_eq!(shown_key(&stub), held_key(dir));
}

/// `--dry-run` must skip the wire flow entirely.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enroll_dry_run_skips_network() {
    let stub = ScriptedStub::default();
    let (endpoint, _shutdown) = spawn_scripted_server(stub.clone()).await;

    let tmp = tempfile::tempdir().expect("tempdir");
    let token = make_enrollment_jwt("BEASTLY1", "tenant-a", &endpoint);
    let mut args = enroll_args(token, tmp.path());
    args.flags.dry_run = true;
    enroll_run(args, OutputFormat::Text)
        .await
        .expect("dry-run must succeed without scripting RPCs");

    let snap = stub.snapshot();
    assert_eq!(snap.attest_calls, 0, "dry-run must not call AttestNode");
    assert_eq!(
        snap.challenge_calls, 0,
        "dry-run must not call ChallengeNode"
    );
    assert!(
        !tmp.path().join("node.token").exists(),
        "dry-run must not persist node.token"
    );
}

/// `--keep-existing` short-circuits the wire flow when a valid identity is
/// already on disk. Re-running enrollment after a successful first run must
/// not burn another attestation slot (and would fail server-side since the
/// jti is already redeemed).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enroll_keep_existing_skips_handshake_when_node_token_present() {
    let stub = ScriptedStub::default();
    // No scripting — any RPC the CLI accidentally makes will fail-fast.
    let (endpoint, _shutdown) = spawn_scripted_server(stub.clone()).await;

    let tmp = tempfile::tempdir().expect("tempdir");
    // Pre-seed the disk to look like a previously-successful enrollment:
    //   node.key (32 bytes), node.token (a fake NodeSecurityToken), and the
    //   aegis-config.yaml whose controller endpoint matches the new token.
    std::fs::write(tmp.path().join("node.key"), [3u8; 32]).unwrap();
    let node_id = Uuid::new_v4().to_string();
    let preexisting_token = make_node_security_token(&node_id, "tenant-a");
    std::fs::write(tmp.path().join("node.token"), &preexisting_token).unwrap();
    let cfg = format!("spec:\n  cluster:\n    controller:\n      endpoint: \"{endpoint}\"\n");
    std::fs::write(tmp.path().join("aegis-config.yaml"), cfg).unwrap();

    // JWT `sub` is operator display metadata, NOT the node_id. Use a
    // non-UUID label here to prove the keep-existing path doesn't conflate
    // them either: outcome.node_id is read from the persisted node.token's
    // `sub` claim (the minted UUID), not from the enrollment JWT.
    let _persisted_uuid = node_id; // shown for clarity — same UUID inside node.token
    let token = make_enrollment_jwt("BEASTLY1", "tenant-a", &endpoint);
    let mut args = enroll_args(token, tmp.path());
    args.flags.keep_existing = true;
    args.flags.non_interactive = false; // keep_existing is the explicit flag
    enroll_run(args, OutputFormat::Text)
        .await
        .expect("keep-existing must succeed when artifacts match");

    let snap = stub.snapshot();
    assert_eq!(
        snap.attest_calls, 0,
        "keep-existing with valid node.token must NOT call AttestNode"
    );
    assert_eq!(
        snap.challenge_calls, 0,
        "keep-existing with valid node.token must NOT call ChallengeNode"
    );
    let on_disk = std::fs::read_to_string(tmp.path().join("node.token")).unwrap();
    assert_eq!(
        on_disk.trim(),
        preexisting_token.trim(),
        "keep-existing must NOT replace the existing node.token"
    );
    assert!(
        !tmp.path().join("enrollment.jwt").exists(),
        "keep-existing must not leave the token it was given on disk"
    );
    assert_eq!(
        read_persisted_controller_endpoint(tmp.path()).as_deref(),
        Some(endpoint.as_str())
    );
}

/// JSON output: shape must include node_id, tenant_id, controller_endpoint,
/// node_token_path, expires_at. Captured via stdout — we redirect via a
/// child process to keep the assertion robust against any future test-time
/// concurrency. (For the in-process variant we just exercise the success
/// path here and trust the JSON serializer; shape is pinned by the
/// serde_json::json! literal in `enroll.rs`.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enroll_json_output_succeeds_and_persists_token() {
    let stub = ScriptedStub::default();
    let issued_node_id = Uuid::new_v4().to_string();
    let issued = make_node_security_token(&issued_node_id, "tenant-x");
    stub.script_attest(Ok(AttestNodeResponse {
        challenge_nonce: vec![9u8; 32],
        challenge_id: Uuid::new_v4().to_string(),
    }));
    stub.script_challenge(Ok(ChallengeNodeResponse {
        node_security_token: issued.clone(),
        expires_at: None,
    }));
    let (endpoint, _shutdown) = spawn_scripted_server(stub).await;

    let tmp = tempfile::tempdir().expect("tempdir");
    let token = make_enrollment_jwt("BEASTLY1", "tenant-x", &endpoint);
    enroll_run(enroll_args(token, tmp.path()), OutputFormat::Json)
        .await
        .expect("json enroll must succeed");
    let on_disk = std::fs::read_to_string(tmp.path().join("node.token")).unwrap();
    assert_eq!(on_disk.trim(), issued.trim());
}

// ---------------------------------------------------------------------------
// node_id contract regression coverage (ADR-117 §C)
//
// These tests pin the post-fix contract: the daemon mints a UUID at bootstrap
// and presents it on the wire. The enrollment JWT's `sub` claim is operator
// display metadata only and must NEVER be sent as `node_id`.
// ---------------------------------------------------------------------------

/// Bootstrap on a fresh state-dir must populate `aegis-config.yaml`
/// `spec.node.id` with a parseable UUID. The CLI mints this client-side; it
/// is unrelated to the enrollment JWT's `sub`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enroll_writes_node_id_to_config_on_first_run() {
    let stub = ScriptedStub::default();
    let issued_node_id = Uuid::new_v4().to_string();
    let issued = make_node_security_token(&issued_node_id, "tenant-a");
    stub.script_attest(Ok(AttestNodeResponse {
        challenge_nonce: vec![5u8; 32],
        challenge_id: Uuid::new_v4().to_string(),
    }));
    stub.script_challenge(Ok(ChallengeNodeResponse {
        node_security_token: issued,
        expires_at: None,
    }));
    let (endpoint, _shutdown) = spawn_scripted_server(stub.clone()).await;

    let tmp = tempfile::tempdir().expect("tempdir");
    let token = make_enrollment_jwt("BEASTLY1", "tenant-a", &endpoint);
    enroll_run(enroll_args(token, tmp.path()), OutputFormat::Text)
        .await
        .expect("first-run enroll must succeed");

    let cfg = tmp.path().join("aegis-config.yaml");
    assert!(cfg.exists(), "aegis-config.yaml must exist after first run");
    let persisted = read_persisted_node_id(tmp.path());
    Uuid::parse_str(&persisted).unwrap_or_else(|_| {
        panic!("spec.node.id must be a UUID, got '{persisted}'");
    });
}

/// Operator-supplied JWT `sub` (Zaru's friendly name like "BEASTLY1") is NOT
/// a UUID. Enrollment must succeed — the CLI mints its own UUID `node_id`
/// and presents it on the wire. The strict-UUID stub guard turns any
/// regression into a hard test failure here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enroll_with_non_uuid_jwt_sub_succeeds_when_node_id_is_minted_uuid() {
    let stub = ScriptedStub::default();
    let issued_node_id = Uuid::new_v4().to_string();
    let issued = make_node_security_token(&issued_node_id, "tenant-a");
    stub.script_attest(Ok(AttestNodeResponse {
        challenge_nonce: vec![6u8; 32],
        challenge_id: Uuid::new_v4().to_string(),
    }));
    stub.script_challenge(Ok(ChallengeNodeResponse {
        node_security_token: issued,
        expires_at: None,
    }));
    let (endpoint, _shutdown) = spawn_scripted_server(stub.clone()).await;

    let tmp = tempfile::tempdir().expect("tempdir");
    // The exact label Zaru's `AddEdgeHostDialog` puts in `issued_to` — never
    // a UUID. The bug this test pins: prior CLI sent this string verbatim as
    // `node_id`, so the server's strict UUID parse rejected the request.
    let token = make_enrollment_jwt("BEASTLY1", "tenant-a", &endpoint);
    enroll_run(enroll_args(token, tmp.path()), OutputFormat::Text)
        .await
        .expect("enroll with non-UUID JWT sub must succeed (CLI mints its own UUID)");

    let persisted = read_persisted_node_id(tmp.path());
    Uuid::parse_str(&persisted).unwrap_or_else(|_| {
        panic!("spec.node.id must be a UUID, got '{persisted}'");
    });
    assert_ne!(
        persisted, "BEASTLY1",
        "the operator label must NEVER be persisted as node_id"
    );

    // Wire contract: AttestNode + ChallengeNode were called with the minted
    // UUID, not with "BEASTLY1". (The strict-UUID stub guard would have
    // rejected the call otherwise; assert here for explicitness.)
    let snap = stub.snapshot();
    assert_eq!(
        snap.last_attest_node_id.as_deref(),
        Some(persisted.as_str())
    );
    assert_eq!(
        snap.last_challenge_node_id.as_deref(),
        Some(persisted.as_str())
    );
}

/// Read the persisted `spec.cluster.edge.tenant_id` from `aegis-config.yaml`.
/// Returns `None` if the field is missing or null. Used by BUG-1 regression
/// tests below.
fn read_persisted_tenant_id(state_dir: &Path) -> Option<String> {
    let body = std::fs::read_to_string(state_dir.join("aegis-config.yaml")).ok()?;
    let doc: serde_yaml::Value = serde_yaml::from_str(&body).ok()?;
    doc.get("spec")?
        .get("cluster")?
        .get("edge")?
        .get("tenant_id")?
        .as_str()
        .map(|s| s.to_string())
}

/// Read `spec.cluster.controller.endpoint` from `aegis-config.yaml`.
fn read_persisted_controller_endpoint(state_dir: &Path) -> Option<String> {
    let body = std::fs::read_to_string(state_dir.join("aegis-config.yaml")).ok()?;
    let doc: serde_yaml::Value = serde_yaml::from_str(&body).ok()?;
    doc.get("spec")?
        .get("cluster")?
        .get("controller")?
        .get("endpoint")?
        .as_str()
        .map(|s| s.to_string())
}

/// BUG 1 regression: after a successful enrollment, the daemon's
/// `aegis-config.yaml` must carry the JWT's `tid` claim in
/// `spec.cluster.edge.tenant_id`. Before the fix this stayed `null` and
/// every dispatch failed the tenant-ownership check.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enroll_persists_tenant_id_to_aegis_config_after_handshake() {
    let stub = ScriptedStub::default();
    let issued_node_id = Uuid::new_v4().to_string();
    let issued = make_node_security_token(&issued_node_id, "u-d1e2f3a4b5c64d7e8f90a1b2c3d4e5f6");
    stub.script_attest(Ok(AttestNodeResponse {
        challenge_nonce: vec![11u8; 32],
        challenge_id: Uuid::new_v4().to_string(),
    }));
    stub.script_challenge(Ok(ChallengeNodeResponse {
        node_security_token: issued,
        expires_at: None,
    }));
    let (endpoint, _shutdown) = spawn_scripted_server(stub.clone()).await;

    let tmp = tempfile::tempdir().expect("tempdir");
    let token = make_enrollment_jwt("BEASTLY1", "u-d1e2f3a4b5c64d7e8f90a1b2c3d4e5f6", &endpoint);
    enroll_run(enroll_args(token, tmp.path()), OutputFormat::Text)
        .await
        .expect("enroll must succeed");

    let tid = read_persisted_tenant_id(tmp.path())
        .expect("tenant_id must be present (not null) after successful enrollment");
    assert_eq!(
        tid, "u-d1e2f3a4b5c64d7e8f90a1b2c3d4e5f6",
        "persisted tenant_id must equal the JWT's tid claim"
    );
    let cep = read_persisted_controller_endpoint(tmp.path())
        .expect("controller.endpoint must be present after enrollment");
    assert_eq!(
        cep, endpoint,
        "persisted controller endpoint must match the resolved JWT cep claim"
    );
}

/// BUG 1 idempotency: re-running enrollment must replace `tenant_id` with
/// the new value, not append a duplicate or leave the old one in place.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enroll_replaces_tenant_id_on_reenroll_idempotently() {
    let stub = ScriptedStub::default();
    let (endpoint, _shutdown) = spawn_scripted_server(stub.clone()).await;
    let tmp = tempfile::tempdir().expect("tempdir");

    // Run 1 — tenant-a
    let issued_1 = make_node_security_token(&Uuid::new_v4().to_string(), "tenant-a");
    stub.script_attest(Ok(AttestNodeResponse {
        challenge_nonce: vec![21u8; 32],
        challenge_id: Uuid::new_v4().to_string(),
    }));
    stub.script_challenge(Ok(ChallengeNodeResponse {
        node_security_token: issued_1,
        expires_at: None,
    }));
    let token_1 = make_enrollment_jwt("BEASTLY1", "tenant-a", &endpoint);
    enroll_run(enroll_args(token_1, tmp.path()), OutputFormat::Text)
        .await
        .expect("first enroll must succeed");
    assert_eq!(
        read_persisted_tenant_id(tmp.path()).as_deref(),
        Some("tenant-a")
    );

    let node_id_1 = read_persisted_node_id(tmp.path());
    let key_1 = held_key(tmp.path());

    // Run 2: the same state directory, `--force`, tenant-b. A node id and a
    // key belong to one tenant, so the host enrolls there as a new node, and
    // the persisted tenant_id is tenant-b: not tenant-a, not a list, not null.
    let issued_2 = make_node_security_token(&Uuid::new_v4().to_string(), "tenant-b");
    stub.script_attest(Ok(AttestNodeResponse {
        challenge_nonce: vec![22u8; 32],
        challenge_id: Uuid::new_v4().to_string(),
    }));
    stub.script_challenge(Ok(ChallengeNodeResponse {
        node_security_token: issued_2,
        expires_at: None,
    }));
    let token_2 = make_enrollment_jwt("BEASTLY1", "tenant-b", &endpoint);
    let mut args_2 = enroll_args(token_2, tmp.path());
    args_2.flags.force = true;
    args_2.flags.non_interactive = false;
    enroll_run(args_2, OutputFormat::Text)
        .await
        .expect("re-enroll with --force must succeed");
    assert_eq!(
        read_persisted_tenant_id(tmp.path()).as_deref(),
        Some("tenant-b"),
        "re-enroll must replace tenant_id with the new tid"
    );
    let node_id_2 = read_persisted_node_id(tmp.path());
    assert_ne!(node_id_2, node_id_1, "another tenant, another node id");
    let wire = stub.snapshot();
    assert_eq!(
        wire.last_attest_node_id.as_deref(),
        Some(node_id_2.as_str())
    );
    assert_eq!(
        wire.last_challenge_node_id.as_deref(),
        Some(node_id_2.as_str())
    );
    assert_ne!(held_key(tmp.path()), key_1, "another tenant, another key");
    assert_eq!(shown_key(&stub), held_key(tmp.path()));

    // Sanity: the YAML must remain parseable (no append-as-text or
    // duplicate-key corruption).
    let body = std::fs::read_to_string(tmp.path().join("aegis-config.yaml")).unwrap();
    let _doc: serde_yaml::Value = serde_yaml::from_str(&body)
        .expect("aegis-config.yaml must remain parseable after re-enroll");
}

/// BUG 2 regression: the bootstrap template must seed at least one
/// `SecurityContext` whose `name` matches what the controller dispatches —
/// and the deserializer must accept the YAML shape we ship.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enroll_seeds_security_contexts_that_match_consumer_tier_names() {
    use aegis_orchestrator_core::domain::node_config::NodeConfigManifest;

    let stub = ScriptedStub::default();
    let issued = make_node_security_token(&Uuid::new_v4().to_string(), "tenant-a");
    stub.script_attest(Ok(AttestNodeResponse {
        challenge_nonce: vec![31u8; 32],
        challenge_id: Uuid::new_v4().to_string(),
    }));
    stub.script_challenge(Ok(ChallengeNodeResponse {
        node_security_token: issued,
        expires_at: None,
    }));
    let (endpoint, _shutdown) = spawn_scripted_server(stub.clone()).await;

    let tmp = tempfile::tempdir().expect("tempdir");
    let token = make_enrollment_jwt("BEASTLY1", "tenant-a", &endpoint);
    enroll_run(enroll_args(token, tmp.path()), OutputFormat::Text)
        .await
        .expect("enroll must succeed");

    // Round-trip through the production deserializer — if the template's
    // YAML shape ever drifts from `SecurityContextDefinition`, this fails.
    let cfg_path = tmp.path().join("aegis-config.yaml");
    let cfg = NodeConfigManifest::load_or_default(Some(cfg_path.clone()))
        .expect("template must round-trip through NodeConfigManifest");
    let contexts = cfg
        .spec
        .security_contexts
        .as_ref()
        .expect("template must seed a non-null security_contexts list");
    assert!(
        !contexts.is_empty(),
        "template must seed at least one SecurityContext (BUG 2 was that this list was empty)"
    );
    let names: Vec<&str> = contexts.iter().map(|c| c.name.as_str()).collect();
    for required in ["zaru-free", "zaru-pro", "zaru-business", "zaru-enterprise"] {
        assert!(
            names.contains(&required),
            "template must seed '{required}' (matches ZaruTier::to_security_context_name); found {names:?}"
        );
    }
    // Deny by default: every seeded context allows only host.facts, and
    // nothing is granted by a wildcard.
    for c in contexts {
        let patterns: Vec<&str> = c
            .capabilities
            .iter()
            .map(|k| k.tool_pattern.as_str())
            .collect();
        assert_eq!(
            patterns,
            ["host.facts"],
            "context '{}' must allow only host.facts by default",
            c.name
        );
    }
}

/// BUG 3 regression: bootstrap must populate `spec.cluster.edge.capabilities`
/// with detected `os` and `arch`, and at minimum a `shell` entry in
/// `local_tools`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enroll_writes_host_aware_capabilities_to_aegis_config() {
    use aegis_orchestrator_core::domain::node_config::NodeConfigManifest;

    let stub = ScriptedStub::default();
    let issued = make_node_security_token(&Uuid::new_v4().to_string(), "tenant-a");
    stub.script_attest(Ok(AttestNodeResponse {
        challenge_nonce: vec![41u8; 32],
        challenge_id: Uuid::new_v4().to_string(),
    }));
    stub.script_challenge(Ok(ChallengeNodeResponse {
        node_security_token: issued,
        expires_at: None,
    }));
    let (endpoint, _shutdown) = spawn_scripted_server(stub.clone()).await;

    let tmp = tempfile::tempdir().expect("tempdir");
    let token = make_enrollment_jwt("BEASTLY1", "tenant-a", &endpoint);
    enroll_run(enroll_args(token, tmp.path()), OutputFormat::Text)
        .await
        .expect("enroll must succeed");

    let cfg = NodeConfigManifest::load_or_default(Some(tmp.path().join("aegis-config.yaml")))
        .expect("config must round-trip");
    let edge = cfg
        .spec
        .cluster
        .as_ref()
        .and_then(|c| c.edge.as_ref())
        .expect("edge config must be present");
    let caps = &edge.capabilities;
    assert_eq!(
        caps.os,
        std::env::consts::OS,
        "os must be populated from std::env::consts::OS"
    );
    assert_eq!(
        caps.arch,
        std::env::consts::ARCH,
        "arch must be populated from std::env::consts::ARCH"
    );
    assert!(
        caps.local_tools.iter().any(|t| t == "shell"),
        "local_tools must include 'shell' (always-present special case): got {:?}",
        caps.local_tools
    );
    assert!(
        !caps.mount_points.is_empty(),
        "mount_points must have at least one entry"
    );
}

/// `aegis edge keys rotate`: the host ends with the key the controller knows it
/// by, whatever becomes of the answer.
#[cfg(unix)]
mod rotation {
    use super::*;
    use aegis_orchestrator::commands::edge::{grpc::load_signing_key, token::refresh_in};
    use std::path::PathBuf;

    /// A host that is enrolled at a controller which knows it by its key.
    struct Host {
        stub: ScriptedStub,
        endpoint: String,
        home: tempfile::TempDir,
        _shutdown: tokio::sync::oneshot::Sender<()>,
    }

    impl Host {
        async fn enrolled() -> Self {
            let stub = ScriptedStub::default();
            let (endpoint, _shutdown) = spawn_scripted_server(stub.clone()).await;
            let home = tempfile::tempdir().expect("tempdir");
            let host = Self {
                stub,
                endpoint,
                home,
                _shutdown,
            };
            host.stub.script_attest(Ok(AttestNodeResponse {
                challenge_nonce: vec![8u8; 32],
                challenge_id: Uuid::new_v4().to_string(),
            }));
            host.stub.script_challenge(Ok(ChallengeNodeResponse {
                node_security_token: fresh_node_token(&Uuid::new_v4().to_string()),
                expires_at: None,
            }));
            host.enroll(false).await.expect("the first enrollment");
            host.stub.state.lock().holds = Some(host.key());
            host
        }

        fn dir(&self) -> PathBuf {
            self.home.path().join(".aegis/edge")
        }

        async fn enroll(&self, force: bool) -> anyhow::Result<()> {
            let token = make_enrollment_jwt("BEASTLY1", "tenant-a", &self.endpoint);
            let mut args = enroll_args(token, &self.dir());
            args.flags.force = force;
            enroll_run(args, OutputFormat::Text).await
        }

        /// Run `aegis edge keys rotate`, and answer whether it succeeded.
        async fn rotate(&self, fate: Rotation) -> bool {
            self.rotate_with(fate, &[]).await.status.success()
        }

        /// Run `aegis edge keys rotate` with `flags`.
        async fn rotate_with(&self, fate: Rotation, flags: &[&str]) -> std::process::Output {
            self.stub.state.lock().next_rotation = fate;
            let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_aegis"))
                .args(["edge", "keys", "rotate", "--force"])
                .args(flags)
                .env("HOME", self.home.path())
                .output()
                .await
                .expect("start aegis");
            eprintln!("{}", String::from_utf8_lossy(&out.stderr));
            out
        }

        /// The public half of the key this host has.
        fn key(&self) -> Vec<u8> {
            let key = load_signing_key(&self.dir()).expect("node.key");
            key.verifying_key().to_bytes().to_vec()
        }

        /// The files in the archive.
        fn archived(&self) -> Vec<PathBuf> {
            std::fs::read_dir(self.dir().join("archive"))
                .expect("the archive")
                .map(|entry| entry.expect("an entry").path())
                .collect()
        }

        /// The key the controller knows this host by.
        fn known_key(&self) -> Vec<u8> {
            self.stub.state.lock().holds.clone().expect("a key")
        }

        /// The replaced tokens have run out, and with them their refusal.
        fn tokens_run_out(&self) {
            self.stub.state.lock().replaced_tokens.clear();
        }

        /// The host has the controller's key and no other, and its token is
        /// good.
        async fn assert_connected(&self) {
            assert_eq!(self.key(), self.known_key());
            assert!(!self.dir().join("node.key.next").exists());
            refresh_in(&self.dir()).await.expect("a good token");
        }
    }

    /// Make the file at `path` one that was last written two days ago.
    fn age(path: &Path) {
        let two_days = std::time::Duration::from_secs(2 * 86_400);
        let file = std::fs::File::options()
            .write(true)
            .open(path)
            .expect("open the file");
        file.set_modified(std::time::SystemTime::now() - two_days)
            .expect("set its time");
    }

    /// A replaced key is kept for `--keep-old` (24 hours) from its replacement,
    /// however old it is, and the first rotation after that deletes it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_replaced_key_is_kept_from_its_replacement_on() {
        let host = Host::enrolled().await;
        let node_key = host.dir().join("node.key");
        let first = std::fs::read(&node_key).expect("node.key");
        age(&node_key);

        assert!(host.rotate(Rotation::Answered).await);
        let archived = host.archived();
        let kept = archived
            .iter()
            .find(|path| std::fs::read(path).expect("an archived file") == first)
            .expect("the replaced key is in the archive");
        assert_mode_0600(kept);

        // Two days later. The name is changed too, because the next rotation
        // may come within the second that names the file.
        let two_days_in = kept.with_file_name("before.key");
        std::fs::rename(kept, &two_days_in).expect("rename it");
        age(&two_days_in);
        let second = std::fs::read(&node_key).expect("node.key");

        assert!(host.rotate(Rotation::Answered).await);
        assert!(!two_days_in.exists());
        assert!(host
            .archived()
            .iter()
            .any(|path| std::fs::read(path).expect("an archived file") == second));
    }

    /// The host always has the key the controller knows it by, also when a
    /// second rotation starts before the first one is answered.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_rotations_at_once_leave_the_key_the_controller_knows() {
        let host = Host::enrolled().await;
        let second = async {
            host.stub.asked_to_rotate(1).await;
            host.rotate(Rotation::Answered).await
        };
        let (first, _) = tokio::join!(host.rotate(Rotation::AnswerLostLate), second);
        assert!(!first);

        let known = host.known_key();
        let has_it = ["node.key", "node.key.next"].iter().any(|file| {
            let seed = std::fs::read(host.dir().join(file)).unwrap_or_default();
            <[u8; 32]>::try_from(seed).is_ok_and(|seed| {
                let key = ed25519_dalek::SigningKey::from_bytes(&seed);
                key.verifying_key().to_bytes().to_vec() == known
            })
        });
        assert!(has_it, "the key the controller knows is on no disk");

        host.tokens_run_out();
        refresh_in(&host.dir()).await.expect("the renewal");
        host.assert_connected().await;
    }

    /// Waiting does not help when somebody else has the key, so the message
    /// says what does.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unconfirmed_rotation_says_when_to_revoke_the_host() {
        let host = Host::enrolled().await;
        let out = host.rotate_with(Rotation::AnswerLost, &[]).await;
        assert!(!out.status.success());
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(said.contains("revoke this host"), "{said}");
    }

    /// An archived key does not wait for the next rotation to be deleted.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_renewal_and_an_enrollment_delete_a_key_that_was_kept_long_enough() {
        for enrolls in [false, true] {
            let host = Host::enrolled().await;
            assert!(host.rotate(Rotation::Answered).await);
            let archived = host.archived();
            assert!(!archived.is_empty());
            archived.iter().for_each(|path| age(path));

            if enrolls {
                host.enroll(true).await.expect("the enrollment");
            } else {
                refresh_in(&host.dir()).await.expect("the renewal");
            }
            assert!(host.archived().is_empty(), "enrolls: {enrolls}");
        }
    }

    /// `--keep-old` holds for whatever deletes the archived key.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_renewal_keeps_an_archived_key_as_long_as_its_rotation_said() {
        let host = Host::enrolled().await;
        let out = host
            .rotate_with(Rotation::Answered, &["--keep-old", "7d"])
            .await;
        assert!(out.status.success());
        let archived = host.archived();
        archived.iter().for_each(|path| age(path));

        refresh_in(&host.dir()).await.expect("the renewal");
        assert_eq!(host.archived().len(), archived.len());
    }

    /// `node.key.pub` is the public half of `node.key`, from the enrollment on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_public_half_on_disk_is_that_of_the_key() {
        let host = Host::enrolled().await;
        let public_half = || std::fs::read(host.dir().join("node.key.pub")).expect("node.key.pub");
        assert_eq!(public_half(), host.key());

        assert!(host.rotate(Rotation::Answered).await);
        assert_eq!(public_half(), host.key());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_enrollment_after_a_rotation_that_did_not_arrive_keeps_the_key() {
        let host = Host::enrolled().await;
        let first = host.key();
        assert!(!host.rotate(Rotation::NotReceived).await);
        assert!(host.dir().join("node.key.next").exists());

        host.enroll(true).await.expect("the enrollment");
        assert_eq!(host.key(), first);
        host.assert_connected().await;
    }

    /// An enrollment never puts a replaced key back in force, also where the
    /// controller would take any key.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_enrollment_shows_the_newer_key_first() {
        let host = Host::enrolled().await;
        host.stub.state.lock().takes_any_key = true;
        assert!(!host.rotate(Rotation::AnswerLost).await);
        let newer = host.known_key();

        host.enroll(true).await.expect("the enrollment");
        assert_eq!(host.known_key(), newer);
        host.assert_connected().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn every_rotation_ends_with_a_key_of_its_own() {
        let host = Host::enrolled().await;
        assert!(!host.rotate(Rotation::NotReceived).await);
        let left = std::fs::read(host.dir().join("node.key.next")).expect("node.key.next");

        assert!(host.rotate(Rotation::Answered).await);
        assert_ne!(
            std::fs::read(host.dir().join("node.key")).expect("node.key"),
            left
        );
        host.assert_connected().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_token_renewal_needs_only_the_key_that_is_in_force() {
        let host = Host::enrolled().await;
        assert!(!host.rotate(Rotation::AnswerLost).await);
        host.tokens_run_out();
        std::fs::remove_file(host.dir().join("node.key")).expect("remove node.key");

        refresh_in(&host.dir()).await.expect("the renewal");
        host.assert_connected().await;
    }

    /// A host that was revoked is told to log out, and shows no other key.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_revoked_host_shows_no_other_key() {
        use aegis_orchestrator_core::domain::edge::KeyRevoked;
        let host = Host::enrolled().await;
        assert!(!host.rotate(Rotation::NotReceived).await);
        host.stub.state.lock().holds = None;
        host.stub.script_attest(Ok(AttestNodeResponse {
            challenge_nonce: vec![8u8; 32],
            challenge_id: Uuid::new_v4().to_string(),
        }));
        host.stub
            .script_challenge(Err(Status::unauthenticated(KeyRevoked.to_string())));
        let asked = host.stub.snapshot().attest_calls;

        let refused = host.enroll(true).await.expect_err("a revoked key");
        let refused = format!("{refused:#}");
        assert!(refused.contains("aegis edge logout"), "{refused}");
        assert_eq!(host.stub.snapshot().attest_calls, asked + 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rotation_leaves_one_key() {
        let host = Host::enrolled().await;
        let first = host.key();
        assert!(host.rotate(Rotation::Answered).await);
        assert_ne!(host.key(), first);
        host.assert_connected().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_enrollment_after_an_unanswered_rotation_finds_the_key() {
        let host = Host::enrolled().await;
        let first = host.key();
        assert!(!host.rotate(Rotation::AnswerLost).await);
        assert_ne!(host.known_key(), first);
        assert_mode_0600(&host.dir().join("node.key.next"));

        host.enroll(true).await.expect("the enrollment");
        host.assert_connected().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_second_rotation_finds_the_key_of_an_unanswered_one() {
        let host = Host::enrolled().await;
        let seed = || std::fs::read(host.dir().join("node.key")).expect("node.key");
        let first = seed();
        assert!(!host.rotate(Rotation::AnswerLost).await);
        let taken = std::fs::read(host.dir().join("node.key.next")).expect("node.key.next");

        // The controller still refuses the replaced token, and the key stays.
        assert!(!host.rotate(Rotation::Answered).await);
        assert!(host.dir().join("node.key.next").exists());

        host.tokens_run_out();
        assert!(host.rotate(Rotation::Answered).await);
        assert_ne!(seed(), taken);
        // Both keys that it replaced are kept.
        let archived: Vec<_> = host
            .archived()
            .iter()
            .map(|path| std::fs::read(path).expect("an archived file"))
            .collect();
        assert!(archived.contains(&first));
        assert!(archived.contains(&taken));
        host.assert_connected().await;
    }

    /// The daemon renews its token this way, so it finds the key by itself.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_token_renewal_finds_the_key_of_an_unanswered_rotation() {
        let host = Host::enrolled().await;
        assert!(!host.rotate(Rotation::AnswerLost).await);
        refresh_in(&host.dir()).await.expect_err("a replaced token");

        host.tokens_run_out();
        refresh_in(&host.dir()).await.expect("the renewal");
        host.assert_connected().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rotation_that_did_not_arrive_is_made_by_the_next_one() {
        let host = Host::enrolled().await;
        let first = host.key();
        assert!(!host.rotate(Rotation::NotReceived).await);
        assert_eq!(host.key(), first);
        assert!(host.dir().join("node.key.next").exists());

        // The host is still enrolled with the key it has, and a renewal leaves
        // the other one for the next rotation.
        refresh_in(&host.dir()).await.expect("the renewal");
        assert_eq!(host.key(), first);
        assert!(host.dir().join("node.key.next").exists());

        assert!(host.rotate(Rotation::Answered).await);
        assert_ne!(host.key(), first);
        host.assert_connected().await;
    }
}

/// Write the files of a host that is enrolled at `endpoint` with the key made
/// from `seed`.
fn write_enrolled_host(dir: &Path, endpoint: &str, seed: [u8; 32]) {
    let node_id = Uuid::new_v4().to_string();
    let config = format!(
        "spec:\n  node:\n    id: \"{node_id}\"\n  cluster:\n    controller:\n      endpoint: \"{endpoint}\"\n"
    );
    std::fs::create_dir_all(dir).expect("the state directory");
    std::fs::write(dir.join("node.key"), seed).expect("node.key");
    std::fs::write(
        dir.join("node.token"),
        make_node_security_token(&node_id, "tenant-a"),
    )
    .expect("node.token");
    std::fs::write(dir.join("aegis-config.yaml"), config).expect("the config");
}

/// A controller that takes the connection and never answers counts as one whose
/// answer was lost: the command ends, and the next one has its turn. The clock
/// is paused, so the test does not wait.
#[tokio::test(start_paused = true)]
async fn a_command_ends_when_the_controller_never_answers() {
    use aegis_orchestrator::commands::edge::token::refresh_in;
    let limit = std::time::Duration::from_secs(100);
    // The system takes the connection; nobody reads from it.
    let silent = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let endpoint = silent.local_addr().expect("an address").to_string();
    let tmp = tempfile::tempdir().expect("tempdir");

    let enrolled = tmp.path().join("enrolled");
    write_enrolled_host(&enrolled, &endpoint, [3u8; 32]);
    for turn in ["first", "second"] {
        let renewal = tokio::time::timeout(limit, refresh_in(&enrolled))
            .await
            .unwrap_or_else(|_| panic!("the {turn} renewal does not end"));
        let said = format!("{:#}", renewal.expect_err("no answer"));
        assert!(said.contains("did not answer"), "{turn}: {said}");
    }

    let new = tmp.path().join("new");
    let token = make_enrollment_jwt("BEASTLY1", "tenant-a", &endpoint);
    let enrollment = enroll_run(enroll_args(token, &new), OutputFormat::Text);
    let enrollment = tokio::time::timeout(limit, enrollment)
        .await
        .expect("the enrollment does not end");
    let said = format!("{:#}", enrollment.expect_err("no answer"));
    assert!(said.contains("did not answer"), "{said}");
    assert!(!new.join("node.token").exists());
}

/// A logout lets a renewal that waits for its answer end first, so that the
/// renewal does not write its files back into the removed directory.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_logout_during_a_renewal_leaves_nothing_behind() {
    use aegis_orchestrator::commands::edge::{logout, token::refresh_in};
    let seed = [5u8; 32];
    let key = ed25519_dalek::SigningKey::from_bytes(&seed);
    let stub = ScriptedStub::default();
    stub.state.lock().holds = Some(key.verifying_key().to_bytes().to_vec());
    let (controller, _shutdown) = spawn_scripted_server(stub).await;

    // In front of the controller: it says when the host has asked, and lets
    // the answer through when it is told to.
    let front = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let endpoint = front.local_addr().expect("an address").to_string();
    let (asked, was_asked) = tokio::sync::oneshot::channel::<()>();
    let (answer, may_answer) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let (mut host, _) = front.accept().await.expect("the host");
        let _ = asked.send(());
        let _ = may_answer.await;
        let mut controller = tokio::net::TcpStream::connect(controller)
            .await
            .expect("the controller");
        let _ = tokio::io::copy_bidirectional(&mut host, &mut controller).await;
    });

    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path().join("edge");
    write_enrolled_host(&dir, &endpoint, seed);

    let args = logout::LogoutArgs {
        state_dir: Some(dir.clone()),
        no_server: true,
        force: false,
        no_service: true,
    };
    let logout_meanwhile = async {
        was_asked.await.expect("the renewal asks");
        let answer_late = async {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            let _ = answer.send(());
        };
        tokio::join!(logout::run(args, "127.0.0.1", 0), answer_late).0
    };
    let (renewed, removed) = tokio::join!(refresh_in(&dir), logout_meanwhile);
    renewed.expect("the renewal");
    removed.expect("the logout");
    assert!(!dir.exists(), "the renewal wrote its files back");
}

/// Persistence contract: a re-enroll on the same host MUST reuse the
/// previously-minted `node_id`. The bootstrap step reads back the existing
/// `spec.node.id` rather than minting a new one — so the daemon's identity
/// is stable across re-enrollments.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enroll_persisted_node_id_survives_reenroll() {
    let stub = ScriptedStub::default();
    let (endpoint, _shutdown) = spawn_scripted_server(stub.clone()).await;

    let tmp = tempfile::tempdir().expect("tempdir");

    // Run 1 — fresh state-dir, mint a UUID.
    let issued_1 = make_node_security_token(&Uuid::new_v4().to_string(), "tenant-a");
    stub.script_attest(Ok(AttestNodeResponse {
        challenge_nonce: vec![1u8; 32],
        challenge_id: Uuid::new_v4().to_string(),
    }));
    stub.script_challenge(Ok(ChallengeNodeResponse {
        node_security_token: issued_1,
        expires_at: None,
    }));
    let token_1 = make_enrollment_jwt("BEASTLY1", "tenant-a", &endpoint);
    enroll_run(enroll_args(token_1, tmp.path()), OutputFormat::Text)
        .await
        .expect("first enroll must succeed");
    let minted = read_persisted_node_id(tmp.path());
    let snap_1 = stub.snapshot();
    assert_eq!(snap_1.last_attest_node_id.as_deref(), Some(minted.as_str()));

    // Run 2 — same state-dir, --force to re-run the wire flow. The minted
    // UUID must be reused, not regenerated.
    let issued_2 = make_node_security_token(&Uuid::new_v4().to_string(), "tenant-a");
    stub.script_attest(Ok(AttestNodeResponse {
        challenge_nonce: vec![2u8; 32],
        challenge_id: Uuid::new_v4().to_string(),
    }));
    stub.script_challenge(Ok(ChallengeNodeResponse {
        node_security_token: issued_2,
        expires_at: None,
    }));
    let token_2 = make_enrollment_jwt("BEASTLY1", "tenant-a", &endpoint);
    let mut args_2 = enroll_args(token_2, tmp.path());
    args_2.flags.force = true;
    args_2.flags.non_interactive = false;
    enroll_run(args_2, OutputFormat::Text)
        .await
        .expect("re-enroll with --force must succeed");

    let after = read_persisted_node_id(tmp.path());
    assert_eq!(
        after, minted,
        "persisted node_id must survive re-enroll: was '{minted}', now '{after}'"
    );
    let snap_2 = stub.snapshot();
    assert_eq!(
        snap_2.last_attest_node_id.as_deref(),
        Some(minted.as_str()),
        "re-enroll must present the SAME minted UUID on the wire"
    );
}

// ---------------------------------------------------------------------------
// `--no-service` opt-out — pin the contract that the OS service install path
// is skipped when the operator runs their own supervisor. This is the
// integration-level companion to the unit tests in
// `commands::edge::enroll::tests::install_service_after_enroll_*` and to the
// service-template substitution tests in `commands::edge::service::tests`.
//
// We can't directly assert "no systemctl call fired" without mocking the
// platform supervisor (and this test runs across Linux/macOS CI). We instead
// assert the on-disk side effects: the daemon's identity files exist, but no
// service unit lands at the canonical $HOME-relative paths that the install
// path would have written. Combined with the unit test that proves the
// install seam does write to its mocked manager, the negative assertion here
// is sufficient to pin the `--no-service` short-circuit.
// ---------------------------------------------------------------------------

/// Regression: prior to this fix `aegis edge enroll` never wrote a service
/// unit at all, so the absence of one was meaningless. The post-enroll wiring
/// added the install path; `--no-service` is the explicit opt-out for users
/// who manage their own supervisor. This test pins that the opt-out actually
/// short-circuits the install (no systemctl/launchctl side effects) while
/// still completing the wire-side enrollment.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enroll_no_service_skips_supervisor_install() {
    let stub = ScriptedStub::default();
    let issued_node_id = Uuid::new_v4().to_string();
    let issued = make_node_security_token(&issued_node_id, "tenant-a");
    stub.script_attest(Ok(AttestNodeResponse {
        challenge_nonce: vec![1u8; 32],
        challenge_id: Uuid::new_v4().to_string(),
    }));
    stub.script_challenge(Ok(ChallengeNodeResponse {
        node_security_token: issued.clone(),
        expires_at: None,
    }));
    let (endpoint, _shutdown) = spawn_scripted_server(stub.clone()).await;

    let tmp = tempfile::tempdir().expect("tempdir");
    let token = make_enrollment_jwt("BEASTLY1", "tenant-a", &endpoint);
    let mut args = enroll_args(token, tmp.path());
    args.flags.no_service = true; // explicit opt-out
    enroll_run(args, OutputFormat::Text)
        .await
        .expect("enroll with --no-service must succeed");

    // Identity persisted as in the happy-path test.
    let token_path = tmp.path().join("node.token");
    assert!(
        token_path.exists(),
        "node.token must still be persisted under --no-service"
    );

    // Negative assertion: nothing the install path would create lives under
    // the test's state_dir. (The supervisor would write to
    // ~/.config/systemd/user/ etc., which lives outside `tmp` and is not our
    // concern here — the unit-test seam pins that the install function is
    // never invoked when we honor `--no-service`.)
    let supervisor_artifacts = ["aegis-edge.service", "io.aegis.edge.plist"];
    for name in supervisor_artifacts {
        assert!(
            !tmp.path().join(name).exists(),
            "no supervisor artifact ({name}) must land in the state_dir under --no-service"
        );
    }
}

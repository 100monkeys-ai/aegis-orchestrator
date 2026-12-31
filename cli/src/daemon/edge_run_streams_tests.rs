// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a member puts together for the streams of runs on edge hosts, over
//! real gRPC connections: the service it offers them, and the calls it
//! collects them with from its own relay (zaru ITEM-907).

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use aegis_orchestrator_core::application::cluster::NodeTokenIssuer;
use aegis_orchestrator_core::application::edge::dispatch_to_edge::DispatchToEdgeService;
use aegis_orchestrator_core::domain::cluster::{NodePeerStatus, NodeRole};
use aegis_orchestrator_core::domain::edge::{
    EdgeCapabilities, EdgeConnectionState, EdgeDaemon, EdgeDaemonRepository, Enrolment,
};
use aegis_orchestrator_core::domain::edge_secrets::{EdgeSecretLog, SentSecret};
use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::network_layer::RunNetwork;
use aegis_orchestrator_core::domain::node_config::SealConfig;
use aegis_orchestrator_core::domain::runtime::{
    ContainerStepConfig, ContainerStepRunner, RunEndpoint,
};
use aegis_orchestrator_core::domain::secrets::{
    DomainDynamicSecret, SecretStore, SecretsError, SensitiveString,
};
use aegis_orchestrator_core::domain::shared_kernel::{ImagePullPolicy, NodeId, TenantId};
use aegis_orchestrator_core::domain::step_output::KeptOutput;
use aegis_orchestrator_core::domain::workflow::StateName;
use aegis_orchestrator_core::domain::workspace_secrets::SecretRef;
use aegis_orchestrator_core::infrastructure::aegis_cluster_proto::SealNodeEnvelope;
use aegis_orchestrator_core::infrastructure::aegis_edge_run_proto as wire;
use aegis_orchestrator_core::infrastructure::aegis_remote_storage_proto::remote_storage_service_server::RemoteStorageServiceServer;
use aegis_orchestrator_core::infrastructure::cluster::{
    GrpcPeerTransport, PgNodeClusterRepository, SelfIssuedToken,
};
use aegis_orchestrator_core::infrastructure::edge::runs_orders::ticket_to_sign;
use aegis_orchestrator_core::infrastructure::edge::service_runs::{
    EdgeRunService, FromEdgeStream, ToEdgeStream,
};
use aegis_orchestrator_core::infrastructure::edge::service_tickets::{RunTickets, Ticket};
use aegis_orchestrator_core::infrastructure::edge::service_transit::{COLLECT, COLLECTOR_METADATA};
use aegis_orchestrator_core::infrastructure::edge::service_uplink::ClusterMembers;
use aegis_orchestrator_core::infrastructure::edge::EdgeConnectionRegistry;
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::seal::signature::SecurityTokenIssuer;
use aegis_orchestrator_core::infrastructure::storage::RemoteStorageServiceHandler;
use ed25519_dalek::{Signer, SigningKey};
use futures::{stream, StreamExt};
use prost::Message as _;
use sqlx::postgres::PgPoolOptions;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tonic::transport::server::{Router, TcpIncoming};
use tonic::transport::Server;
use tonic::{Code, Request, Response, Status, Streaming};
use uuid::Uuid;
use wire::edge_run_network_client::EdgeRunNetworkClient;
use wire::edge_run_network_server::{EdgeRunNetwork, EdgeRunNetworkServer};

use super::edge_run_streams::{edge_run_service, offer};

/// A test key, used by no deployment.
const TEST_RSA_PRIVATE_PEM: &str =
    include_str!("../../../orchestrator/core/tests/fixtures/seal-test-rsa.pem");

/// The one enrolled host.
struct OneEdge(EdgeDaemon);

#[async_trait::async_trait]
impl EdgeDaemonRepository for OneEdge {
    async fn get(&self, node_id: &NodeId) -> anyhow::Result<Option<EdgeDaemon>> {
        Ok((self.0.node_id == *node_id).then(|| self.0.clone()))
    }
    async fn upsert(&self, _: &EdgeDaemon) -> anyhow::Result<()> {
        unimplemented!("not asked for a stream")
    }
    async fn list_by_tenant(&self, _: &TenantId) -> anyhow::Result<Vec<EdgeDaemon>> {
        unimplemented!("not asked for a stream")
    }
    async fn list_all(&self) -> anyhow::Result<Vec<EdgeDaemon>> {
        unimplemented!("not asked for a stream")
    }
    async fn update_status(&self, _: &NodeId, _: NodePeerStatus) -> anyhow::Result<()> {
        unimplemented!("not asked for a stream")
    }
    async fn record_heartbeat(&self, _: &NodeId) -> anyhow::Result<()> {
        unimplemented!("not asked for a stream")
    }
    async fn update_tags(&self, _: &NodeId, _: &[String]) -> anyhow::Result<()> {
        unimplemented!("not asked for a stream")
    }
    async fn update_display_name(&self, _: &NodeId, _: &str) -> anyhow::Result<()> {
        unimplemented!("not asked for a stream")
    }
    async fn update_capabilities(&self, _: &NodeId, _: &EdgeCapabilities) -> anyhow::Result<()> {
        unimplemented!("not asked for a stream")
    }
    async fn update_public_key(&self, _: &NodeId, _: &[u8]) -> anyhow::Result<()> {
        unimplemented!("not asked for a stream")
    }
    async fn delete(&self, _: &NodeId) -> anyhow::Result<()> {
        unimplemented!("not asked for a stream")
    }
}

/// A Transit that signs in OpenBao's form.
struct Transit;

#[async_trait::async_trait]
impl SecretStore for Transit {
    async fn read(
        &self,
        _: &str,
        _: &str,
    ) -> Result<HashMap<String, SensitiveString>, SecretsError> {
        unimplemented!("not asked for a stream")
    }
    async fn write(
        &self,
        _: &str,
        _: &str,
        _: HashMap<String, SensitiveString>,
    ) -> Result<(), SecretsError> {
        unimplemented!("not asked for a stream")
    }
    async fn generate_dynamic(
        &self,
        _: &str,
        _: &str,
    ) -> Result<DomainDynamicSecret, SecretsError> {
        unimplemented!("not asked for a stream")
    }
    async fn renew_lease(&self, _: &str, _: Duration) -> Result<Duration, SecretsError> {
        unimplemented!("not asked for a stream")
    }
    async fn revoke_lease(&self, _: &str) -> Result<(), SecretsError> {
        unimplemented!("not asked for a stream")
    }
    async fn transit_sign(&self, _: &str, _: &[u8]) -> Result<String, SecretsError> {
        Ok("vault:v1:c2lnbmF0dXJl".to_string())
    }
    async fn transit_verify(&self, _: &str, _: &[u8], _: &str) -> Result<bool, SecretsError> {
        unimplemented!("not asked for a stream")
    }
    async fn transit_encrypt(&self, _: &str, _: &[u8]) -> Result<String, SecretsError> {
        unimplemented!("not asked for a stream")
    }
    async fn transit_decrypt(&self, _: &str, _: &str) -> Result<Vec<u8>, SecretsError> {
        unimplemented!("not asked for a stream")
    }
}

/// Keeps the name of each secret a host is about to be sent.
#[derive(Default)]
struct Names(parking_lot::Mutex<Vec<String>>);

#[async_trait::async_trait]
impl EdgeSecretLog for Names {
    async fn sending(
        &self,
        _: &Enrolment,
        _: Option<&str>,
        secrets: &BTreeSet<String>,
    ) -> anyhow::Result<()> {
        self.0.lock().extend(secrets.iter().cloned());
        Ok(())
    }
    async fn sent(&self, _: &TenantId, _: &NodeId) -> anyhow::Result<Vec<SentSecret>> {
        unimplemented!("nobody reads the record here")
    }
}

/// A member of a cluster as the daemon puts it together, and its one host.
struct Member {
    recorded: Arc<Names>,
    me: Uuid,
    edge: Enrolment,
    host_key: SigningKey,
    tickets: RunTickets,
    service: Arc<EdgeRunService>,
}

fn member() -> Member {
    let (me, edge) = (Uuid::new_v4(), Uuid::new_v4());
    let host_key = SigningKey::from_bytes(&[5; 32]);
    let now = chrono::Utc::now();
    let host = EdgeDaemon {
        node_id: NodeId(edge),
        tenant_id: TenantId::consumer(),
        public_key: host_key.verifying_key().to_bytes().to_vec(),
        capabilities: EdgeCapabilities::default(),
        status: NodePeerStatus::Active,
        connection: EdgeConnectionState::Disconnected { since: now },
        last_heartbeat_at: None,
        enrolled_at: now,
        display_name: "a host".to_string(),
    };
    let edge = host.enrolment();
    let edges = Arc::new(OneEdge(host));
    let issuer = SecurityTokenIssuer::new(
        TEST_RSA_PRIVATE_PEM,
        "https://c.example",
        &SealConfig::default(),
    );
    let issuer = Arc::new(issuer.expect("the test key signs"));
    let dispatch = DispatchToEdgeService::new(edges.clone(), EdgeConnectionRegistry::new());
    // Asked for the address of another member alone, and there is none here.
    let nowhere = PgPoolOptions::new()
        .acquire_timeout(Duration::from_secs(1))
        .connect_lazy("postgres://aegis@aegis-edge-run-test.invalid:5432/aegis")
        .expect("a well-formed URL builds a lazy pool");
    let recorded = Arc::new(Names::default());
    let service = edge_run_service(
        NodeId(me),
        Arc::new(dispatch),
        edges.clone(),
        issuer.clone(),
        Arc::new(EventBus::new(16)),
        ClusterMembers {
            nodes: Arc::new(PgNodeClusterRepository::new(nowhere)),
            tls: None,
        },
        recorded.clone(),
    );
    Member {
        recorded,
        me,
        edge,
        host_key,
        tickets: RunTickets::new(issuer, edges),
        service,
    }
}

impl Member {
    /// The first message of a stream for a run that `member` holds, signed
    /// with `key`.
    fn hello(&self, member: Uuid, key: &SigningKey) -> wire::FromEdge {
        let ticket = self.tickets.issue(Ticket {
            edge: self.edge.clone(),
            run: Uuid::new_v4(),
            member,
        });
        // The key is held here, so it signs at once.
        let ticket = futures::executor::block_on(ticket).expect("a ticket");
        let signature = key.sign(&ticket_to_sign(&ticket)).to_bytes().to_vec();
        let hello = wire::Hello { ticket, signature };
        wire::FromEdge {
            message: Some(wire::from_edge::Message::Hello(hello)),
        }
    }
}

/// A cluster server with another of its services, before the streams of runs.
fn cluster_server() -> Router {
    let storage = RemoteStorageServiceServer::new(RemoteStorageServiceHandler);
    Server::builder().add_service(storage)
}

/// Serve `router` and answer its URL.
async fn served(router: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port");
    let url = format!("http://{}", listener.local_addr().expect("its address"));
    tokio::spawn(router.serve_with_incoming(TcpIncoming::from(listener)));
    url
}

async fn within<F: Future>(what: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(20), what)
        .await
        .expect("in time")
}

/// Why the member at `url` does not carry a stream that begins with `hello`.
async fn refusal(url: &str, hello: wire::FromEdge) -> Code {
    within(async {
        let client = EdgeRunNetworkClient::connect(url.to_string()).await;
        let messages = stream::iter([hello]).chain(stream::pending());
        let answered = client
            .expect("the member serves streams")
            .carry(Request::new(messages))
            .await;
        answered.map(|_| ()).expect_err("no run is here").code()
    })
    .await
}

/// The service reads the tickets of this cluster, knows its hosts and knows
/// which member it is. No run is placed on a host yet, so a stream that is in
/// order finds no run, and the others are told no more than that.
#[tokio::test]
async fn a_member_answers_the_streams_of_its_own_hosts() {
    let member = member();
    let url = served(offer(cluster_server(), Some(member.service.clone()), None)).await;

    let own = member.hello(member.me, &member.host_key);
    assert_eq!(refusal(&url, own).await, Code::NotFound);
    let stranger = member.hello(member.me, &SigningKey::from_bytes(&[6; 32]));
    assert_eq!(refusal(&url, stranger).await, Code::PermissionDenied);
    let anothers = member.hello(Uuid::new_v4(), &member.host_key);
    assert_eq!(refusal(&url, anothers).await, Code::Unavailable);
}

/// A step of `run` that is given one secret, named `deploy/key#token`.
fn step_with_a_secret(run: Uuid) -> ContainerStepConfig {
    let token = SecretRef::parse("deploy/key#token").expect("a reference");
    ContainerStepConfig {
        name: "build".to_string(),
        image: format!("ghcr.io/example/tool@sha256:{}", "a".repeat(64)),
        image_pull_policy: ImagePullPolicy::IfNotPresent,
        entrypoint: None,
        command: vec!["work".to_string()],
        stdin: None,
        env: HashMap::new(),
        workdir: None,
        volumes: Vec::new(),
        resources: None,
        registry_credentials: None,
        tenant_id: None,
        execution_id: ExecutionId(run),
        state_name: StateName::new("BUILD").expect("a state's name"),
        read_only_root_filesystem: false,
        run_as_user: None,
        network_mode: None,
        run_endpoint: Some(RunEndpoint {
            network: RunNetwork::name_for(run),
            address: "10.90.0.3".parse().expect("an address"),
            nal_address: "10.90.0.2".parse().expect("an address"),
        }),
        workflow_execution_id: None,
        files: Vec::new(),
        restore: Vec::new(),
        collect: Vec::new(),
        output: KeptOutput::of_a_run_step([(token, "canary".to_string())].into()),
    }
}

/// The runs a member holds record which secrets a host is sent in the record
/// the member was given. No host is connected here, so the step then fails.
#[tokio::test]
async fn a_members_runs_record_the_secrets_they_send() {
    let member = member();
    let run = Uuid::new_v4();
    let runs = member.service.runs();
    runs.place(run, member.edge.clone());
    let ended = within(runs.run_step(step_with_a_secret(run))).await;
    assert!(ended.is_err(), "a step ran on a host that is not connected");
    assert_eq!(*member.recorded.0.lock(), ["deploy/key#token"]);
}

/// A member without the parts of edge hosts serves as before.
#[tokio::test]
async fn a_member_with_no_edge_hosts_offers_no_streams() {
    let url = served(offer(cluster_server(), None, None)).await;
    let member = member();
    let own = member.hello(member.me, &member.host_key);
    assert_eq!(refusal(&url, own).await, Code::Unimplemented);
}

/// A relay that gives each call of `Collect` the stream of one host, and
/// hands on what the call proved itself with and what the core sends on it.
struct Relay {
    hello: wire::FromEdge,
    collected: mpsc::UnboundedSender<(Vec<u8>, Streaming<wire::ToEdge>)>,
}

#[tonic::async_trait]
impl EdgeRunNetwork for Relay {
    type CarryStream = ToEdgeStream;
    type CollectStream = FromEdgeStream;

    async fn carry(
        &self,
        _: Request<Streaming<wire::FromEdge>>,
    ) -> Result<Response<Self::CarryStream>, Status> {
        Err(Status::unimplemented("no host opens a stream here"))
    }

    async fn collect(
        &self,
        request: Request<Streaming<wire::ToEdge>>,
    ) -> Result<Response<Self::CollectStream>, Status> {
        let envelope = request
            .metadata()
            .get_bin(COLLECTOR_METADATA)
            .and_then(|envelope| envelope.to_bytes().ok())
            .and_then(|envelope| SealNodeEnvelope::decode(envelope).ok())
            .ok_or_else(|| Status::unauthenticated("no envelope"))?;
        let _ = self
            .collected
            .send((envelope.payload, request.into_inner()));
        let messages = stream::iter([Ok(self.hello.clone())]).chain(stream::pending());
        Ok(Response::new(messages.boxed()))
    }
}

/// The member calls its own relay with its own envelope, and the stream it is
/// given goes to the same service: that finds no run, and ends the call
/// without a word.
#[tokio::test]
async fn a_member_collects_from_its_relay_for_the_same_service() {
    let member = member();
    let (collected, mut calls) = mpsc::unbounded_channel();
    let hello = member.hello(member.me, &member.host_key);
    let relay = EdgeRunNetworkServer::new(Relay { hello, collected });
    let relay = served(Server::builder().add_service(relay)).await;
    let node_key = Arc::new(SigningKey::from_bytes(&[7; 32]));
    let tokens = NodeTokenIssuer::new(Arc::new(Transit), "edge-run-streams-test-key".to_string());
    let token = SelfIssuedToken::new(tokens, NodeId(member.me), NodeRole::Hybrid, String::new());
    let identity = GrpcPeerTransport::new(node_key, Arc::new(token));

    let own_relay = Some((Arc::new(identity), relay));
    let _router = offer(cluster_server(), Some(member.service.clone()), own_relay);

    let (proof, mut from_core) = within(calls.recv()).await.expect("a call");
    assert_eq!(proof, COLLECT);
    let said = within(from_core.message()).await;
    assert!(matches!(said, Ok(None)), "{said:?}");
}

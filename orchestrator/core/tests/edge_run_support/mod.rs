// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A member of a cluster with one edge host, for the tests of the streams of
//! runs on it (zaru ITEM-907).
#![allow(dead_code)]

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aegis_orchestrator_core::application::edge::dispatch_to_edge::DispatchToEdgeService;
use aegis_orchestrator_core::application::edge::prost_struct_to_json;
use aegis_orchestrator_core::domain::cluster::NodePeerStatus;
use aegis_orchestrator_core::domain::edge::{
    EdgeCapabilities, EdgeConnectionState, EdgeDaemon, EdgeDaemonRepository, Enrolment,
};
use aegis_orchestrator_core::domain::network_layer::{
    RunNetwork, RunNetworkError, RunNetworkKind, Subnet,
};
use aegis_orchestrator_core::domain::node_config::SealConfig;
use aegis_orchestrator_core::domain::shared_kernel::{NodeId, TenantId};
use aegis_orchestrator_core::infrastructure::aegis_cluster_proto::{
    edge_command::Command, EdgeCommand, EdgeResult,
};
pub use aegis_orchestrator_core::infrastructure::aegis_edge_run_proto as wire;
use aegis_orchestrator_core::infrastructure::edge::command_seal::{
    verify_command, EdgeCommandSigner,
};
use aegis_orchestrator_core::infrastructure::edge::edge_runs::{EdgeRuns, ToEdge};
use aegis_orchestrator_core::infrastructure::edge::runs_orders::{
    ticket_to_sign, EdgeRunOrder, OrderReader, USED_ORDERS_FILE,
};
use aegis_orchestrator_core::infrastructure::edge::service_orders::SealedEdgeOrders;
use aegis_orchestrator_core::infrastructure::edge::service_runs::{EdgeRunService, RunMembers};
use aegis_orchestrator_core::infrastructure::edge::service_tickets::RunTickets;
use aegis_orchestrator_core::infrastructure::edge::EdgeConnectionRegistry;
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::network_layer::forwarder::Listen;
use aegis_orchestrator_core::infrastructure::network_layer::run::SidecarRuntime;
use aegis_orchestrator_core::infrastructure::seal::signature::SecurityTokenIssuer;
use chrono::{DateTime, Utc};
use ed25519_dalek::{Signer, SigningKey};
use parking_lot::Mutex;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, UnixListener, UnixStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_stream::wrappers::{ReceiverStream, TcpListenerStream};
use tonic::transport::Channel;
use uuid::Uuid;
use wire::edge_run_network_client::EdgeRunNetworkClient;
use wire::edge_run_network_server::EdgeRunNetworkServer;

/// A test key, used by no deployment.
const TEST_RSA_PRIVATE_PEM: &str = include_str!("../fixtures/seal-test-rsa.pem");

/// How often a host is looked up here.
pub const LOOK_EVERY: Duration = Duration::from_millis(100);

/// One enrolled host, or none once it is revoked, and how often it was looked
/// up.
pub struct OneEdge(Mutex<Option<EdgeDaemon>>, AtomicUsize);

impl OneEdge {
    /// Every record of the same host here is of the same enrolment.
    pub fn new(edge: Uuid, key: &SigningKey) -> Arc<Self> {
        let now = DateTime::from_timestamp(1_767_000_000, 123_456_000).unwrap();
        let host = EdgeDaemon {
            node_id: NodeId(edge),
            tenant_id: TenantId::consumer(),
            public_key: key.verifying_key().to_bytes().to_vec(),
            capabilities: EdgeCapabilities::default(),
            status: NodePeerStatus::Active,
            connection: EdgeConnectionState::Disconnected { since: now },
            last_heartbeat_at: None,
            enrolled_at: now,
            display_name: "a host".to_string(),
        };
        Arc::new(Self(Mutex::new(Some(host)), AtomicUsize::new(0)))
    }

    pub fn revoke(&self) {
        *self.0.lock() = None;
    }

    pub fn enrolment(&self) -> Enrolment {
        self.0.lock().as_ref().expect("it is enrolled").enrolment()
    }

    /// The host was revoked and is enrolled anew, for `tenant`.
    pub fn enrol_anew(&self, tenant: TenantId) {
        let mut edge = self.0.lock();
        let edge = edge.as_mut().expect("it was enrolled");
        edge.tenant_id = tenant;
        edge.enrolled_at += chrono::Duration::seconds(1);
    }
}

#[async_trait::async_trait]
impl EdgeDaemonRepository for OneEdge {
    async fn get(&self, node_id: &NodeId) -> anyhow::Result<Option<EdgeDaemon>> {
        self.1.fetch_add(1, Ordering::SeqCst);
        let edge = self.0.lock().clone();
        Ok(edge.filter(|edge| edge.node_id == *node_id))
    }
    async fn upsert(&self, _: &EdgeDaemon) -> anyhow::Result<()> {
        unimplemented!("not asked by a run")
    }
    async fn list_by_tenant(&self, _: &TenantId) -> anyhow::Result<Vec<EdgeDaemon>> {
        unimplemented!("not asked by a run")
    }
    async fn list_all(&self) -> anyhow::Result<Vec<EdgeDaemon>> {
        unimplemented!("not asked by a run")
    }
    async fn update_status(&self, _: &NodeId, _: NodePeerStatus) -> anyhow::Result<()> {
        unimplemented!("not asked by a run")
    }
    async fn record_heartbeat(&self, _: &NodeId) -> anyhow::Result<()> {
        unimplemented!("not asked by a run")
    }
    async fn update_tags(&self, _: &NodeId, _: &[String]) -> anyhow::Result<()> {
        unimplemented!("not asked by a run")
    }
    async fn update_display_name(&self, _: &NodeId, _: &str) -> anyhow::Result<()> {
        unimplemented!("not asked by a run")
    }
    async fn update_capabilities(&self, _: &NodeId, _: &EdgeCapabilities) -> anyhow::Result<()> {
        unimplemented!("not asked by a run")
    }
    async fn update_public_key(&self, _: &NodeId, _: &[u8]) -> anyhow::Result<()> {
        unimplemented!("not asked by a run")
    }
    async fn delete(&self, _: &NodeId) -> anyhow::Result<()> {
        unimplemented!("not asked by a run")
    }
}

/// Where each member of the cluster is.
#[derive(Default)]
pub struct Members(pub Mutex<HashMap<Uuid, String>>);

#[async_trait::async_trait]
impl RunMembers for Members {
    async fn connect(&self, member: Uuid) -> Result<Channel, String> {
        let url = self.0.lock().get(&member).cloned();
        let url = url.ok_or("no such member")?;
        let endpoint = Channel::from_shared(url).map_err(|e| e.to_string())?;
        endpoint.connect().await.map_err(|e| e.to_string())
    }
}

/// A member of a cluster, and an edge host connected to it.
pub struct Core {
    pub edge: Uuid,
    /// The host's enrolment as the test begins.
    pub enrolled: Enrolment,
    pub me: Uuid,
    pub host_key: SigningKey,
    pub edges: Arc<OneEdge>,
    pub members: Arc<Members>,
    pub tickets: Arc<RunTickets>,
    pub runs: Arc<EdgeRuns>,
    pub orders: Arc<SealedEdgeOrders>,
    pub service: Arc<EdgeRunService>,
    /// The commands the host is sent.
    pub commands: tokio::sync::Mutex<mpsc::Receiver<EdgeCommand>>,
    pub registry: EdgeConnectionRegistry,
    pinned: String,
    pub url: String,
}

/// A member that serves runs, and a host `edge` connected to it.
pub async fn core(edge: Uuid) -> Arc<Core> {
    let issuer = SecurityTokenIssuer::new(
        TEST_RSA_PRIVATE_PEM,
        "https://c.example",
        &SealConfig::default(),
    );
    let issuer = Arc::new(issuer.unwrap());
    let host_key = SigningKey::from_bytes(&[5; 32]);
    let me = Uuid::new_v4();
    let edges = OneEdge::new(edge, &host_key);
    let registry = EdgeConnectionRegistry::new();
    let (to_host, commands) = mpsc::channel(16);
    // Kept for the test's life: its drop would disconnect the host.
    std::mem::forget(registry.register(NodeId(edge), to_host));
    let signer = Arc::new(EdgeCommandSigner::new(issuer.clone()));
    let pinned = signer.pinned_keys_document();
    let dispatch = Arc::new(DispatchToEdgeService::new(edges.clone(), registry.clone()));
    dispatch.set_command_signer(signer);
    let tickets = Arc::new(RunTickets::new(issuer.clone(), edges.clone()));
    let orders = Arc::new(SealedEdgeOrders::new(
        dispatch,
        edges.clone(),
        issuer,
        tickets.clone(),
        me,
    ));
    let events = Arc::new(EventBus::new(16));
    let minute = Duration::from_secs(60);
    let runs = Arc::new(EdgeRuns::new(orders.clone(), events, minute));
    let members = Arc::new(Members::default());
    let service = Arc::new(EdgeRunService::new(
        tickets.clone(),
        runs.clone(),
        me,
        members.clone(),
        LOOK_EVERY,
    ));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(EdgeRunNetworkServer::from_arc(service.clone()))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    Arc::new(Core {
        edge,
        enrolled: edges.enrolment(),
        me,
        host_key,
        edges,
        members,
        tickets,
        runs,
        orders,
        service,
        commands: tokio::sync::Mutex::new(commands),
        registry,
        pinned,
        url,
    })
}

/// A run whose host took the order to open it, and has no stream for it yet.
pub struct OpenRun {
    pub run: Uuid,
    pub ticket: String,
    /// Done once the run's stream is open.
    pub starting: JoinHandle<Result<String, RunNetworkError>>,
    /// The sidecar's sockets, which the orchestrator's network layer has.
    pub control: UnixListener,
    _conn: UnixListener,
    _dir: tempfile::TempDir,
}

pub type Opened = (mpsc::Sender<wire::FromEdge>, tonic::Streaming<wire::ToEdge>);

/// Open a stream at `url` with `ticket`, as a host that signs with `key`.
pub async fn dial(url: &str, ticket: &str, key: &SigningKey) -> Result<Opened, tonic::Status> {
    let signature = key.sign(&ticket_to_sign(ticket)).to_bytes().to_vec();
    dial_signed(url, ticket, signature).await
}

/// Open a stream at `url` with `ticket` and `signature`, whatever it signs.
pub async fn dial_signed(
    url: &str,
    ticket: &str,
    signature: Vec<u8>,
) -> Result<Opened, tonic::Status> {
    let (out, messages) = mpsc::channel(16);
    let hello = wire::Hello {
        ticket: ticket.to_string(),
        signature,
    };
    let message = Some(wire::from_edge::Message::Hello(hello));
    out.send(wire::FromEdge { message }).await.unwrap();
    let client = EdgeRunNetworkClient::connect(url.to_string()).await;
    let mut client = client.map_err(|e| tonic::Status::unavailable(e.to_string()))?;
    let answered = client.carry(ReceiverStream::new(messages)).await?;
    Ok((out, answered.into_inner()))
}

/// [`dial`], as a host that takes no more than a kilobyte or two of a stream
/// it does not read.
pub async fn dial_narrow(
    url: &str,
    ticket: &str,
    key: &SigningKey,
) -> Result<Opened, tonic::Status> {
    let (out, messages) = mpsc::channel(16);
    let hello = wire::Hello {
        ticket: ticket.to_string(),
        signature: key.sign(&ticket_to_sign(ticket)).to_bytes().to_vec(),
    };
    let message = Some(wire::from_edge::Message::Hello(hello));
    out.send(wire::FromEdge { message }).await.unwrap();
    let endpoint = Channel::from_shared(url.to_string()).unwrap();
    let channel = endpoint.initial_stream_window_size(1024).connect().await;
    let channel = channel.map_err(|e| tonic::Status::unavailable(e.to_string()))?;
    let mut client = EdgeRunNetworkClient::new(channel);
    let answered = client.carry(ReceiverStream::new(messages)).await?;
    Ok((out, answered.into_inner()))
}

/// Have the network layer of a run ask for so many ports that their list is
/// more than a stream of [`dial_narrow`] takes unread. Answers once `stream`
/// was told of them, with the layer's end of `control`.
pub async fn ask_for_many_ports(
    control: &UnixListener,
    stream: &mut tonic::Streaming<wire::ToEdge>,
) -> UnixStream {
    let ports: Vec<Listen> = (10_000..12_000).map(Listen::Tcp).collect();
    let lines: String = ports.iter().map(Listen::line).collect();
    let (mut control, _) = within(control.accept()).await.unwrap();
    control.write_all(lines.as_bytes()).await.unwrap();
    told_to_listen(stream, &ports).await;
    control
}

/// Of all the streams that were opened where `edges` is asked, one is left:
/// the host is looked up as often as for one.
pub async fn one_stream_is_left(edges: &OneEdge) {
    // The others end meanwhile.
    tokio::time::sleep(5 * LOOK_EVERY).await;
    let (before, began) = (edges.1.load(Ordering::SeqCst), Instant::now());
    tokio::time::sleep(10 * LOOK_EVERY).await;
    let looks = edges.1.load(Ordering::SeqCst) - before;
    let of_one = (began.elapsed().as_millis() / LOOK_EVERY.as_millis()) as usize;
    assert!(
        (1..=2 * of_one).contains(&looks),
        "{looks} looks, where one stream has {of_one}"
    );
}

impl Core {
    /// The next order the host is sent, checked as the host checks it, and
    /// answered as taken.
    pub async fn next_order(&self) -> EdgeRunOrder {
        self.next_order_and_deadline().await.0
    }

    /// [`Self::next_order`], and the seconds the host has for it.
    pub async fn next_order_and_deadline(&self) -> (EdgeRunOrder, i64) {
        let command = within(async { self.commands.lock().await.recv().await }).await;
        let command = command.unwrap().command;
        let Some(Command::InvokeTool(command)) = command else {
            panic!("the host was sent something else");
        };
        let edge = self.edge.to_string();
        verify_command(Some(&self.pinned), &edge, &command).unwrap();
        let args = prost_struct_to_json(command.args.as_ref().unwrap());
        // A host with a record of the orders it took, and none in it.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(USED_ORDERS_FILE), r#"{"ended":0,"ids":{}}"#).unwrap();
        let host = OrderReader::in_dir(dir.path(), Utc::now().timestamp());
        let order = host.read(Some(&self.pinned), &edge, &args);
        let taken = EdgeResult {
            ok: true,
            ..Default::default()
        };
        let id = Uuid::parse_str(&command.command_id).unwrap();
        self.registry.pending().complete(&id, taken);
        (order.unwrap(), command.deadline.unwrap().seconds)
    }

    /// Place a run on the host, up to where the host is to open its stream.
    pub async fn open_run(&self) -> OpenRun {
        let run = Uuid::new_v4();
        self.runs.place(run, self.enrolled.clone());
        let dir = tempfile::tempdir().unwrap();
        let control = UnixListener::bind(dir.path().join("control")).unwrap();
        let conn = UnixListener::bind(dir.path().join("conn")).unwrap();
        let network = |kind, subnet| RunNetwork {
            name: RunNetwork::name_of(kind, run),
            execution_id: run,
            kind,
            subnet: Some(Subnet::parse(subnet).unwrap()),
        };
        let steps = network(RunNetworkKind::Steps, "10.90.0.0/28");
        let services = network(RunNetworkKind::Services, "10.90.0.16/28");
        let (runs, path) = (self.runs.clone(), dir.path().to_path_buf());
        let starting =
            tokio::spawn(async move { runs.start(run, "", "", &path, &steps, &services).await });
        let EdgeRunOrder::Open { order, ticket } = self.next_order().await else {
            panic!("the first order opens the run");
        };
        assert_eq!(order.run, run);
        OpenRun {
            run,
            ticket,
            starting,
            control,
            _conn: conn,
            _dir: dir,
        }
    }
}

/// What a host that must not open a stream is told.
pub fn refusal(answer: Result<Opened, tonic::Status>) -> tonic::Code {
    answer.map(|_| ()).expect_err("refused").code()
}

/// The stream's next message says that it was accepted.
pub async fn accepted(stream: &mut tonic::Streaming<wire::ToEdge>) -> bool {
    let first = within(stream.message()).await;
    let first = first.ok().flatten().and_then(|first| first.message);
    matches!(first, Some(wire::to_edge::Message::Accepted(_)))
}

/// Read `stream` until the host is told to listen on `ports`.
pub async fn told_to_listen(stream: &mut tonic::Streaming<wire::ToEdge>, ports: &[Listen]) {
    let asked = ToEdge::Listens(BTreeSet::from_iter(ports.iter().copied()));
    loop {
        let message = within(stream.message()).await.unwrap().unwrap();
        if ToEdge::try_from(message).unwrap() == asked {
            return;
        }
    }
}

/// Read `stream` to its end, however it ends.
pub async fn ended(stream: &mut tonic::Streaming<wire::ToEdge>) {
    while let Ok(Some(_)) = within(stream.message()).await {}
}

pub async fn within<F: std::future::Future>(what: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(20), what)
        .await
        .expect("in time")
}

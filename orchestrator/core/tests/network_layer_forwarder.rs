// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! AEGIS ADR-169 D8, Amended 2026-12-19: on a host-process node the
//! network layer's sidecar, `aegis nal-forward`, forwards each connection
//! and DNS datagram from the run's networks to the in-process core over Unix
//! sockets, each opened with a PROXY v2 header naming the container. The
//! core reads the header, takes the container from its source and serves
//! the frontend for the port it connected to.
//!
//! | Clause | Test |
//! |---|---|
//! | PROXY v2 | `a_proxy_header_round_trips_for_v4_and_v6`, `anything_but_a_v2_proxy_header_is_refused` |
//! | Core, stream | `a_forwarded_connection_is_served_as_the_container_in_its_header` |
//! | Core, DNS | `a_forwarded_dns_datagram_is_answered_in_tcp_framing` |
//! | Core, ports | `the_layer_listens_on_dns_the_proxy_and_each_rules_port`, `a_port_no_policy_names_is_refused` |
//! | Sidecar | `the_sidecar_listens_where_the_core_asks_and_forwards_with_a_header`, `the_sidecar_carries_a_datagram_and_its_answer`, `the_sidecar_dials_a_peer_for_the_core`, `the_sidecar_exits_when_the_core_closes_its_control_socket` |

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};

use aegis_orchestrator_core::domain::network_decision::InternalHosts;
use aegis_orchestrator_core::domain::network_event::{
    NetworkEvent, NetworkEventContext, NetworkEventSink,
};
use aegis_orchestrator_core::infrastructure::network_layer::dns;
use aegis_orchestrator_core::infrastructure::network_layer::forwarder::{
    self, Listen, CONN_SOCKET, CONTROL_SOCKET, DIAL_SOCKET,
};
use aegis_orchestrator_core::infrastructure::network_layer::nal::{
    ContainerBinding, Dialer, Resolver, RunNal, Upstream, PROXY_PORT,
};
use aegis_orchestrator_core::infrastructure::network_layer::proxy_protocol::{
    read_header, ProxyHeader, Transport, SIGNATURE,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket, UnixListener};

const NAL: Ipv4Addr = Ipv4Addr::new(10, 89, 0, 2);
const STEP: Ipv4Addr = Ipv4Addr::new(10, 89, 0, 3);
const PUBLIC: IpAddr = IpAddr::V4(Ipv4Addr::new(93, 184, 215, 14));

#[derive(Default)]
struct Events(Mutex<Vec<NetworkEvent>>);

impl NetworkEventSink for Events {
    fn record(&self, event: NetworkEvent) {
        self.0.lock().unwrap().push(event);
    }
}

struct Public;

#[async_trait::async_trait]
impl Resolver for Public {
    async fn resolve(&self, _name: &str) -> io::Result<Vec<IpAddr>> {
        Ok(vec![PUBLIC])
    }
}

/// Dials every address at one loopback server.
struct ToLoopback(u16, Mutex<Vec<SocketAddr>>);

#[async_trait::async_trait]
impl Dialer for ToLoopback {
    async fn dial(&self, address: SocketAddr) -> io::Result<Box<dyn Upstream>> {
        self.1.lock().unwrap().push(address);
        Ok(Box::new(TcpStream::connect(("127.0.0.1", self.0)).await?))
    }
}

fn nal(upstream_port: u16) -> (RunNal, Arc<ToLoopback>, Arc<Events>) {
    let dialer = Arc::new(ToLoopback(upstream_port, Mutex::new(Vec::new())));
    let events = Arc::new(Events::default());
    let nal = RunNal::new(
        NAL,
        Arc::new(Public),
        dialer.clone(),
        InternalHosts::default(),
        events.clone(),
    );
    nal.bind_container(
        IpAddr::V4(STEP),
        ContainerBinding {
            policy: serde_yaml::from_str(
                "egress:\n  - host: db.example.com\n    ports: [5432]\n    protocol: tcp\n  - host: carbonforge.dev\n    ports: [443]\n    protocol: tls\npeers:\n  - service: postgres\n    ports: [5433]\n",
            )
            .unwrap(),
            context: NetworkEventContext {
                tenant_id: "u-test".into(),
                execution_id: uuid::Uuid::nil(),
                state_name: Some("BUILD".into()),
                container_role: "step".into(),
                workload_identity: None,
            },
            peers: HashMap::new(),
        },
    );
    (nal, dialer, events)
}

async fn echo_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = vec![0u8; 1024];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let mut answer = b"echo:".to_vec();
                answer.extend_from_slice(&buf[..n]);
                let _ = s.write_all(&answer).await;
                let _ = s.shutdown().await;
            });
        }
    });
    port
}

fn header(transport: Transport, port: u16) -> ProxyHeader {
    ProxyHeader {
        transport,
        source: SocketAddr::new(IpAddr::V4(STEP), 40000),
        destination: SocketAddr::new(IpAddr::V4(NAL), port),
    }
}

#[tokio::test]
async fn a_proxy_header_round_trips_for_v4_and_v6() {
    for h in [
        header(Transport::Stream, 5432),
        ProxyHeader {
            transport: Transport::Datagram,
            source: SocketAddr::new(IpAddr::V6(Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 3)), 5353),
            destination: SocketAddr::new(
                IpAddr::V6(Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 2)),
                53,
            ),
        },
    ] {
        let mut bytes = h.encode();
        assert_eq!(bytes[..12], SIGNATURE);
        bytes.extend_from_slice(b"rest");
        let mut reader = bytes.as_slice();
        assert_eq!(read_header(&mut reader).await.unwrap(), h);
        assert_eq!(reader, b"rest");
    }
}

#[tokio::test]
async fn anything_but_a_v2_proxy_header_is_refused() {
    let mut v1 = b"PROXY TCP4 10.89.0.3 10.89.0.2 40000 5432\r\n".to_vec();
    v1.resize(64, 0);
    assert!(read_header(&mut v1.as_slice()).await.is_err());
    let mut local = header(Transport::Stream, 5432).encode();
    local[12] = 0x20; // command LOCAL: no container named
    assert!(read_header(&mut local.as_slice()).await.is_err());
    let mut unix = header(Transport::Stream, 5432).encode();
    unix[13] = 0x31; // AF_UNIX
    assert!(read_header(&mut unix.as_slice()).await.is_err());
}

#[tokio::test]
async fn a_forwarded_connection_is_served_as_the_container_in_its_header() {
    let (nal, dialer, _) = nal(echo_server().await);
    let (mut client, server) = tokio::io::duplex(64 * 1024);
    let task = tokio::spawn(async move { nal.handle_forwarded(server).await });
    let mut opening = header(Transport::Stream, 5432).encode();
    opening.extend_from_slice(b"startup");
    client.write_all(&opening).await.unwrap();
    let mut answer = Vec::new();
    client.read_to_end(&mut answer).await.unwrap();
    assert_eq!(answer, b"echo:startup");
    drop(client);
    task.await.unwrap();
    assert_eq!(
        *dialer.1.lock().unwrap(),
        vec![SocketAddr::new(PUBLIC, 5432)]
    );
}

#[tokio::test]
async fn a_forwarded_dns_datagram_is_answered_in_tcp_framing() {
    let (nal, _, _) = nal(echo_server().await);
    for (name, expected) in [
        ("carbonforge.dev", (0, vec![NAL])),
        ("example.org", (3, vec![])),
    ] {
        let (mut client, server) = tokio::io::duplex(4096);
        let nal = nal.clone();
        let task = tokio::spawn(async move { nal.handle_forwarded(server).await });
        let query = dns::query(9, name, dns::TYPE_A);
        let mut opening = header(Transport::Datagram, 53).encode();
        opening.extend_from_slice(&(query.len() as u16).to_be_bytes());
        opening.extend_from_slice(&query);
        client.write_all(&opening).await.unwrap();
        let mut len = [0u8; 2];
        client.read_exact(&mut len).await.unwrap();
        let mut answer = vec![0u8; u16::from_be_bytes(len) as usize];
        client.read_exact(&mut answer).await.unwrap();
        assert_eq!(dns::read_answer(&answer).unwrap(), expected, "{name}");
        drop(client);
        task.await.unwrap();
    }
}

#[tokio::test]
async fn the_layer_listens_on_dns_the_proxy_and_each_rules_port() {
    let (nal, _, _) = nal(0);
    let listens: Vec<Listen> = nal.listens().into_iter().collect();
    assert_eq!(
        listens,
        vec![
            Listen::Tcp(53),
            Listen::Tcp(443),
            Listen::Tcp(PROXY_PORT),
            Listen::Tcp(5432),
            Listen::Tcp(5433),
            Listen::Udp(53),
        ]
    );
}

#[tokio::test]
async fn a_port_no_policy_names_is_refused() {
    let (nal, dialer, events) = nal(echo_server().await);
    let (mut client, server) = tokio::io::duplex(4096);
    let task = tokio::spawn(async move { nal.handle_forwarded(server).await });
    let mut opening = header(Transport::Stream, 6379).encode();
    opening.extend_from_slice(b"PING\r\n");
    client.write_all(&opening).await.unwrap();
    task.await.unwrap();
    assert!(dialer.1.lock().unwrap().is_empty());
    let events = events.0.lock().unwrap();
    assert!(
        matches!(
            events.as_slice(),
            [NetworkEvent::NetworkConnectionDenied { port: 6379, .. }]
        ),
        "{events:?}"
    );
}

/// A core that listens on a run directory's two sockets.
struct Core {
    _dir: tempfile::TempDir,
    run_dir: std::path::PathBuf,
    control: UnixListener,
    conn: UnixListener,
}

fn core() -> Core {
    let dir = tempfile::tempdir().unwrap();
    let run_dir = dir.path().to_path_buf();
    let control = UnixListener::bind(run_dir.join(CONTROL_SOCKET)).unwrap();
    let conn = UnixListener::bind(run_dir.join(CONN_SOCKET)).unwrap();
    Core {
        _dir: dir,
        run_dir,
        control,
        conn,
    }
}

async fn free_tcp_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[tokio::test]
async fn the_sidecar_listens_where_the_core_asks_and_forwards_with_a_header() {
    let core = core();
    let run_dir = core.run_dir.clone();
    let sidecar = tokio::spawn(async move { forwarder::run(&run_dir).await });
    let (mut control, _) = core.control.accept().await.unwrap();
    let port = free_tcp_port().await;
    control
        .write_all(Listen::Tcp(port).line().as_bytes())
        .await
        .unwrap();
    let mut client = loop {
        match TcpStream::connect(("127.0.0.1", port)).await {
            Ok(c) => break c,
            Err(_) => tokio::time::sleep(std::time::Duration::from_millis(20)).await,
        }
    };
    let client_address = client.local_addr().unwrap();
    client.write_all(b"hello").await.unwrap();
    let (mut forwarded, _) = core.conn.accept().await.unwrap();
    let h = read_header(&mut forwarded).await.unwrap();
    assert_eq!(h.transport, Transport::Stream);
    assert_eq!(h.source, client_address);
    assert_eq!(h.destination.port(), port);
    let mut hello = [0u8; 5];
    forwarded.read_exact(&mut hello).await.unwrap();
    assert_eq!(&hello, b"hello");
    forwarded.write_all(b"world").await.unwrap();
    drop(forwarded);
    let mut answer = Vec::new();
    client.read_to_end(&mut answer).await.unwrap();
    assert_eq!(answer, b"world");
    drop(control);
    sidecar.await.unwrap().unwrap();
}

#[tokio::test]
async fn the_sidecar_carries_a_datagram_and_its_answer() {
    let core = core();
    let run_dir = core.run_dir.clone();
    let sidecar = tokio::spawn(async move { forwarder::run(&run_dir).await });
    let (mut control, _) = core.control.accept().await.unwrap();
    let port = UdpSocket::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    control
        .write_all(Listen::Udp(port).line().as_bytes())
        .await
        .unwrap();
    let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let conn = core.conn;
    let answering = tokio::spawn(async move {
        let (mut forwarded, _) = conn.accept().await.unwrap();
        let h = read_header(&mut forwarded).await.unwrap();
        let mut len = [0u8; 2];
        forwarded.read_exact(&mut len).await.unwrap();
        let mut message = vec![0u8; u16::from_be_bytes(len) as usize];
        forwarded.read_exact(&mut message).await.unwrap();
        let mut answer = b"answer:".to_vec();
        answer.extend_from_slice(&message);
        let mut framed = (answer.len() as u16).to_be_bytes().to_vec();
        framed.extend_from_slice(&answer);
        forwarded.write_all(&framed).await.unwrap();
        h
    });
    let mut buf = [0u8; 64];
    let n = loop {
        client.send_to(b"query", ("127.0.0.1", port)).await.unwrap();
        match tokio::time::timeout(std::time::Duration::from_millis(200), client.recv(&mut buf))
            .await
        {
            Ok(n) => break n.unwrap(),
            Err(_) => continue,
        }
    };
    assert_eq!(&buf[..n], b"answer:query");
    let h = answering.await.unwrap();
    assert_eq!(h.transport, Transport::Datagram);
    assert_eq!(h.source, client.local_addr().unwrap());
    drop(control);
    sidecar.await.unwrap().unwrap();
}

#[tokio::test]
async fn the_sidecar_exits_when_the_core_closes_its_control_socket() {
    let core = core();
    let run_dir = core.run_dir.clone();
    let sidecar = tokio::spawn(async move { forwarder::run(&run_dir).await });
    let (control, _) = core.control.accept().await.unwrap();
    drop(control);
    tokio::time::timeout(std::time::Duration::from_secs(5), sidecar)
        .await
        .expect("the sidecar exits")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn the_sidecar_dials_a_peer_for_the_core() {
    let core = core();
    let run_dir = core.run_dir.clone();
    let sidecar = tokio::spawn(async move { forwarder::run(&run_dir).await });
    // The sidecar listens on `dial` before it connects to `control`.
    let (control, _) = core.control.accept().await.unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(core.run_dir.join(DIAL_SOCKET))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o777,
            0o600,
            "only the orchestrator's user may dial through it"
        );
    }
    let peer = echo_server().await;
    let mut stream = forwarder::dial_through(
        &core.run_dir.join(DIAL_SOCKET),
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), peer),
    )
    .await
    .unwrap();
    stream.write_all(b"select 1").await.unwrap();
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).await.unwrap();
    assert_eq!(answer, b"echo:select 1");
    drop(control);
    sidecar.await.unwrap().unwrap();
    assert!(!core.run_dir.join(DIAL_SOCKET).exists());
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! AEGIS ADR-169 D3, D4, D6, D7 and D11: the network layer's frontends for
//! one run, each connection carried over an in-memory stream from a source
//! address on the run's network, to upstreams on loopback.
//!
//! The resolver answers public addresses and the dialler takes each to a
//! loopback server by port, recording the address it was asked to dial: a
//! test sees the address the network layer pinned, and nothing leaves the
//! machine.
//!
//! | Clause | Test |
//! |---|---|
//! | D3 SNI pass-through | `a_tls_stream_is_routed_by_sni_and_passed_through_untouched` |
//! | D3 refusals | `a_name_outside_the_policy_no_sni_and_ech_are_denied_and_never_dialled` |
//! | D3 CONNECT and SNI | `a_connect_whose_sni_differs_from_its_target_is_denied`, `a_refused_connect_says_what_was_refused_in_its_answer` |
//! | D4 tcp stream | `a_tcp_rules_port_reaches_its_one_host` |
//! | D4 ssh | `an_ssh_rule_carries_a_stream_whose_server_speaks_first` |
//! | D6 peers | `a_step_reaches_its_peer_service_and_another_step_without_the_rule_is_refused` |
//! | D7 DNS | `run_dns_answers_admitted_names_with_the_nal_and_others_nxdomain`, `denied_names_are_counted_always_and_recorded_rate_limited` |
//! | D7 private answers | `a_name_resolving_to_a_private_address_is_refused` |
//! | D7 what a wildcard may not reach | `a_step_open_to_any_host_reaches_no_internal_host_and_no_address_of_the_operators_own` |
//! | HTTP by Host | `plain_http_is_routed_by_host` |
//! | D11 events | `an_admitted_connection_records_allowed_then_closed_with_its_bytes` |
//! | D11 summary | `each_container_has_its_own_count_of_what_was_carried_and_refused` |
//! | ADR-174 D5 builds | `an_image_builds_run_containers_reach_an_allowed_host_and_are_refused_a_disallowed_one` |

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};

use aegis_orchestrator_core::domain::network_decision::{DenyReason, InternalHosts};
use aegis_orchestrator_core::domain::network_event::{
    NetworkEvent, NetworkEventContext, NetworkEventSink,
};
use aegis_orchestrator_core::domain::network_policy::NetworkPolicy;
use aegis_orchestrator_core::infrastructure::network_layer::dns;
use aegis_orchestrator_core::infrastructure::network_layer::nal::{
    ContainerBinding, Dialer, Frontend, Resolver, RunNal, Upstream,
};
use aegis_orchestrator_core::infrastructure::network_layer::tls::client_hello_record;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::net::{TcpListener, TcpStream};

const NAL: Ipv4Addr = Ipv4Addr::new(10, 89, 0, 1);
const STEP: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 89, 0, 2));
const OTHER_STEP: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 89, 0, 3));
const PEER: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 89, 0, 4));
const PUBLIC: IpAddr = IpAddr::V4(Ipv4Addr::new(93, 184, 215, 14));

#[derive(Default)]
struct Events(Mutex<Vec<NetworkEvent>>);

impl NetworkEventSink for Events {
    fn record(&self, event: NetworkEvent) {
        self.0.lock().unwrap().push(event);
    }
}

impl Events {
    fn all(&self) -> Vec<NetworkEvent> {
        self.0.lock().unwrap().clone()
    }

    fn denials(&self) -> Vec<(Option<String>, u16, DenyReason)> {
        self.all()
            .into_iter()
            .filter_map(|e| match e {
                NetworkEvent::NetworkConnectionDenied {
                    host, port, reason, ..
                } => Some((host, port, reason)),
                _ => None,
            })
            .collect()
    }
}

struct Names(HashMap<String, Vec<IpAddr>>);

#[async_trait::async_trait]
impl Resolver for Names {
    async fn resolve(&self, name: &str) -> io::Result<Vec<IpAddr>> {
        Ok(self.0.get(name).cloned().unwrap_or_default())
    }
}

/// Takes every address to the loopback server of its port.
#[derive(Default)]
struct Loopback {
    ports: Mutex<HashMap<u16, u16>>,
    dialled: Mutex<Vec<SocketAddr>>,
}

#[async_trait::async_trait]
impl Dialer for Loopback {
    async fn dial(&self, address: SocketAddr) -> io::Result<Box<dyn Upstream>> {
        self.dialled.lock().unwrap().push(address);
        let port = self
            .ports
            .lock()
            .unwrap()
            .get(&address.port())
            .copied()
            .ok_or_else(|| io::Error::new(io::ErrorKind::ConnectionRefused, "no server"))?;
        Ok(Box::new(TcpStream::connect(("127.0.0.1", port)).await?))
    }
}

struct Run {
    nal: RunNal,
    events: Arc<Events>,
    dialer: Arc<Loopback>,
}

fn context(state: &str) -> NetworkEventContext {
    NetworkEventContext {
        tenant_id: "u-test".into(),
        execution_id: uuid::Uuid::nil(),
        state_name: Some(state.into()),
        container_role: "step".into(),
        workload_identity: None,
    }
}

fn policy(yaml: &str) -> NetworkPolicy {
    serde_yaml::from_str(yaml).unwrap()
}

const CI: &str = r#"
egress:
  - host: carbonforge.dev
    ports: [443]
    protocol: tls
  - host: github.com
    ports: [22]
    protocol: ssh
  - host: db.example.com
    ports: [5432]
    protocol: tcp
  - host: plain.example.com
    ports: [80]
    protocol: http
  - host: private.example.com
    ports: [443]
    protocol: tls
peers:
  - service: postgres
    ports: [5433]
"#;

fn run() -> Run {
    let names = Names(HashMap::from([
        ("carbonforge.dev".to_string(), vec![PUBLIC]),
        ("github.com".to_string(), vec![PUBLIC]),
        ("db.example.com".to_string(), vec![PUBLIC]),
        ("plain.example.com".to_string(), vec![PUBLIC]),
        (
            "private.example.com".to_string(),
            vec!["10.0.0.9".parse().unwrap()],
        ),
        ("example.org".to_string(), vec![PUBLIC]),
    ]));
    let events = Arc::new(Events::default());
    let dialer = Arc::new(Loopback::default());
    let nal = RunNal::new(
        NAL,
        Arc::new(names),
        dialer.clone(),
        InternalHosts::default(),
        events.clone(),
    );
    nal.bind_container(
        STEP,
        ContainerBinding {
            policy: policy(CI),
            context: context("BUILD"),
            peers: HashMap::from([("postgres".to_string(), PEER)]),
        },
    );
    nal.bind_container(
        OTHER_STEP,
        ContainerBinding {
            policy: policy(
                "egress:\n  - host: carbonforge.dev\n    ports: [443]\n    protocol: tls\n",
            ),
            context: context("LINT"),
            peers: HashMap::from([("postgres".to_string(), PEER)]),
        },
    );
    Run {
        nal,
        events,
        dialer,
    }
}

/// A loopback server that answers `greeting` first when given, then
/// echoes what it reads prefixed with `echo:`, and reports the first bytes
/// it read.
async fn upstream(
    run: &Run,
    port: u16,
    greeting: Option<&'static [u8]>,
) -> tokio::sync::oneshot::Receiver<Vec<u8>> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    run.dialer
        .ports
        .lock()
        .unwrap()
        .insert(port, listener.local_addr().unwrap().port());
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        if let Some(g) = greeting {
            s.write_all(g).await.unwrap();
        }
        let mut buf = vec![0u8; 8192];
        let n = s.read(&mut buf).await.unwrap_or(0);
        let read = buf[..n].to_vec();
        let mut answer = b"echo:".to_vec();
        answer.extend_from_slice(&read);
        let _ = s.write_all(&answer).await;
        let _ = s.shutdown().await;
        let _ = tx.send(read);
    });
    rx
}

fn connect(
    run: &Run,
    source: IpAddr,
    port: u16,
    frontend: Frontend,
) -> (DuplexStream, tokio::task::JoinHandle<()>) {
    let (client, server) = tokio::io::duplex(64 * 1024);
    let nal = run.nal.clone();
    let task = tokio::spawn(async move { nal.handle(server, source, port, frontend).await });
    (client, task)
}

async fn read_all(client: &mut DuplexStream) -> Vec<u8> {
    let mut out = Vec::new();
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        client.read_to_end(&mut out),
    )
    .await;
    out
}

#[tokio::test]
async fn a_tls_stream_is_routed_by_sni_and_passed_through_untouched() {
    let run = run();
    let received = upstream(&run, 443, None).await;
    let (mut client, task) = connect(&run, STEP, 443, Frontend::Tls);
    let mut hello = client_hello_record(Some("carbonforge.dev"), false);
    hello.extend_from_slice(b"after-hello");
    client.write_all(&hello).await.unwrap();
    let read = received.await.unwrap();
    assert!(read.starts_with(&client_hello_record(Some("carbonforge.dev"), false)));
    let answer = read_all(&mut client).await;
    assert!(answer.starts_with(b"echo:"), "{answer:?}");
    drop(client);
    task.await.unwrap();
    assert_eq!(
        *run.dialer.dialled.lock().unwrap(),
        vec![SocketAddr::new(PUBLIC, 443)]
    );
}

#[tokio::test]
async fn a_name_outside_the_policy_no_sni_and_ech_are_denied_and_never_dialled() {
    let run = run();
    for (record, reason) in [
        (
            client_hello_record(Some("example.org"), false),
            DenyReason::NotInPolicy,
        ),
        (client_hello_record(None, false), DenyReason::NoSni),
        (
            client_hello_record(Some("carbonforge.dev"), true),
            DenyReason::Ech,
        ),
    ] {
        let (mut client, task) = connect(&run, STEP, 443, Frontend::Tls);
        client.write_all(&record).await.unwrap();
        assert!(read_all(&mut client).await.is_empty());
        task.await.unwrap();
        assert_eq!(run.events.denials().last().unwrap().2, reason);
    }
    assert!(run.dialer.dialled.lock().unwrap().is_empty());
}

/// D11: what each container was refused, once each, and how many of its
/// connections were carried. Another container's are not among them.
#[tokio::test]
async fn each_container_has_its_own_count_of_what_was_carried_and_refused() {
    let run = run();
    let received = upstream(&run, 443, None).await;
    let (mut client, task) = connect(&run, STEP, 443, Frontend::Tls);
    let hello = client_hello_record(Some("carbonforge.dev"), false);
    client.write_all(&hello).await.unwrap();
    received.await.unwrap();
    read_all(&mut client).await;
    drop(client);
    task.await.unwrap();
    for _ in 0..2 {
        let (mut client, task) = connect(&run, STEP, 443, Frontend::Tls);
        let hello = client_hello_record(Some("example.org"), false);
        client.write_all(&hello).await.unwrap();
        read_all(&mut client).await;
        task.await.unwrap();
    }

    let step = run.nal.summary_of(STEP).unwrap();
    assert_eq!(step.allowed, 1);
    assert_eq!(step.denied, ["example.org:443"]);
    assert_eq!(step.denied_further, 0);
    let other = run.nal.summary_of(OTHER_STEP).unwrap();
    assert_eq!((other.allowed, other.denied.len()), (0, 0));
    assert!(run.nal.summary_of(PEER).is_none());
}

#[tokio::test]
async fn a_step_open_to_any_host_reaches_no_internal_host_and_no_address_of_the_operators_own() {
    let own: IpAddr = "93.184.215.20".parse().unwrap();
    let private: IpAddr = "10.0.0.5".parse().unwrap();
    let events = Arc::new(Events::default());
    let dialer = Arc::new(Loopback::default());
    let nal = RunNal::new(
        NAL,
        Arc::new(Names(HashMap::from([
            ("example.org".to_string(), vec![PUBLIC]),
            ("own.example.org".to_string(), vec![own]),
            ("registry.internal".to_string(), vec![private]),
        ]))),
        dialer.clone(),
        InternalHosts::new(["registry.internal"]).with_own_addresses([own]),
        events.clone(),
    );
    for (source, yaml) in [
        (STEP, "egress:\n  - host: \"*\"\n    ports: [443]\n"),
        (
            OTHER_STEP,
            "egress:\n  - host: own.example.org\n    ports: [443]\n    protocol: tls\n  - host: registry.internal\n    ports: [443]\n    protocol: tls\n",
        ),
    ] {
        nal.bind_container(
            source,
            ContainerBinding {
                policy: policy(yaml),
                context: context("RESEARCH"),
                peers: HashMap::new(),
            },
        );
    }
    let run = Run {
        nal,
        events,
        dialer,
    };
    for (host, reason) in [
        ("own.example.org", DenyReason::OwnAddress),
        ("registry.internal", DenyReason::PrivateAddress),
    ] {
        let (mut client, task) = connect(&run, STEP, 443, Frontend::Tls);
        client
            .write_all(&client_hello_record(Some(host), false))
            .await
            .unwrap();
        assert!(read_all(&mut client).await.is_empty(), "{host}");
        task.await.unwrap();
        assert_eq!(run.events.denials().last().unwrap().2, reason, "{host}");
    }
    assert!(run.dialer.dialled.lock().unwrap().is_empty());

    for (source, host, address) in [
        (STEP, "example.org", PUBLIC),
        (OTHER_STEP, "own.example.org", own),
        (OTHER_STEP, "registry.internal", private),
    ] {
        let received = upstream(&run, 443, None).await;
        let (mut client, task) = connect(&run, source, 443, Frontend::Tls);
        client
            .write_all(&client_hello_record(Some(host), false))
            .await
            .unwrap();
        received.await.unwrap();
        assert!(read_all(&mut client).await.starts_with(b"echo:"), "{host}");
        drop(client);
        task.await.unwrap();
        assert_eq!(
            run.dialer.dialled.lock().unwrap().last(),
            Some(&SocketAddr::new(address, 443)),
            "{host}"
        );
    }
}

#[tokio::test]
async fn a_connect_whose_sni_differs_from_its_target_is_denied() {
    let run = run();
    let (mut client, task) = connect(&run, STEP, 3128, Frontend::Proxy);
    client
        .write_all(b"CONNECT carbonforge.dev:443 HTTP/1.1\r\nHost: carbonforge.dev:443\r\n\r\n")
        .await
        .unwrap();
    let mut established = [0u8; 39];
    client.read_exact(&mut established).await.unwrap();
    assert!(established.starts_with(b"HTTP/1.1 200"));
    client
        .write_all(&client_hello_record(Some("evil.example.org"), false))
        .await
        .unwrap();
    task.await.unwrap();
    assert_eq!(
        run.events.denials(),
        vec![(
            Some("evil.example.org".to_string()),
            443,
            DenyReason::SniMismatch
        )]
    );
    assert!(run.dialer.dialled.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_refused_connect_says_what_was_refused_in_its_answer() {
    let run = run();
    let (mut client, task) = connect(&run, STEP, 3128, Frontend::Proxy);
    client
        .write_all(b"CONNECT example.org:443 HTTP/1.1\r\n\r\n")
        .await
        .unwrap();
    let answer = String::from_utf8(read_all(&mut client).await).unwrap();
    task.await.unwrap();
    assert!(answer.starts_with("HTTP/1.1 403 Forbidden"), "{answer}");
    assert!(
        answer.ends_with("the AEGIS network layer refused example.org:443: not_in_policy\n"),
        "{answer}"
    );
}

#[tokio::test]
async fn a_tcp_rules_port_reaches_its_one_host() {
    let run = run();
    let received = upstream(&run, 5432, None).await;
    let (mut client, task) = connect(&run, STEP, 5432, Frontend::Stream);
    client.write_all(b"startup").await.unwrap();
    assert_eq!(received.await.unwrap(), b"startup");
    assert_eq!(read_all(&mut client).await, b"echo:startup");
    drop(client);
    task.await.unwrap();
    assert_eq!(
        *run.dialer.dialled.lock().unwrap(),
        vec![SocketAddr::new(PUBLIC, 5432)]
    );
}

#[tokio::test]
async fn an_ssh_rule_carries_a_stream_whose_server_speaks_first() {
    let run = run();
    let _received = upstream(&run, 22, Some(b"SSH-2.0-test\r\n")).await;
    let (mut client, task) = connect(&run, STEP, 3128, Frontend::Proxy);
    client
        .write_all(b"CONNECT github.com:22 HTTP/1.1\r\n\r\n")
        .await
        .unwrap();
    let mut established = [0u8; 39];
    client.read_exact(&mut established).await.unwrap();
    let mut banner = [0u8; 14];
    client.read_exact(&mut banner).await.unwrap();
    assert_eq!(&banner, b"SSH-2.0-test\r\n");
    client.write_all(b"SSH-2.0-client\r\n").await.unwrap();
    drop(client);
    task.await.unwrap();
    // The same rule serves the run's own port 22, which run DNS points at.
    let _received = upstream(&run, 22, Some(b"SSH-2.0-test\r\n")).await;
    let (mut client, task) = connect(&run, STEP, 22, Frontend::Stream);
    let mut banner = [0u8; 14];
    client.read_exact(&mut banner).await.unwrap();
    assert_eq!(&banner, b"SSH-2.0-test\r\n");
    drop(client);
    task.await.unwrap();
}

#[tokio::test]
async fn a_step_reaches_its_peer_service_and_another_step_without_the_rule_is_refused() {
    let run = run();
    let received = upstream(&run, 5433, None).await;
    // DNS: the step with the peer rule resolves the service; the other does not.
    let (rcode, addresses) = dns::read_answer(
        &run.nal
            .dns_answer(STEP, &dns::query(1, "postgres", dns::TYPE_A))
            .unwrap(),
    )
    .unwrap();
    assert_eq!((rcode, addresses), (0, vec![NAL]));
    let (rcode, _) = dns::read_answer(
        &run.nal
            .dns_answer(OTHER_STEP, &dns::query(2, "postgres", dns::TYPE_A))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(rcode, 3);
    let (mut client, task) = connect(&run, STEP, 5433, Frontend::Stream);
    client.write_all(b"SELECT 1").await.unwrap();
    assert_eq!(received.await.unwrap(), b"SELECT 1");
    drop(client);
    task.await.unwrap();
    assert_eq!(
        *run.dialer.dialled.lock().unwrap(),
        vec![SocketAddr::new(PEER, 5433)]
    );
    let (mut client, task) = connect(&run, OTHER_STEP, 5433, Frontend::Stream);
    assert!(read_all(&mut client).await.is_empty());
    task.await.unwrap();
    assert_eq!(
        run.events.denials().last().unwrap().2,
        DenyReason::NotInPolicy
    );
    assert_eq!(run.dialer.dialled.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn run_dns_answers_admitted_names_with_the_nal_and_others_nxdomain() {
    let run = run();
    let ask = |source: IpAddr, name: &str, qtype: u16| {
        dns::read_answer(
            &run.nal
                .dns_answer(source, &dns::query(7, name, qtype))
                .unwrap(),
        )
        .unwrap()
    };
    assert_eq!(ask(STEP, "carbonforge.dev", dns::TYPE_A), (0, vec![NAL]));
    assert_eq!(ask(STEP, "CarbonForge.Dev.", dns::TYPE_A), (0, vec![NAL]));
    assert_eq!(ask(STEP, "github.com", dns::TYPE_A), (0, vec![NAL]));
    // An admitted name has no AAAA and no HTTPS record.
    assert_eq!(ask(STEP, "carbonforge.dev", dns::TYPE_AAAA), (0, vec![]));
    assert_eq!(ask(STEP, "carbonforge.dev", 65), (0, vec![]));
    assert_eq!(ask(STEP, "example.org", dns::TYPE_A), (3, vec![]));
    assert_eq!(ask(OTHER_STEP, "github.com", dns::TYPE_A), (3, vec![]));
    // A source that is not a container of the run gets nothing.
    let stranger: IpAddr = "10.89.0.99".parse().unwrap();
    assert_eq!(ask(stranger, "carbonforge.dev", dns::TYPE_A), (3, vec![]));
}

#[tokio::test]
async fn denied_names_are_counted_always_and_recorded_rate_limited() {
    let run = run();
    for i in 0..12 {
        run.nal
            .dns_answer(STEP, &dns::query(i, "tracker.example", dns::TYPE_A))
            .unwrap();
    }
    run.nal
        .dns_answer(STEP, &dns::query(99, "other.example", dns::TYPE_AAAA))
        .unwrap();
    let recorded: Vec<(String, u16, u64)> = run
        .events
        .all()
        .into_iter()
        .filter_map(|e| match e {
            NetworkEvent::NetworkDnsDenied {
                name,
                query_type,
                count,
                context,
                ..
            } => {
                assert_eq!(context.state_name.as_deref(), Some("BUILD"));
                Some((name, query_type, count))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        recorded,
        vec![
            ("tracker.example".to_string(), 1, 1),
            ("tracker.example".to_string(), 1, 10),
            ("other.example".to_string(), 28, 1),
        ]
    );
}

#[tokio::test]
async fn a_name_resolving_to_a_private_address_is_refused() {
    let run = run();
    let (mut client, task) = connect(&run, STEP, 443, Frontend::Tls);
    client
        .write_all(&client_hello_record(Some("private.example.com"), false))
        .await
        .unwrap();
    assert!(read_all(&mut client).await.is_empty());
    task.await.unwrap();
    assert_eq!(
        run.events.denials(),
        vec![(
            Some("private.example.com".to_string()),
            443,
            DenyReason::PrivateAddress
        )]
    );
    assert!(run.dialer.dialled.lock().unwrap().is_empty());
}

#[tokio::test]
async fn plain_http_is_routed_by_host() {
    let run = run();
    let received = upstream(&run, 80, None).await;
    let (mut client, task) = connect(&run, STEP, 80, Frontend::Http);
    let request = b"GET / HTTP/1.1\r\nHost: plain.example.com\r\n\r\n";
    client.write_all(request).await.unwrap();
    assert_eq!(received.await.unwrap(), request);
    drop(client);
    task.await.unwrap();
    // Through the proxy, in absolute form, it reaches the host in origin form.
    let received = upstream(&run, 80, None).await;
    let (mut client, task) = connect(&run, STEP, 3128, Frontend::Proxy);
    client
        .write_all(b"GET http://plain.example.com/x HTTP/1.1\r\nHost: plain.example.com\r\n\r\n")
        .await
        .unwrap();
    assert_eq!(
        received.await.unwrap(),
        b"GET /x HTTP/1.1\r\nHost: plain.example.com\r\n\r\n"
    );
    drop(client);
    task.await.unwrap();
    // Another step's policy does not admit it.
    let (mut client, task) = connect(&run, OTHER_STEP, 80, Frontend::Http);
    client.write_all(request).await.unwrap();
    assert!(read_all(&mut client).await.is_empty());
    task.await.unwrap();
}

#[tokio::test]
async fn an_admitted_connection_records_allowed_then_closed_with_its_bytes() {
    let run = run();
    let _received = upstream(&run, 5432, None).await;
    let (mut client, task) = connect(&run, STEP, 5432, Frontend::Stream);
    client.write_all(b"12345").await.unwrap();
    assert_eq!(read_all(&mut client).await, b"echo:12345");
    drop(client);
    task.await.unwrap();
    let events = run.events.all();
    assert_eq!(events.len(), 2, "{events:?}");
    let NetworkEvent::NetworkConnectionAllowed {
        connection_id,
        rule,
        host,
        port,
        resolved_address,
        context,
        ..
    } = &events[0]
    else {
        panic!("{events:?}");
    };
    assert_eq!(rule, "db.example.com:5432 tcp");
    assert_eq!(
        (host.as_str(), *port, *resolved_address),
        ("db.example.com", 5432, PUBLIC)
    );
    assert_eq!(context.state_name.as_deref(), Some("BUILD"));
    let NetworkEvent::NetworkConnectionClosed {
        connection_id: closed,
        bytes_in,
        bytes_out,
        ..
    } = &events[1]
    else {
        panic!("{events:?}");
    };
    assert_eq!(closed, connection_id);
    assert_eq!((*bytes_in, *bytes_out), (10, 5));
}

/// AEGIS ADR-174 D5: an image build's `RUN` containers share the build's
/// one address on the step network, and are held to the build state's policy
/// as a ContainerRun step is: run DNS and the proxy its build args name
/// admit the declared host and refuse any other, and at the build's end the
/// address reaches nothing.
#[tokio::test]
async fn an_image_builds_run_containers_reach_an_allowed_host_and_are_refused_a_disallowed_one() {
    let run = run();
    let build = IpAddr::V4(Ipv4Addr::new(10, 89, 0, 13));
    run.nal.bind_container(
        build,
        ContainerBinding {
            policy: policy(
                "egress:\n  - host: carbonforge.dev\n    ports: [443]\n    protocol: tls\n",
            ),
            context: context("IMAGE"),
            peers: HashMap::new(),
        },
    );

    let ask = |source: IpAddr, id: u16, name: &str| {
        dns::read_answer(
            &run.nal
                .dns_answer(source, &dns::query(id, name, dns::TYPE_A))
                .unwrap(),
        )
        .unwrap()
    };
    assert_eq!(ask(build, 1, "carbonforge.dev"), (0, vec![NAL]));
    assert_eq!(ask(build, 2, "example.org").0, 3);

    let received = upstream(&run, 443, None).await;
    let (mut client, task) = connect(&run, build, 3128, Frontend::Proxy);
    client
        .write_all(b"CONNECT carbonforge.dev:443 HTTP/1.1\r\nHost: carbonforge.dev:443\r\n\r\n")
        .await
        .unwrap();
    let mut established = [0u8; 39];
    client.read_exact(&mut established).await.unwrap();
    assert!(established.starts_with(b"HTTP/1.1 200"));
    let hello = client_hello_record(Some("carbonforge.dev"), false);
    client.write_all(&hello).await.unwrap();
    assert!(received.await.unwrap().starts_with(&hello));
    drop(client);
    task.await.unwrap();
    assert_eq!(
        *run.dialer.dialled.lock().unwrap(),
        vec![SocketAddr::new(PUBLIC, 443)]
    );

    let (mut client, task) = connect(&run, build, 3128, Frontend::Proxy);
    client
        .write_all(b"CONNECT example.org:443 HTTP/1.1\r\n\r\n")
        .await
        .unwrap();
    let answer = String::from_utf8(read_all(&mut client).await).unwrap();
    task.await.unwrap();
    assert!(answer.starts_with("HTTP/1.1 403 Forbidden"), "{answer}");
    assert_eq!(
        run.events.denials().last().unwrap().2,
        DenyReason::NotInPolicy
    );
    assert_eq!(run.dialer.dialled.lock().unwrap().len(), 1);

    run.nal.unbind_container(build);
    assert_eq!(ask(build, 3, "carbonforge.dev").0, 3);
}

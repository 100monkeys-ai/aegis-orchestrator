// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! AEGIS ADR-169 D9 as amended 2026-12-23 (zaru ITEM-905): an agent reaches
//! the orchestrator's dispatch endpoint through its run's network layer, and
//! no other container of the run does.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};

use aegis_orchestrator_core::domain::network_decision::{DenyReason, InternalHosts};
use aegis_orchestrator_core::domain::network_event::{
    NetworkEvent, NetworkEventContext, NetworkEventSink,
};
use aegis_orchestrator_core::domain::network_policy::NetworkPolicy;
use aegis_orchestrator_core::infrastructure::network_layer::forwarder::Listen;
use aegis_orchestrator_core::infrastructure::network_layer::nal::{
    ContainerBinding, DirectDialer, Frontend, Resolver, RunNal, DISPATCH_PORT,
};
use aegis_orchestrator_core::infrastructure::network_layer::proxy_protocol::{
    ProxyHeader, Transport,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const NAL: Ipv4Addr = Ipv4Addr::new(10, 89, 0, 2);
const AGENT: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 89, 0, 3));
const STEP: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 89, 0, 4));

#[derive(Default)]
struct Events(Mutex<Vec<NetworkEvent>>);

impl NetworkEventSink for Events {
    fn record(&self, event: NetworkEvent) {
        self.0.lock().unwrap().push(event);
    }
}

impl Events {
    fn denials(&self) -> Vec<(String, u16, DenyReason)> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| match event {
                NetworkEvent::NetworkConnectionDenied {
                    context,
                    port,
                    reason,
                    ..
                } => Some((context.container_role.clone(), *port, *reason)),
                _ => None,
            })
            .collect()
    }
}

struct NoNames;

#[async_trait::async_trait]
impl Resolver for NoNames {
    async fn resolve(&self, _: &str) -> io::Result<Vec<IpAddr>> {
        Ok(Vec::new())
    }
}

fn binding(role: &str) -> ContainerBinding {
    ContainerBinding {
        policy: NetworkPolicy::deny_all(),
        context: NetworkEventContext {
            tenant_id: "u-test".into(),
            execution_id: uuid::Uuid::nil(),
            state_name: None,
            container_role: role.into(),
            workload_identity: None,
        },
        peers: HashMap::new(),
    }
}

/// An orchestrator's listener on loopback: it keeps each connection's bytes
/// and answers one request.
async fn orchestrator() -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut read = vec![0u8; 4096];
            let n = stream.read(&mut read).await.unwrap_or(0);
            seen.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&read[..n]).into_owned());
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await;
            let _ = stream.shutdown().await;
        }
    });
    (address, requests)
}

/// One run with an agent and a step, both with no egress of their own.
fn run(dispatch: SocketAddr) -> (RunNal, Arc<Events>) {
    let events = Arc::new(Events::default());
    let nal = RunNal::new(
        NAL,
        Arc::new(NoNames),
        Arc::new(DirectDialer),
        InternalHosts::default(),
        events.clone(),
    );
    nal.set_dispatch(dispatch);
    nal.bind_container(AGENT, binding("agent"));
    nal.serve_dispatch(AGENT);
    nal.bind_container(STEP, binding("step"));
    (nal, events)
}

/// Send `request` from `source` to the dispatch port as the run's sidecar
/// forwards it, and read the whole answer.
async fn send(nal: &RunNal, source: IpAddr, request: &str) -> String {
    let (mut client, server) = tokio::io::duplex(16 * 1024);
    let nal = nal.clone();
    let served = tokio::spawn(async move { nal.handle_forwarded(server).await });
    let header = ProxyHeader {
        transport: Transport::Stream,
        source: SocketAddr::new(source, 40000),
        destination: SocketAddr::new(IpAddr::V4(NAL), DISPATCH_PORT),
    };
    client.write_all(&header.encode()).await.unwrap();
    let _ = client.write_all(request.as_bytes()).await;
    let mut answer = Vec::new();
    let _ = client.read_to_end(&mut answer).await;
    drop(client);
    let _ = served.await;
    String::from_utf8_lossy(&answer).into_owned()
}

#[tokio::test]
async fn an_agent_with_no_egress_reaches_the_dispatch_endpoint() {
    let (address, requests) = orchestrator().await;
    let (nal, events) = run(address);
    assert_eq!(
        nal.frontend_for(AGENT, DISPATCH_PORT),
        Some(Frontend::Dispatch)
    );
    assert!(nal.listens().contains(&Listen::Tcp(DISPATCH_PORT)));

    let answer = send(
        &nal,
        AGENT,
        "POST /v1/dispatch-gateway HTTP/1.1\r\nHost: nal\r\nContent-Length: 2\r\n\r\n{}",
    )
    .await;

    assert!(answer.starts_with("HTTP/1.1 200 OK"), "{answer}");
    let requests = requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0].starts_with("POST /v1/dispatch-gateway HTTP/1.1\r\n"),
        "{requests:?}"
    );
    assert!(requests[0].ends_with("\r\n\r\n{}"), "{requests:?}");
    assert!(events.denials().is_empty());
}

#[tokio::test]
async fn a_step_that_tries_the_dispatch_port_is_denied_and_recorded() {
    let (address, requests) = orchestrator().await;
    let (nal, events) = run(address);

    let answer = send(
        &nal,
        STEP,
        "POST /v1/dispatch-gateway HTTP/1.1\r\nHost: nal\r\n\r\n",
    )
    .await;

    assert_eq!(answer, "");
    assert!(requests.lock().unwrap().is_empty());
    assert_eq!(
        events.denials(),
        vec![("step".to_string(), DISPATCH_PORT, DenyReason::NotInPolicy)]
    );
}

#[tokio::test]
async fn an_agent_reaches_no_other_route_of_the_orchestrator() {
    let (address, requests) = orchestrator().await;
    let (nal, events) = run(address);

    for path in [
        "/v1/admin/tenants",
        "/v1/dispatch-gateway/../admin/tenants",
        "/metrics",
    ] {
        let answer = send(
            &nal,
            AGENT,
            &format!("GET {path} HTTP/1.1\r\nHost: nal\r\n\r\n"),
        )
        .await;
        assert!(answer.starts_with("HTTP/1.1 403"), "{path}: {answer}");
    }

    assert!(requests.lock().unwrap().is_empty());
    assert_eq!(events.denials().len(), 3);
}

/// A kept-alive connection would carry a second request the network layer
/// never reads, to any route. So each connection is one request, and the
/// orchestrator is told so ahead of every header the agent wrote.
#[tokio::test]
async fn a_dispatch_connection_carries_one_request() {
    let (address, requests) = orchestrator().await;
    let (nal, _) = run(address);

    send(
        &nal,
        AGENT,
        "POST /v1/dispatch-gateway HTTP/1.1\r\nHost: nal\r\nConnection: keep-alive\r\nX-Forwarded-For: 10.0.0.1\r\nContent-Length: 0\r\n\r\n",
    )
    .await;

    let request = requests.lock().unwrap()[0].clone();
    assert!(
        request.starts_with("POST /v1/dispatch-gateway HTTP/1.1\r\nConnection: close\r\n"),
        "{request}"
    );
    assert!(!request.contains("keep-alive"), "{request}");
    assert!(!request.contains("X-Forwarded-For"), "{request}");
}

/// A server that ends a line at a bare newline reads another request out of
/// the same bytes, so such a head is refused.
#[tokio::test]
async fn a_dispatch_request_with_a_bare_newline_in_its_head_is_refused() {
    let (address, requests) = orchestrator().await;
    let (nal, _) = run(address);

    let answer = send(
        &nal,
        AGENT,
        "POST /v1/dispatch-gateway HTTP/1.1\nHost: nal\n\nGET /metrics HTTP/1.1\r\n\r\n",
    )
    .await;

    assert!(answer.starts_with("HTTP/1.1 400"), "{answer}");
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_agents_address_given_to_a_step_does_not_keep_the_dispatch_port() {
    let (address, _) = orchestrator().await;
    let (nal, _) = run(address);

    nal.unbind_container(AGENT);
    nal.bind_container(AGENT, binding("step"));

    assert_eq!(nal.frontend_for(AGENT, DISPATCH_PORT), None);
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # AegisNAL's frontends for one run (AEGIS ADR-169 D3, D4, D6, D7, D11)
//!
//! A [`RunNal`] serves one run's network: its DNS, the SNI router, plain
//! HTTP by `Host`, the CONNECT and forward proxy, and the stream ports of
//! `tcp`, `ssh` and peer rules. A connection is known by its source address
//! on the run's network (Security model 1); each container's address is
//! bound to its effective policy at its start. Every decision is asked of
//! the transport-independent core ([`NetworkDecision`]), every destination
//! is resolved and pinned by the network layer itself, and every decision is
//! recorded as a [`NetworkEvent`].
//!
//! The frontends take any byte stream, so a connection reaches them the
//! same way whether the network layer listens on the run's network itself
//! (a containerised orchestrator) or a sidecar forwards it (a host-process
//! orchestrator, ADR-169 D8 as amended 2026-12-19).

use super::dns;
use super::forwarder::Listen;
use super::proxy_protocol::{read_header, Transport};
use super::terminate::{Counts, RunTermination, Terminated};
use super::tls::{read_client_hello, HANDSHAKE};
use crate::domain::network_decision::{
    pin_address, ConnectTarget, Decision, DenyReason, Destination, InternalHosts, NetworkDecision,
};
use crate::domain::network_event::{
    NetworkEvent, NetworkEventContext, NetworkEventSink, NetworkSummary,
};
use crate::domain::network_policy::{NetworkPolicy, Protocol, TlsMode};
use chrono::Utc;
use parking_lot::{Mutex, RwLock};
use std::collections::{HashMap, HashSet};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};

/// The port of the CONNECT and forward proxy, named in each container's
/// `HTTP_PROXY` and `HTTPS_PROXY`.
pub const PROXY_PORT: u16 = 3128;
/// The port the orchestrator's dispatch endpoint is served on, to agents
/// alone (D9, Amended 2026-12-23): an agent's `AEGIS_ORCHESTRATOR_URL`.
pub const DISPATCH_PORT: u16 = 3129;
/// The orchestrator's routes an agent's container calls: the dispatch
/// endpoint, and SEAL's attestation and invocation (ADR-088).
const DISPATCH_ROUTES: [&str; 3] = [
    "/v1/dispatch-gateway",
    "/v1/seal/attest",
    "/v1/seal/invoke",
];
/// The headers the network layer keeps from the orchestrator: a connection
/// carries one request, and no container says who it was forwarded for.
const DISPATCH_DROPPED_HEADERS: [&str; 6] = [
    "connection",
    "forwarded",
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-proto",
    "x-real-ip",
];
/// The longest an HTTP request head may be before it is refused.
const MAX_HEAD: usize = 16 * 1024;
/// How long the network layer waits for an upstream to accept.
const DIAL_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a CONNECT under `any_public_host` waits for a client's first
/// byte before it takes the stream for one whose server speaks first.
const FIRST_BYTE_WAIT: Duration = Duration::from_secs(2);

/// Resolves a name upstream, through the node's resolver (D7).
#[async_trait::async_trait]
pub trait Resolver: Send + Sync {
    async fn resolve(&self, name: &str) -> io::Result<Vec<IpAddr>>;
}

/// [`Resolver`] through the node's own resolver.
pub struct SystemResolver;

#[async_trait::async_trait]
impl Resolver for SystemResolver {
    async fn resolve(&self, name: &str) -> io::Result<Vec<IpAddr>> {
        Ok(tokio::net::lookup_host((name, 0))
            .await?
            .map(|a| a.ip())
            .collect())
    }
}

/// A connection the network layer opened: to a public host from its
/// uplink, or to a peer on the run's service network.
pub trait Upstream: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send> Upstream for T {}

/// Opens the network layer's own connection upstream.
#[async_trait::async_trait]
pub trait Dialer: Send + Sync {
    async fn dial(&self, address: SocketAddr) -> io::Result<Box<dyn Upstream>>;
}

/// [`Dialer`] straight from the orchestrator's own network.
pub struct DirectDialer;

#[async_trait::async_trait]
impl Dialer for DirectDialer {
    async fn dial(&self, address: SocketAddr) -> io::Result<Box<dyn Upstream>> {
        Ok(Box::new(TcpStream::connect(address).await?))
    }
}

/// Which frontend a listening port serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Frontend {
    /// TLS, routed by SNI, and passed through or terminated as its rule says.
    Tls,
    /// Plain HTTP, routed by `Host`.
    Http,
    /// `CONNECT host:port` and absolute-form HTTP requests.
    Proxy,
    /// A raw stream, to the one host or peer its port is bound to.
    Stream,
    /// DNS over TCP.
    Dns,
    /// The orchestrator's dispatch endpoint, for an agent.
    Dispatch,
}

/// One container of the run, as its source address binds it.
#[derive(Debug, Clone)]
pub struct ContainerBinding {
    /// The container's effective policy: declared, narrowed, bounded by its
    /// context and with its presets expanded.
    pub policy: NetworkPolicy,
    pub context: NetworkEventContext,
    /// The services of the container's state, by peer name, at their
    /// addresses on the run's service network (D6). A step reaches one
    /// only through the network layer, under a `peers` rule.
    pub peers: HashMap<String, IpAddr>,
}

/// A bound container, with what the network layer carried and refused for
/// it since it was bound (D11).
struct Bound {
    binding: ContainerBinding,
    summary: Arc<Mutex<NetworkSummary>>,
}

impl std::ops::Deref for Bound {
    type Target = ContainerBinding;

    fn deref(&self) -> &ContainerBinding {
        &self.binding
    }
}

/// The network layer of one run.
#[derive(Clone)]
pub struct RunNal {
    inner: Arc<Inner>,
}

struct Inner {
    nal_address: Ipv4Addr,
    containers: RwLock<HashMap<IpAddr, Arc<Bound>>>,
    /// The network layer's address on each bound container's own network,
    /// where it is not `nal_address`: a service's, on the service network.
    answers: RwLock<HashMap<IpAddr, Ipv4Addr>>,
    /// The bound containers that are agents.
    agents: RwLock<HashSet<IpAddr>>,
    /// The orchestrator's own REST listener. Unset, no agent reaches it.
    dispatch: std::sync::OnceLock<SocketAddr>,
    resolver: Arc<dyn Resolver>,
    dialer: Arc<dyn Dialer>,
    internal: InternalHosts,
    sink: Arc<dyn NetworkEventSink>,
    dns_denied: Mutex<HashMap<String, u64>>,
    /// The run's CA and what its terminated connections need (D3). Unset, a
    /// `tls: terminate` rule admits nothing.
    termination: std::sync::OnceLock<Arc<RunTermination>>,
}

impl RunNal {
    /// The network layer of a run, at `nal_address` on the run's network.
    pub fn new(
        nal_address: Ipv4Addr,
        resolver: Arc<dyn Resolver>,
        dialer: Arc<dyn Dialer>,
        internal: InternalHosts,
        sink: Arc<dyn NetworkEventSink>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                nal_address,
                containers: RwLock::new(HashMap::new()),
                answers: RwLock::new(HashMap::new()),
                agents: RwLock::new(HashSet::new()),
                dispatch: std::sync::OnceLock::new(),
                resolver,
                dialer,
                internal,
                sink,
                dns_denied: Mutex::new(HashMap::new()),
                termination: std::sync::OnceLock::new(),
            }),
        }
    }

    /// Terminate TLS for this run's `tls: terminate` rules (D3). Set once,
    /// before any container is bound; a second call is ignored.
    pub fn set_termination(&self, termination: RunTermination) {
        let _ = self.inner.termination.set(Arc::new(termination));
    }

    /// Serve the orchestrator's dispatch endpoint, at its own listener
    /// `address`, on [`DISPATCH_PORT`]. Set once, before any container is
    /// bound; a second call is ignored.
    pub fn set_dispatch(&self, address: SocketAddr) {
        let _ = self.inner.dispatch.set(address);
    }

    /// The bound container at `source` is an agent: it is served the
    /// dispatch endpoint until it is unbound.
    pub fn serve_dispatch(&self, source: IpAddr) {
        self.inner.agents.write().insert(source);
    }

    /// The run's CA certificate, in PEM, for the container at `source`; none
    /// for a container none of whose rules terminates TLS.
    pub fn run_ca_for(&self, source: IpAddr) -> Option<String> {
        let termination = self.inner.termination.get()?;
        self.binding(source)?
            .policy
            .terminate_rule()
            .map(|_| termination.ca_pem().to_string())
    }

    /// Whether `address` accepts a TCP connection from the network layer,
    /// over the path a peer connection takes (AEGIS ADR-169, Update of
    /// 2026-12-19, where a service is declared, item 2).
    pub async fn probe(&self, address: SocketAddr) -> io::Result<()> {
        match tokio::time::timeout(DIAL_TIMEOUT, self.inner.dialer.dial(address)).await {
            Ok(Ok(_upstream)) => Ok(()),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("no answer from {address} within {DIAL_TIMEOUT:?}"),
            )),
        }
    }

    pub fn nal_address(&self) -> Ipv4Addr {
        self.inner.nal_address
    }

    /// Bind the container at `source` to its policy, at its start. What is
    /// carried and refused for it is counted from here.
    pub fn bind_container(&self, source: IpAddr, binding: ContainerBinding) {
        let bound = Bound {
            binding,
            summary: Arc::new(Mutex::new(NetworkSummary::default())),
        };
        self.inner
            .containers
            .write()
            .insert(source, Arc::new(bound));
    }

    /// What the network layer carried and refused for the container bound
    /// at `source`, since it was bound (D11); `None` for an address that is
    /// not bound.
    pub fn summary_of(&self, source: IpAddr) -> Option<NetworkSummary> {
        Some(self.binding(source)?.summary.lock().clone())
    }

    /// Bind the container at `source`, on a network where the network
    /// layer's own address is `nal_address`: a service, on the run's service
    /// network.
    pub fn bind_container_at(
        &self,
        source: IpAddr,
        binding: ContainerBinding,
        nal_address: Ipv4Addr,
    ) {
        self.inner.answers.write().insert(source, nal_address);
        self.bind_container(source, binding);
    }

    /// Forget the container at `source`, at its end.
    pub fn unbind_container(&self, source: IpAddr) {
        self.inner.containers.write().remove(&source);
        self.inner.answers.write().remove(&source);
        self.inner.agents.write().remove(&source);
    }

    /// The network layer's address as the container at `source` reaches it.
    fn nal_address_for(&self, source: IpAddr) -> Ipv4Addr {
        self.inner
            .answers
            .read()
            .get(&source)
            .copied()
            .unwrap_or(self.inner.nal_address)
    }

    fn binding(&self, source: IpAddr) -> Option<Arc<Bound>> {
        self.inner.containers.read().get(&source).cloned()
    }

    fn record(&self, event: NetworkEvent) {
        self.inner.sink.record(event);
    }

    // ─── DNS (D7) ───────────────────────────────────────────────────────

    /// The run DNS's answer to `message` from `source`: an admitted name
    /// or peer is the network layer's own address; any other name does not
    /// exist, and is recorded.
    pub fn dns_answer(&self, source: IpAddr, message: &[u8]) -> Option<Vec<u8>> {
        let Some(question) = dns::parse_query(message) else {
            return dns::format_error(message);
        };
        if question.flags & 0x7800 != 0 {
            return Some(question.not_implemented());
        }
        let Some(binding) = self.binding(source) else {
            return Some(question.nxdomain());
        };
        let peer = binding.peers.contains_key(&question.name)
            && binding
                .policy
                .peers
                .iter()
                .any(|p| p.service == question.name);
        if peer || binding.policy.admits_name(&question.name) {
            return Some(question.answer(self.nal_address_for(source)));
        }
        binding.summary.lock().deny(Some(&question.name), None);
        let count = {
            let mut counts = self.inner.dns_denied.lock();
            let count = counts.entry(question.name.clone()).or_insert(0);
            *count += 1;
            *count
        };
        // Counted always; recorded at the first query of a name and at
        // each power of ten after.
        if count == 1 || is_power_of_ten(count) {
            self.record(NetworkEvent::NetworkDnsDenied {
                context: binding.context.clone(),
                name: question.name.clone(),
                query_type: question.qtype,
                count,
                at: Utc::now(),
            });
        }
        Some(question.nxdomain())
    }

    /// Serve the run's DNS over UDP on `socket`.
    pub async fn serve_dns_udp(self, socket: UdpSocket) -> io::Result<()> {
        let mut buf = vec![0u8; 4096];
        loop {
            let (n, from) = socket.recv_from(&mut buf).await?;
            if let Some(answer) = self.dns_answer(from.ip(), &buf[..n]) {
                let _ = socket.send_to(&answer, from).await;
            }
        }
    }

    // ─── Ports ──────────────────────────────────────────────────────────

    /// The frontend the network layer serves `source` on `port`, as its
    /// own policy asks: DNS on 53, the proxy on [`PROXY_PORT`], the dispatch
    /// endpoint on [`DISPATCH_PORT`] for an agent, then each of its rules'
    /// protocol on the rule's ports.
    pub fn frontend_for(&self, source: IpAddr, port: u16) -> Option<Frontend> {
        if port == 53 {
            return Some(Frontend::Dns);
        }
        if port == PROXY_PORT {
            return Some(Frontend::Proxy);
        }
        if port == DISPATCH_PORT && self.inner.agents.read().contains(&source) {
            return Some(Frontend::Dispatch);
        }
        frontend_of(&self.binding(source)?.policy, port)
    }

    /// Every port the run's bound containers need the network layer to
    /// listen on: DNS (UDP and TCP), the proxy, the dispatch endpoint and
    /// each rule's ports. The dispatch port is listened on in every run, so
    /// that a step that tries it is denied on the record.
    pub fn listens(&self) -> std::collections::BTreeSet<Listen> {
        let mut listens = std::collections::BTreeSet::from([
            Listen::Udp(53),
            Listen::Tcp(53),
            Listen::Tcp(PROXY_PORT),
        ]);
        if self.inner.dispatch.get().is_some() {
            listens.insert(Listen::Tcp(DISPATCH_PORT));
        }
        for binding in self.inner.containers.read().values() {
            for port in policy_ports(&binding.policy) {
                listens.insert(Listen::Tcp(port));
            }
        }
        listens
    }

    /// Serve connections a sidecar forwards over `listener`, each opened
    /// with a PROXY v2 header naming the container (D8, Amended 2026-12-19).
    pub async fn serve_unix(self, listener: tokio::net::UnixListener) -> io::Result<()> {
        loop {
            let (stream, _) = listener.accept().await?;
            let nal = self.clone();
            tokio::spawn(async move { nal.handle_forwarded(stream).await });
        }
    }

    /// One forwarded connection or datagram.
    pub async fn handle_forwarded<S>(&self, mut stream: S)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send,
    {
        let Ok(header) = read_header(&mut stream).await else {
            return;
        };
        let source = header.source.ip();
        let port = header.destination.port();
        match header.transport {
            Transport::Datagram => {
                let mut len = [0u8; 2];
                if stream.read_exact(&mut len).await.is_err() {
                    return;
                }
                let mut message = vec![0u8; u16::from_be_bytes(len) as usize];
                if stream.read_exact(&mut message).await.is_err() {
                    return;
                }
                if port != 53 {
                    return;
                }
                if let Some(answer) = self.dns_answer(source, &message) {
                    let mut framed = (answer.len() as u16).to_be_bytes().to_vec();
                    framed.extend_from_slice(&answer);
                    let _ = stream.write_all(&framed).await;
                }
            }
            Transport::Stream => {
                let Some(frontend) = self.frontend_for(source, port) else {
                    if let Some(binding) = self.binding(source) {
                        self.denied(&binding, None, port, None, DenyReason::NotInPolicy);
                    }
                    return;
                };
                self.handle(stream, source, port, frontend).await;
            }
        }
    }

    // ─── Connections ────────────────────────────────────────────────────

    /// Serve `listener`, each connection known by its source address and
    /// served the frontend its container's policy names for the port.
    pub async fn serve_tcp(self, listener: TcpListener) -> io::Result<()> {
        let port = listener.local_addr()?.port();
        loop {
            let (stream, from) = listener.accept().await?;
            let nal = self.clone();
            tokio::spawn(async move {
                let source = from.ip();
                match nal.frontend_for(source, port) {
                    Some(frontend) => nal.handle(stream, source, port, frontend).await,
                    None => {
                        if let Some(binding) = nal.binding(source) {
                            nal.denied(&binding, None, port, None, DenyReason::NotInPolicy);
                        }
                    }
                }
            });
        }
    }

    /// One connection from `source` to the network layer's `port`.
    pub async fn handle<S>(&self, mut stream: S, source: IpAddr, port: u16, frontend: Frontend)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send,
    {
        let Some(binding) = self.binding(source) else {
            // Not a container of this run: nothing to answer.
            return;
        };
        match frontend {
            Frontend::Dns => self.handle_dns_tcp(stream, source).await,
            Frontend::Dispatch => self.handle_dispatch(stream, &binding).await,
            Frontend::Tls => {
                let Ok((hello, read)) = read_client_hello(&mut stream, Vec::new()).await else {
                    self.denied(&binding, None, port, Some(Protocol::Tls), DenyReason::NoSni);
                    return;
                };
                let target = ConnectTarget::Tls {
                    port,
                    sni: hello.sni,
                    ech: hello.ech,
                    connect_host: None,
                };
                let decision = binding.policy.decide(&target);
                self.carry(stream, &binding, decision, read).await;
            }
            Frontend::Http => {
                let Ok(head) = read_head(&mut stream).await else {
                    return;
                };
                let Some(host) = header_host(&head) else {
                    self.denied(
                        &binding,
                        None,
                        port,
                        Some(Protocol::Http),
                        DenyReason::NotInPolicy,
                    );
                    return;
                };
                let host = strip_port(&host);
                let decision = binding.policy.decide(&ConnectTarget::Http { host, port });
                self.carry(stream, &binding, decision, head).await;
            }
            Frontend::Proxy => self.handle_proxy(stream, binding).await,
            Frontend::Stream => {
                if let Some((service, address)) = self.peer_for(&binding, port) {
                    self.carry_peer(stream, &binding, &service, address, port)
                        .await;
                    return;
                }
                let decision = binding.policy.decide(&ConnectTarget::Stream { port });
                self.carry(stream, &binding, decision, Vec::new()).await;
            }
        }
    }

    /// One request of an agent to the orchestrator: to one of
    /// [`DISPATCH_ROUTES`], and the only one its connection carries.
    async fn handle_dispatch<S>(&self, mut stream: S, binding: &Bound)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send,
    {
        let Some(address) = self.inner.dispatch.get().copied() else {
            self.denied(binding, None, DISPATCH_PORT, None, DenyReason::NotInPolicy);
            return;
        };
        let Ok(head) = read_head(&mut stream).await else {
            return;
        };
        let Some(request) = one_request(&head) else {
            let _ = stream
                .write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n")
                .await;
            let _ = stream.shutdown().await;
            return;
        };
        let line = head_line(&head);
        let target = line.split(' ').nth(1).unwrap_or_default();
        let path = target.split('?').next().unwrap_or_default();
        if !DISPATCH_ROUTES.contains(&path) {
            self.denied(
                binding,
                Some("the orchestrator".to_string()),
                DISPATCH_PORT,
                Some(Protocol::Http),
                DenyReason::NotInPolicy,
            );
            refuse_http(
                &mut stream,
                Some("the orchestrator"),
                DISPATCH_PORT,
                DenyReason::NotInPolicy,
            )
            .await;
            return;
        }
        self.splice(
            stream,
            binding,
            "the dispatch endpoint".to_string(),
            "the orchestrator".to_string(),
            address.ip(),
            address.port(),
            Some(Protocol::Http),
            TlsMode::Passthrough,
            request,
        )
        .await;
    }

    async fn handle_dns_tcp<S>(&self, mut stream: S, source: IpAddr)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send,
    {
        loop {
            let mut len = [0u8; 2];
            if stream.read_exact(&mut len).await.is_err() {
                return;
            }
            let mut message = vec![0u8; u16::from_be_bytes(len) as usize];
            if stream.read_exact(&mut message).await.is_err() {
                return;
            }
            let Some(answer) = self.dns_answer(source, &message) else {
                return;
            };
            let mut framed = (answer.len() as u16).to_be_bytes().to_vec();
            framed.extend_from_slice(&answer);
            if stream.write_all(&framed).await.is_err() {
                return;
            }
        }
    }

    async fn handle_proxy<S>(&self, mut stream: S, binding: Arc<Bound>)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send,
    {
        let Ok(head) = read_head(&mut stream).await else {
            return;
        };
        let line = head_line(&head);
        let mut parts = line.split_whitespace();
        let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
            return;
        };
        if method.eq_ignore_ascii_case("CONNECT") {
            let Some((host, port)) = split_host_port(target, 443) else {
                let _ = stream
                    .write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n")
                    .await;
                return;
            };
            self.handle_connect(stream, binding, host, port).await;
            return;
        }
        // An absolute-form request: `GET http://host[:port]/path HTTP/1.1`.
        let Some(rest) = target.strip_prefix("http://") else {
            let _ = stream
                .write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n")
                .await;
            return;
        };
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        let Some((host, port)) = split_host_port(authority, 80) else {
            return;
        };
        let version = parts.next().unwrap_or("HTTP/1.1");
        let mut origin = format!("{method} {path} {version}").into_bytes();
        origin.extend_from_slice(&head[line.len()..]);
        let decision = binding.policy.decide(&ConnectTarget::Http { host, port });
        if let Decision::Deny { host, port, reason } = &decision {
            refuse_http(&mut stream, host.as_deref(), *port, *reason).await;
        }
        self.carry(stream, &binding, decision, origin).await;
    }

    async fn handle_connect<S>(
        &self,
        mut stream: S,
        binding: Arc<Bound>,
        host: String,
        port: u16,
    ) where
        S: AsyncRead + AsyncWrite + Unpin + Send,
    {
        // A tcp, ssh or http rule for the host and port: the stream is
        // carried as it is, and the server may speak first.
        let raw = binding.policy.decide(&ConnectTarget::Connect {
            host: host.clone(),
            port,
        });
        let raw_by_rule = matches!(
            raw,
            Decision::Allow {
                protocol: Some(Protocol::Tcp | Protocol::Ssh | Protocol::Http),
                ..
            }
        );
        if raw_by_rule {
            let _ = stream
                .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                .await;
            self.carry(stream, &binding, raw, Vec::new()).await;
            return;
        }
        let any_public = matches!(raw, Decision::Allow { protocol: None, .. });
        let tls_possible = matches!(
            binding.policy.decide(&ConnectTarget::Tls {
                port,
                sni: Some(host.clone()),
                ech: false,
                connect_host: Some(host.clone()),
            }),
            Decision::Allow { .. }
        );
        if !any_public && !tls_possible {
            let reason = match raw {
                Decision::Deny { reason, .. } => reason,
                Decision::Allow { .. } => DenyReason::NotInPolicy,
            };
            self.denied(&binding, Some(host.clone()), port, None, reason);
            refuse_http(&mut stream, Some(&host), port, reason).await;
            return;
        }
        let _ = stream
            .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
            .await;
        let mut first = [0u8; 1];
        let got = if any_public {
            match tokio::time::timeout(FIRST_BYTE_WAIT, stream.read(&mut first)).await {
                Ok(Ok(n)) => Some(n),
                Ok(Err(_)) => return,
                Err(_) => None,
            }
        } else {
            match stream.read(&mut first).await {
                Ok(n) => Some(n),
                Err(_) => return,
            }
        };
        match got {
            Some(0) => {}
            Some(_) if first[0] == HANDSHAKE => {
                let Ok((hello, read)) = read_client_hello(&mut stream, first.to_vec()).await else {
                    self.denied(
                        &binding,
                        Some(host),
                        port,
                        Some(Protocol::Tls),
                        DenyReason::NoSni,
                    );
                    return;
                };
                let decision = binding.policy.decide(&ConnectTarget::Tls {
                    port,
                    sni: hello.sni,
                    ech: hello.ech,
                    connect_host: Some(host),
                });
                self.carry(stream, &binding, decision, read).await;
            }
            // Not TLS: only any_public_host carries it.
            Some(_) if any_public => self.carry(stream, &binding, raw, first.to_vec()).await,
            None if any_public => self.carry(stream, &binding, raw, Vec::new()).await,
            _ => self.denied(
                &binding,
                Some(host),
                port,
                Some(Protocol::Tls),
                DenyReason::NoSni,
            ),
        }
    }

    /// The run's service a stream port reaches for this container's peer
    /// rules (D6).
    fn peer_for(&self, binding: &Bound, port: u16) -> Option<(String, IpAddr)> {
        binding.policy.peers.iter().find_map(|rule| {
            if !rule.ports.contains(&port) {
                return None;
            }
            binding
                .peers
                .get(&rule.service)
                .map(|a| (rule.service.clone(), *a))
        })
    }

    fn denied(
        &self,
        binding: &Bound,
        host: Option<String>,
        port: u16,
        protocol: Option<Protocol>,
        reason: DenyReason,
    ) {
        binding.summary.lock().deny(host.as_deref(), Some(port));
        self.record(NetworkEvent::NetworkConnectionDenied {
            context: binding.context.clone(),
            host,
            port,
            protocol,
            reason,
            at: Utc::now(),
        });
    }

    /// Carry an admitted connection: resolve and pin its destination, dial
    /// it, replay what was read and splice; or record the denial.
    async fn carry<S>(
        &self,
        stream: S,
        binding: &Bound,
        decision: Decision,
        replay: Vec<u8>,
    ) where
        S: AsyncRead + AsyncWrite + Unpin + Send,
    {
        let (rule, host, port, protocol, tls, by_name) = match decision {
            Decision::Deny { host, port, reason } => {
                self.denied(binding, host, port, None, reason);
                return;
            }
            Decision::Allow {
                rule,
                host,
                port,
                protocol,
                tls,
                by_name,
            } => (rule, host, port, protocol, tls, by_name),
        };
        let address = match &host {
            // An operator preset's address is the operator's to name.
            Destination::Address(address) => *address,
            Destination::Name(name) => {
                let answers = self.inner.resolver.resolve(name).await.unwrap_or_default();
                match pin_address(name, &answers, &self.inner.internal, by_name) {
                    Ok(address) => address,
                    Err(reason) => {
                        self.denied(binding, Some(name.clone()), port, protocol, reason);
                        return;
                    }
                }
            }
        };
        if tls == TlsMode::Terminate {
            self.terminate(
                stream,
                binding,
                rule,
                host.to_string(),
                address,
                port,
                replay,
            )
            .await;
            return;
        }
        self.splice(
            stream,
            binding,
            rule,
            host.to_string(),
            address,
            port,
            protocol,
            tls,
            replay,
        )
        .await;
    }

    /// End an admitted connection's TLS here and carry its requests, each
    /// held to the policy's terminate rules for the host (D3).
    #[allow(clippy::too_many_arguments)]
    async fn terminate<S>(
        &self,
        stream: S,
        binding: &Bound,
        rule: String,
        host: String,
        address: IpAddr,
        port: u16,
        replay: Vec<u8>,
    ) where
        S: AsyncRead + AsyncWrite + Unpin + Send,
    {
        let Some(run) = self.inner.termination.get().cloned() else {
            self.denied(
                binding,
                Some(host),
                port,
                Some(Protocol::Http),
                DenyReason::NotInPolicy,
            );
            return;
        };
        let connection_id = uuid::Uuid::new_v4();
        binding.summary.lock().allow();
        self.record(NetworkEvent::NetworkConnectionAllowed {
            context: binding.context.clone(),
            connection_id,
            rule,
            host: host.clone(),
            port,
            protocol: Some(Protocol::Http),
            resolved_address: address,
            tls: TlsMode::Terminate,
            at: Utc::now(),
        });
        let started = Instant::now();
        let counts = Arc::new(Counts::default());
        let denied = {
            let nal = self.clone();
            let context = binding.context.clone();
            let summary = binding.summary.clone();
            let host = host.clone();
            move |reason: DenyReason| {
                summary.lock().deny(Some(&host), Some(port));
                nal.record(NetworkEvent::NetworkConnectionDenied {
                    context: context.clone(),
                    host: Some(host.clone()),
                    port,
                    protocol: Some(Protocol::Http),
                    reason,
                    at: Utc::now(),
                })
            }
        };
        let close_reason = Terminated {
            run,
            dialer: self.inner.dialer.clone(),
            address: SocketAddr::new(address, port),
            host: host.clone(),
            rules: binding.policy.terminate_rules(&host, port),
            tenant_id: binding.context.tenant_id.clone(),
            execution_id: binding.context.execution_id,
            denied: Arc::new(denied),
            counts: counts.clone(),
        }
        .serve(stream, replay)
        .await;
        self.record(NetworkEvent::NetworkConnectionClosed {
            context: binding.context.clone(),
            connection_id,
            host,
            port,
            bytes_in: counts.received(),
            bytes_out: counts.sent(),
            duration_ms: started.elapsed().as_millis() as u64,
            close_reason,
            at: Utc::now(),
        });
    }

    async fn carry_peer<S>(
        &self,
        stream: S,
        binding: &Bound,
        service: &str,
        address: IpAddr,
        port: u16,
    ) where
        S: AsyncRead + AsyncWrite + Unpin + Send,
    {
        self.splice(
            stream,
            binding,
            format!("peer {service}:{port}"),
            service.to_string(),
            address,
            port,
            Some(Protocol::Tcp),
            TlsMode::Passthrough,
            Vec::new(),
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn splice<S>(
        &self,
        mut stream: S,
        binding: &Bound,
        rule: String,
        host: String,
        address: IpAddr,
        port: u16,
        protocol: Option<Protocol>,
        tls: TlsMode,
        replay: Vec<u8>,
    ) where
        S: AsyncRead + AsyncWrite + Unpin + Send,
    {
        let connection_id = uuid::Uuid::new_v4();
        binding.summary.lock().allow();
        self.record(NetworkEvent::NetworkConnectionAllowed {
            context: binding.context.clone(),
            connection_id,
            rule,
            host: host.clone(),
            port,
            protocol,
            resolved_address: address,
            tls,
            at: Utc::now(),
        });
        let started = Instant::now();
        let closed = |bytes_in: u64, bytes_out: u64, close_reason: String| {
            NetworkEvent::NetworkConnectionClosed {
                context: binding.context.clone(),
                connection_id,
                host: host.clone(),
                port,
                bytes_in,
                bytes_out,
                duration_ms: started.elapsed().as_millis() as u64,
                close_reason,
                at: Utc::now(),
            }
        };
        let upstream = match tokio::time::timeout(
            DIAL_TIMEOUT,
            self.inner.dialer.dial(SocketAddr::new(address, port)),
        )
        .await
        {
            Ok(Ok(upstream)) => upstream,
            Ok(Err(e)) => {
                self.record(closed(0, 0, format!("upstream refused: {e}")));
                return;
            }
            Err(_) => {
                self.record(closed(0, 0, "upstream did not answer".to_string()));
                return;
            }
        };
        let mut upstream = upstream;
        if !replay.is_empty() {
            if let Err(e) = upstream.write_all(&replay).await {
                self.record(closed(0, 0, format!("upstream write failed: {e}")));
                return;
            }
        }
        let event = match tokio::io::copy_bidirectional(&mut stream, &mut upstream).await {
            Ok((out, inbound)) => closed(inbound, out + replay.len() as u64, "closed".to_string()),
            Err(e) => closed(0, replay.len() as u64, format!("reset: {e}")),
        };
        self.record(event);
    }
}

/// The answer a client of the proxy reads when it was refused: its own
/// output then says what was denied (D11).
async fn refuse_http<S: AsyncWrite + Unpin>(
    stream: &mut S,
    host: Option<&str>,
    port: u16,
    reason: DenyReason,
) {
    let body = format!(
        "the AEGIS network layer refused {}:{port}: {reason}\n",
        host.unwrap_or("?")
    );
    let answer = format!(
        "HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(answer.as_bytes()).await;
    let _ = stream.shutdown().await;
}

fn is_power_of_ten(mut n: u64) -> bool {
    while n >= 10 && n.is_multiple_of(10) {
        n /= 10;
    }
    n == 1
}

async fn read_head<S: AsyncRead + Unpin>(stream: &mut S) -> io::Result<Vec<u8>> {
    let mut head = Vec::with_capacity(1024);
    let mut buf = [0u8; 2048];
    loop {
        // Bytes past the head belong to the body: they are kept, and the
        // head is replayed whole.
        if find_head_end(&head).is_some() {
            return Ok(head);
        }
        if head.len() > MAX_HEAD {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request head too large",
            ));
        }
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        head.extend_from_slice(&buf[..n]);
    }
}

/// `read`, a request's head and what was read past it, as the one request of
/// its connection: `Connection: close` ahead of every other header, and none
/// of [`DISPATCH_DROPPED_HEADERS`]. `None` when a line of the head ends at a
/// bare newline, which a server may read as the end of another request.
fn one_request(read: &[u8]) -> Option<Vec<u8>> {
    let (head, body) = read.split_at(find_head_end(read)?);
    let bare = head
        .iter()
        .enumerate()
        .any(|(i, byte)| *byte == b'\n' && (i == 0 || head[i - 1] != b'\r'));
    if bare {
        return None;
    }
    let head = std::str::from_utf8(head).ok()?;
    let mut lines = head.split("\r\n");
    let mut request = format!("{}\r\nConnection: close\r\n", lines.next()?);
    for line in lines.filter(|line| !line.is_empty()) {
        let (name, _) = line.split_once(':')?;
        // A header folded over a second line has no name of its own there.
        if name.trim() != name {
            return None;
        }
        if !DISPATCH_DROPPED_HEADERS
            .iter()
            .any(|dropped| name.eq_ignore_ascii_case(dropped))
        {
            request.push_str(line);
            request.push_str("\r\n");
        }
    }
    request.push_str("\r\n");
    let mut request = request.into_bytes();
    request.extend_from_slice(body);
    Some(request)
}

fn find_head_end(head: &[u8]) -> Option<usize> {
    head.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4)
}

fn head_line(head: &[u8]) -> String {
    let end = head
        .windows(2)
        .position(|w| w == b"\r\n")
        .unwrap_or(head.len());
    String::from_utf8_lossy(&head[..end]).to_string()
}

fn header_host(head: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(&head[..find_head_end(head)?]).to_string();
    text.split("\r\n").skip(1).find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("host")
            .then(|| value.trim().to_ascii_lowercase())
    })
}

fn strip_port(authority: &str) -> String {
    split_host_port(authority, 0)
        .map(|(h, _)| h)
        .unwrap_or_else(|| authority.to_string())
}

fn split_host_port(authority: &str, default: u16) -> Option<(String, u16)> {
    let authority = authority.trim();
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        let port = match after.strip_prefix(':') {
            Some(p) => p.parse().ok()?,
            None => default,
        };
        return Some((host.to_ascii_lowercase(), port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) => Some((host.to_ascii_lowercase(), port.parse().ok()?)),
        None => Some((authority.to_ascii_lowercase(), default)),
    }
}

/// The frontend a policy asks for on `port`, if any.
fn frontend_of(policy: &NetworkPolicy, port: u16) -> Option<Frontend> {
    use crate::domain::network_policy::EgressTarget;
    if policy.peers.iter().any(|p| p.ports.contains(&port)) {
        return Some(Frontend::Stream);
    }
    policy.egress.iter().find_map(|rule| {
        let ports: &[u16] = if rule.ports.is_empty() {
            &[443]
        } else {
            &rule.ports
        };
        if !ports.contains(&port) {
            return None;
        }
        match (rule.protocol, &rule.target) {
            (Some(Protocol::Tls), _) => Some(Frontend::Tls),
            (Some(Protocol::Http), _) if rule.tls == TlsMode::Terminate => Some(Frontend::Tls),
            (Some(Protocol::Http), _) => Some(Frontend::Http),
            (Some(Protocol::Tcp | Protocol::Ssh), _) => Some(Frontend::Stream),
            // A preset's hosts are on 443 tls.
            (None, EgressTarget::Preset(_)) => Some(Frontend::Tls),
            // any_public_host has no host to route a raw port by: 443 is
            // routed by SNI, 80 by Host, and any other port only through
            // the proxy.
            (None, _) if port == 443 => Some(Frontend::Tls),
            (None, _) if port == 80 => Some(Frontend::Http),
            (None, _) => None,
        }
    })
}

/// The ports a policy's rules need a listener on.
fn policy_ports(policy: &NetworkPolicy) -> Vec<u16> {
    let mut ports: Vec<u16> = policy.peers.iter().flat_map(|p| p.ports.clone()).collect();
    for rule in &policy.egress {
        let candidates: Vec<u16> = if rule.ports.is_empty() {
            vec![443]
        } else {
            rule.ports.clone()
        };
        for port in candidates {
            if frontend_of(policy, port).is_some() {
                ports.push(port);
            }
        }
    }
    ports.sort_unstable();
    ports.dedup();
    ports
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! AEGIS ADR-169 D3 (`tls: terminate`, `paths`, `inject`) and ADR-172 D3: the
//! network layer terminates a named host's TLS under a CA of the run's own,
//! verifies the upstream itself, and adds a vault secret to each request the
//! container sent without it.
//!
//! Every connection is an in-memory stream from the step's address; the
//! upstream is a TLS server on loopback whose certificate a test CA signed.
//!
//! | Clause | Test |
//! |---|---|
//! | the secret is added on every request, and never reaches the container | `a_secret_is_added_to_every_request_and_the_container_never_reads_it` |
//! | the container's own header of the name is dropped | `the_containers_own_header_of_the_name_never_reaches_the_upstream` |
//! | through the CONNECT proxy | `a_connect_to_a_terminated_host_is_terminated` |
//! | HTTP/2 | `an_http2_client_and_upstream_speak_http2_with_the_secret_added` |
//! | an unnamed SNI is refused, no leaf minted | `a_name_no_terminate_rule_holds_is_refused` |
//! | plaintext to a terminated port | `plain_http_to_a_terminated_host_is_refused` |
//! | another host's name inside the connection | `a_request_naming_another_host_is_refused_and_carries_no_secret` |
//! | `paths` | `a_request_outside_the_rules_paths_is_refused` |
//! | a protocol upgrade | `an_upgrade_on_a_terminated_connection_is_refused_in_a_sentence` |
//! | the upstream is verified, and never with the run's CA | `an_upstream_the_node_does_not_trust_is_never_sent_a_request` |
//! | a private address | `a_terminated_host_at_a_private_address_is_refused` |
//! | a secret that cannot be read | `a_secret_that_cannot_be_read_ends_the_connection_before_any_dial` |
//! | read on every connection | `the_secret_is_read_again_for_each_connection` |
//! | the CA is for a terminating container only | `only_a_container_with_a_terminate_rule_is_given_the_runs_ca` |
//! | events name the header and the path, never the value | `no_event_holds_the_secrets_value` |
//! | admission | `inject_is_refused_where_it_could_send_the_secret_elsewhere` |
//!
//! AEGIS ADR-169 D12: a host the node lists in `seal_audiences` is told which
//! run a request comes from.
//!
//! | Clause | Test |
//! |---|---|
//! | the attestation is added, and the node's published key verifies it | `a_listed_host_is_sent_the_runs_attestation_which_the_published_key_verifies` |
//! | nothing is added for another host | `a_host_the_node_does_not_list_is_sent_no_attestation` |
//! | the attestation is not read back | `a_trace_to_a_listed_host_is_refused` |
//! | the node's setting | `a_node_lists_its_seal_audiences_by_name` |

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aegis_orchestrator_core::domain::network_decision::{DenyReason, InternalHosts};
use aegis_orchestrator_core::domain::network_event::{
    NetworkEvent, NetworkEventContext, NetworkEventSink,
};
use aegis_orchestrator_core::domain::network_policy::NetworkPolicy;
use aegis_orchestrator_core::domain::node_config::{NetworkLayerConfig, SealConfig};
use aegis_orchestrator_core::domain::secrets::SensitiveString;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workspace_secrets::{RunSecrets, SecretRef};
use aegis_orchestrator_core::infrastructure::network_layer::nal::{
    ContainerBinding, Dialer, Frontend, Resolver, RunNal, Upstream,
};
use aegis_orchestrator_core::infrastructure::network_layer::terminate::{
    NodeTermination, RunAttestationClaims, RunTermination, RUN_ATTESTATION_TYP,
};
use aegis_orchestrator_core::infrastructure::seal::signature::SecurityTokenIssuer;
use http_body_util::{BodyExt, Empty, Full};
use rcgen::{
    BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair, KeyUsagePurpose, SanType,
    PKCS_ECDSA_P256_SHA256,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::rustls::crypto::ring::default_provider;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName,
};
use tokio_rustls::rustls::{ClientConfig, RootCertStore, ServerConfig};
use tokio_rustls::{TlsAcceptor, TlsConnector};

const NAL: Ipv4Addr = Ipv4Addr::new(10, 89, 0, 2);
const STEP: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 89, 0, 3));
const PLAIN_STEP: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 89, 0, 4));
const PUBLIC: IpAddr = IpAddr::V4(Ipv4Addr::new(93, 184, 215, 14));
const KEY: &str = "sk-model-key-7f3a";

const HARNESS: &str = r#"
egress:
  - host: api.model.example
    ports: [443]
    protocol: http
    tls: terminate
    inject:
      header: x-api-key
      secret: "((secret.model/api#key))"
  - host: deploy.example.com
    ports: [443]
    protocol: http
    tls: terminate
    paths: ["POST /v1/deploy/"]
    inject:
      header: authorization
      secret: "Bearer ((secret.model/api#key))"
  - host: private.example.com
    ports: [443]
    protocol: http
    tls: terminate
"#;

const PASSTHROUGH: &str =
    "egress:\n  - host: carbonforge.dev\n    ports: [443]\n    protocol: tls\n";

#[derive(Default)]
struct Events(Mutex<Vec<NetworkEvent>>);

impl NetworkEventSink for Events {
    fn record(&self, event: NetworkEvent) {
        self.0.lock().unwrap().push(event);
    }
}

impl Events {
    fn denials(&self) -> Vec<DenyReason> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                NetworkEvent::NetworkConnectionDenied { reason, .. } => Some(*reason),
                _ => None,
            })
            .collect()
    }

    fn close_reasons(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                NetworkEvent::NetworkConnectionClosed { close_reason, .. } => {
                    Some(close_reason.clone())
                }
                _ => None,
            })
            .collect()
    }
}

struct Names;

#[async_trait::async_trait]
impl Resolver for Names {
    async fn resolve(&self, name: &str) -> io::Result<Vec<IpAddr>> {
        Ok(match name {
            "private.example.com" => vec!["10.0.0.9".parse().unwrap()],
            _ => vec![PUBLIC],
        })
    }
}

#[derive(Default)]
struct Loopback {
    port: Mutex<Option<u16>>,
    dialled: Mutex<Vec<SocketAddr>>,
}

#[async_trait::async_trait]
impl Dialer for Loopback {
    async fn dial(&self, address: SocketAddr) -> io::Result<Box<dyn Upstream>> {
        self.dialled.lock().unwrap().push(address);
        let port = self
            .port
            .lock()
            .unwrap()
            .ok_or_else(|| io::Error::new(io::ErrorKind::ConnectionRefused, "no server"))?;
        Ok(Box::new(TcpStream::connect(("127.0.0.1", port)).await?))
    }
}

/// The run's vault: one key, and how often it was read.
struct Vault {
    value: Option<&'static str>,
    reads: Mutex<u32>,
}

#[async_trait::async_trait]
impl RunSecrets for Vault {
    async fn read(
        &self,
        _tenant: &TenantId,
        _run: uuid::Uuid,
        reference: &SecretRef,
    ) -> Result<SensitiveString, String> {
        *self.reads.lock().unwrap() += 1;
        assert_eq!(
            (reference.path.as_str(), reference.field.as_str()),
            ("model/api", "key")
        );
        self.value
            .map(SensitiveString::new)
            .ok_or_else(|| "the secret model/api#key could not be read".to_string())
    }
}

/// A CA of the test's own, and the certificates it signs.
struct TestCa {
    pem: String,
    issuer: Issuer<'static, KeyPair>,
}

impl TestCa {
    fn new() -> Self {
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        let pem = params.self_signed(&key).unwrap().pem();
        Self {
            pem,
            issuer: Issuer::new(params, key),
        }
    }

    fn server(&self, name: &str, alpn: &[&[u8]]) -> ServerConfig {
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let mut params = CertificateParams::default();
        params.subject_alt_names = vec![SanType::DnsName(name.to_string().try_into().unwrap())];
        let leaf = params.signed_by(&key, &self.issuer).unwrap();
        let mut config = ServerConfig::builder_with_provider(Arc::new(default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf.der().clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
            )
            .unwrap();
        config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
        config
    }
}

struct Run {
    nal: RunNal,
    events: Arc<Events>,
    dialer: Arc<Loopback>,
    vault: Arc<Vault>,
    ca: TestCa,
}

fn policy(yaml: &str) -> NetworkPolicy {
    serde_yaml::from_str(yaml).unwrap()
}

fn binding(yaml: &str) -> ContainerBinding {
    ContainerBinding {
        policy: policy(yaml),
        context: NetworkEventContext {
            tenant_id: "u-test".into(),
            execution_id: uuid::Uuid::nil(),
            state_name: Some("HARNESS".into()),
            container_role: "step".into(),
            workload_identity: None,
        },
        peers: HashMap::new(),
    }
}

fn run_with(value: Option<&'static str>) -> Run {
    let ca = TestCa::new();
    let events = Arc::new(Events::default());
    let dialer = Arc::new(Loopback::default());
    let vault = Arc::new(Vault {
        value,
        reads: Mutex::new(0),
    });
    let nal = RunNal::new(
        NAL,
        Arc::new(Names),
        dialer.clone(),
        InternalHosts::default(),
        events.clone(),
    );
    let node = NodeTermination::new(Some(ca.pem.as_bytes()), Some(vault.clone())).unwrap();
    nal.set_termination(RunTermination::mint(uuid::Uuid::nil(), node).unwrap());
    nal.bind_container(STEP, binding(HARNESS));
    nal.bind_container(PLAIN_STEP, binding(PASSTHROUGH));
    Run {
        nal,
        events,
        dialer,
        vault,
        ca,
    }
}

fn run() -> Run {
    run_with(Some(KEY))
}

async fn read_head<S: AsyncRead + Unpin>(stream: &mut S) -> Option<String> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte).await {
            Ok(1) => head.push(byte[0]),
            _ => return None,
        }
    }
    Some(String::from_utf8(head).unwrap())
}

/// An HTTP/1.1 TLS server for `name` that answers `ok` to every request and
/// keeps each request's head.
async fn upstream(run: &Run, config: ServerConfig) -> Arc<Mutex<Vec<String>>> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    *run.dialer.port.lock().unwrap() = Some(listener.local_addr().unwrap().port());
    let heads = Arc::new(Mutex::new(Vec::new()));
    let kept = heads.clone();
    let acceptor = TlsAcceptor::from(Arc::new(config));
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            let kept = kept.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
                while let Some(head) = read_head(&mut tls).await {
                    kept.lock().unwrap().push(head);
                    if tls
                        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            });
        }
    });
    heads
}

fn connect(run: &Run, frontend: Frontend, port: u16) -> DuplexStream {
    let (client, server) = tokio::io::duplex(64 * 1024);
    let nal = run.nal.clone();
    tokio::spawn(async move { nal.handle(server, STEP, port, frontend).await });
    client
}

/// The step's TLS client, which trusts the run's CA alone.
async fn step_tls<S: AsyncRead + AsyncWrite + Unpin>(
    run: &Run,
    stream: S,
    name: &str,
    alpn: &[&[u8]],
) -> io::Result<tokio_rustls::client::TlsStream<S>> {
    let pem = run
        .nal
        .run_ca_for(STEP)
        .expect("a step with a terminate rule is given the run's CA");
    let mut roots = RootCertStore::empty();
    for certificate in CertificateDer::pem_slice_iter(pem.as_bytes()) {
        roots.add(certificate.unwrap()).unwrap();
    }
    let mut config = ClientConfig::builder_with_provider(Arc::new(default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    TlsConnector::from(Arc::new(config))
        .connect(ServerName::try_from(name.to_string()).unwrap(), stream)
        .await
}

/// One exchange on an open HTTP/1.1 connection: the answer's head and body.
async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(stream: &mut S, request: &str) -> String {
    stream.write_all(request.as_bytes()).await.unwrap();
    let read = async {
        let head = read_head(stream).await.expect("an answer");
        let length = head
            .lines()
            .find_map(|l| {
                let (name, value) = l.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().unwrap())
            })
            .unwrap_or(0);
        let mut body = vec![0u8; length];
        stream.read_exact(&mut body).await.unwrap();
        head + &String::from_utf8(body).unwrap()
    };
    tokio::time::timeout(Duration::from_secs(5), read)
        .await
        .expect("an answer within 5s")
}

fn header<'a>(head: &'a str, name: &str) -> Vec<&'a str> {
    head.lines()
        .filter_map(|l| l.split_once(':'))
        .filter(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.trim())
        .collect()
}

#[tokio::test]
async fn a_secret_is_added_to_every_request_and_the_container_never_reads_it() {
    let run = run();
    let heads = upstream(&run, run.ca.server("api.model.example", &[b"http/1.1"])).await;
    let stream = connect(&run, Frontend::Tls, 443);
    let mut tls = step_tls(&run, stream, "api.model.example", &[b"http/1.1"])
        .await
        .unwrap();
    for _ in 0..2 {
        let answer = exchange(
            &mut tls,
            "GET /v1/models HTTP/1.1\r\nHost: api.model.example\r\n\r\n",
        )
        .await;
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        assert!(answer.ends_with("ok"), "{answer}");
        assert!(!answer.contains(KEY));
    }
    let heads = heads.lock().unwrap().clone();
    assert_eq!(heads.len(), 2);
    for head in heads {
        assert!(head.starts_with("GET /v1/models HTTP/1.1\r\n"), "{head}");
        assert_eq!(header(&head, "x-api-key"), vec![KEY]);
        assert_eq!(header(&head, "host"), vec!["api.model.example"]);
    }
    assert_eq!(
        *run.dialer.dialled.lock().unwrap(),
        vec![SocketAddr::new(PUBLIC, 443)]
    );
}

#[tokio::test]
async fn the_containers_own_header_of_the_name_never_reaches_the_upstream() {
    let run = run();
    let heads = upstream(&run, run.ca.server("api.model.example", &[])).await;
    let stream = connect(&run, Frontend::Tls, 443);
    let mut tls = step_tls(&run, stream, "api.model.example", &[])
        .await
        .unwrap();
    exchange(
        &mut tls,
        "GET / HTTP/1.1\r\nHost: api.model.example\r\nX-Api-Key: mine\r\nx-api-key: mine-too\r\n\
         Proxy-Authorization: Basic eA==\r\nConnection: keep-alive, x-api-key\r\n\r\n",
    )
    .await;
    let head = heads.lock().unwrap()[0].clone();
    assert_eq!(header(&head, "x-api-key"), vec![KEY]);
    assert!(header(&head, "proxy-authorization").is_empty(), "{head}");
    assert!(header(&head, "connection").is_empty(), "{head}");
}

const FORGE: &str = "forge.example.com";
const SEAL_ISSUER: &str = "https://aegis.example.test";
const SEAL_PEM: &str = include_str!("fixtures/seal-test-rsa.pem");

const ATTESTED: &str = r#"
egress:
  - host: forge.example.com
    ports: [443]
    protocol: http
    tls: terminate
  - host: api.model.example
    ports: [443]
    protocol: http
    tls: terminate
"#;

/// A run on a node that lists `forge.example.com` in `seal_audiences`, and
/// the node's SEAL issuer.
fn attesting_run() -> (Run, Arc<SecurityTokenIssuer>) {
    let ca = TestCa::new();
    let events = Arc::new(Events::default());
    let dialer = Arc::new(Loopback::default());
    let vault = Arc::new(Vault {
        value: Some(KEY),
        reads: Mutex::new(0),
    });
    let nal = RunNal::new(
        NAL,
        Arc::new(Names),
        dialer.clone(),
        InternalHosts::default(),
        events.clone(),
    );
    let issuer = Arc::new(
        SecurityTokenIssuer::new(SEAL_PEM, SEAL_ISSUER, &SealConfig::default()).unwrap(),
    );
    let node = NodeTermination::new(Some(ca.pem.as_bytes()), Some(vault.clone()))
        .unwrap()
        .with_seal_audiences([FORGE], issuer.clone());
    nal.set_termination(RunTermination::mint(uuid::Uuid::nil(), node).unwrap());
    nal.bind_container(STEP, binding(ATTESTED));
    let run = Run {
        nal,
        events,
        dialer,
        vault,
        ca,
    };
    (run, issuer)
}

#[tokio::test]
async fn a_listed_host_is_sent_the_runs_attestation_which_the_published_key_verifies() {
    let (run, issuer) = attesting_run();
    let heads = upstream(&run, run.ca.server(FORGE, &[b"http/1.1"])).await;
    let stream = connect(&run, Frontend::Tls, 443);
    let mut tls = step_tls(&run, stream, "forge.example.com", &[b"http/1.1"])
        .await
        .unwrap();
    // What the container sends under the name never reaches the host.
    let answer = exchange(
        &mut tls,
        "GET /api/mcp HTTP/1.1\r\nHost: forge.example.com\r\nSeal-Attestation: forged\r\n\r\n",
    )
    .await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    let head = heads.lock().unwrap()[0].clone();
    let sent = header(&head, "seal-attestation");
    assert_eq!(sent.len(), 1, "{head}");

    // The receiver's side: the key as the node publishes it.
    let published: jsonwebtoken::jwk::JwkSet = serde_json::from_value(issuer.jwks()).unwrap();
    let signed = jsonwebtoken::decode_header(sent[0]).unwrap();
    assert_eq!(signed.typ.as_deref(), Some(RUN_ATTESTATION_TYP));
    let kid = signed.kid.as_deref().expect("a key is named");
    let key = published.find(kid).expect("the key is published");
    let mut validation = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::RS256);
    validation.set_audience(&["https://forge.example.com"]);
    validation.set_issuer(&[SEAL_ISSUER]);
    let claims = jsonwebtoken::decode::<RunAttestationClaims>(
        sent[0],
        &jsonwebtoken::DecodingKey::from_jwk(key).unwrap(),
        &validation,
    )
    .expect("the published key verifies the attestation")
    .claims;
    assert_eq!(claims.tenant_id, "u-test");
    assert_eq!(claims.exec_id, uuid::Uuid::nil().to_string());
    assert!(claims.exp > claims.iat && claims.exp - claims.iat <= 300);
    assert!(!claims.jti.is_empty());
    // The container is answered, and is not given what was sent for it.
    assert!(!answer.contains(sent[0]), "{answer}");
}

#[tokio::test]
async fn a_host_the_node_does_not_list_is_sent_no_attestation() {
    let (run, _) = attesting_run();
    let heads = upstream(&run, run.ca.server("api.model.example", &[b"http/1.1"])).await;
    let stream = connect(&run, Frontend::Tls, 443);
    let mut tls = step_tls(&run, stream, "api.model.example", &[b"http/1.1"])
        .await
        .unwrap();
    let answer = exchange(
        &mut tls,
        "GET /v1/models HTTP/1.1\r\nHost: api.model.example\r\n\r\n",
    )
    .await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    let head = heads.lock().unwrap()[0].clone();
    assert!(header(&head, "seal-attestation").is_empty(), "{head}");
}

#[tokio::test]
async fn a_trace_to_a_listed_host_is_refused() {
    // TRACE answers with the request's own headers, the attestation among
    // them.
    let (run, _) = attesting_run();
    let heads = upstream(&run, run.ca.server(FORGE, &[b"http/1.1"])).await;
    let stream = connect(&run, Frontend::Tls, 443);
    let mut tls = step_tls(&run, stream, "forge.example.com", &[b"http/1.1"])
        .await
        .unwrap();
    let answer = exchange(
        &mut tls,
        "TRACE / HTTP/1.1\r\nHost: forge.example.com\r\n\r\n",
    )
    .await;
    assert!(answer.starts_with("HTTP/1.1 403"), "{answer}");
    assert!(heads.lock().unwrap().is_empty());
    assert_eq!(run.events.denials(), vec![DenyReason::NotInPolicy]);
}

#[test]
fn a_node_lists_its_seal_audiences_by_name() {
    let read = |audiences: &str| {
        serde_yaml::from_str::<NetworkLayerConfig>(&format!(
            "subnet_pool: 10.128.0.0/16\nattach: {{container: {{container: core}}}}\n{audiences}"
        ))
        .unwrap()
    };
    let config = read("seal_audiences: [forge.example.com, aegis-core]\n");
    config.validate().unwrap();
    assert_eq!(
        config.seal_audiences,
        vec!["forge.example.com", "aegis-core"]
    );
    assert!(read("").seal_audiences.is_empty());
    for bad in [
        "https://forge.example.com",
        "forge.example.com:443",
        "forge.example.com/api",
        "*.example.com",
        "93.184.215.14",
        "",
    ] {
        let e = read(&format!("seal_audiences: [{bad:?}]\n"))
            .validate()
            .unwrap_err()
            .to_string();
        assert!(e.contains("spec.network_layer.seal_audiences"), "{e}");
    }
}

#[tokio::test]
async fn a_connect_to_a_terminated_host_is_terminated() {
    let run = run();
    let heads = upstream(&run, run.ca.server("api.model.example", &[])).await;
    let mut stream = connect(&run, Frontend::Proxy, 3128);
    stream
        .write_all(b"CONNECT api.model.example:443 HTTP/1.1\r\n\r\n")
        .await
        .unwrap();
    let established = read_head(&mut stream).await.unwrap();
    assert!(established.starts_with("HTTP/1.1 200"), "{established}");
    let mut tls = step_tls(&run, stream, "api.model.example", &[])
        .await
        .unwrap();
    exchange(
        &mut tls,
        "GET / HTTP/1.1\r\nHost: api.model.example\r\n\r\n",
    )
    .await;
    assert_eq!(
        header(&heads.lock().unwrap()[0], "x-api-key"),
        vec![KEY],
        "the CONNECT proxy terminates as the TLS port does"
    );
}

#[tokio::test]
async fn an_http2_client_and_upstream_speak_http2_with_the_secret_added() {
    use hyper::body::Incoming;
    use hyper::service::service_fn;
    use hyper_util::rt::{TokioExecutor, TokioIo};
    let run = run();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    *run.dialer.port.lock().unwrap() = Some(listener.local_addr().unwrap().port());
    let acceptor = TlsAcceptor::from(Arc::new(
        run.ca.server("api.model.example", &[b"h2", b"http/1.1"]),
    ));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let kept = seen.clone();
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let tls = acceptor.accept(tcp).await.unwrap();
        let service = service_fn(move |request: hyper::Request<Incoming>| {
            let kept = kept.clone();
            async move {
                kept.lock().unwrap().push((
                    request.version(),
                    request.uri().to_string(),
                    request.headers().get("x-api-key").cloned(),
                ));
                Ok::<_, std::convert::Infallible>(hyper::Response::new(Full::new(
                    bytes::Bytes::from_static(b"ok"),
                )))
            }
        });
        let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
            .serve_connection(TokioIo::new(tls), service)
            .await;
    });
    let stream = connect(&run, Frontend::Tls, 443);
    let tls = step_tls(&run, stream, "api.model.example", &[b"h2", b"http/1.1"])
        .await
        .unwrap();
    assert_eq!(tls.get_ref().1.alpn_protocol(), Some(&b"h2"[..]));
    let (mut sender, connection) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
            .await
            .unwrap();
    tokio::spawn(connection);
    let request = hyper::Request::builder()
        .uri("https://api.model.example/v1/messages")
        .header("x-api-key", "mine")
        .body(Empty::<bytes::Bytes>::new())
        .unwrap();
    let answer = tokio::time::timeout(Duration::from_secs(5), sender.send_request(request))
        .await
        .expect("an answer within 5s")
        .unwrap();
    assert_eq!(answer.status(), 200);
    assert_eq!(
        answer.into_body().collect().await.unwrap().to_bytes(),
        &b"ok"[..]
    );
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, hyper::Version::HTTP_2);
    assert_eq!(seen[0].1, "https://api.model.example/v1/messages");
    assert_eq!(seen[0].2.as_ref().unwrap().to_str().unwrap(), KEY);
}

#[tokio::test]
async fn a_name_no_terminate_rule_holds_is_refused() {
    let run = run();
    let stream = connect(&run, Frontend::Tls, 443);
    assert!(step_tls(&run, stream, "evil.example.org", &[])
        .await
        .is_err());
    assert_eq!(run.events.denials(), vec![DenyReason::NotInPolicy]);
    assert!(run.dialer.dialled.lock().unwrap().is_empty());
}

#[tokio::test]
async fn plain_http_to_a_terminated_host_is_refused() {
    let run = run();
    for request in [
        "GET http://api.model.example:443/v1/models HTTP/1.1\r\nHost: api.model.example:443\r\n\r\n",
        "CONNECT api.model.example:80 HTTP/1.1\r\n\r\n",
    ] {
        let mut stream = connect(&run, Frontend::Proxy, 3128);
        let answer = exchange(&mut stream, request).await;
        assert!(answer.starts_with("HTTP/1.1 403"), "{answer}");
    }
    assert!(run.dialer.dialled.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_request_naming_another_host_is_refused_and_carries_no_secret() {
    let run = run();
    let heads = upstream(&run, run.ca.server("api.model.example", &[])).await;
    let stream = connect(&run, Frontend::Tls, 443);
    let mut tls = step_tls(&run, stream, "api.model.example", &[])
        .await
        .unwrap();
    let answer = exchange(&mut tls, "GET / HTTP/1.1\r\nHost: evil.example.org\r\n\r\n").await;
    assert!(answer.starts_with("HTTP/1.1 421"), "{answer}");
    assert!(heads.lock().unwrap().is_empty());
    assert_eq!(run.events.denials(), vec![DenyReason::SniMismatch]);
}

#[tokio::test]
async fn a_request_outside_the_rules_paths_is_refused() {
    let run = run();
    let heads = upstream(&run, run.ca.server("deploy.example.com", &[])).await;
    let stream = connect(&run, Frontend::Tls, 443);
    let mut tls = step_tls(&run, stream, "deploy.example.com", &[])
        .await
        .unwrap();
    for line in [
        "GET /v1/deploy/site",
        "POST /v1/admin",
        "POST /v1/deploy/../admin",
        "POST /v1/deploy/%2e%2e/admin",
        "POST /v1/deploy/..%2fadmin",
    ] {
        let answer = exchange(
            &mut tls,
            &format!("{line} HTTP/1.1\r\nHost: deploy.example.com\r\nContent-Length: 0\r\n\r\n"),
        )
        .await;
        assert!(answer.starts_with("HTTP/1.1 403"), "{line}: {answer}");
    }
    assert!(heads.lock().unwrap().is_empty());
    let answer = exchange(
        &mut tls,
        "POST /v1/deploy/site?now=1 HTTP/1.1\r\nHost: deploy.example.com\r\nContent-Length: 0\r\n\r\n",
    )
    .await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    let head = heads.lock().unwrap()[0].clone();
    assert!(
        head.starts_with("POST /v1/deploy/site?now=1 HTTP/1.1"),
        "{head}"
    );
    assert_eq!(
        header(&head, "authorization"),
        vec![format!("Bearer {KEY}").as_str()]
    );
}

#[tokio::test]
async fn an_upgrade_on_a_terminated_connection_is_refused_in_a_sentence() {
    let run = run();
    let heads = upstream(&run, run.ca.server("api.model.example", &[])).await;
    let stream = connect(&run, Frontend::Tls, 443);
    let mut tls = step_tls(&run, stream, "api.model.example", &[])
        .await
        .unwrap();
    let answer = exchange(
        &mut tls,
        "GET /socket HTTP/1.1\r\nHost: api.model.example\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n",
    )
    .await;
    assert!(answer.starts_with("HTTP/1.1 403"), "{answer}");
    assert!(answer.contains("no protocol upgrade"), "{answer}");
    assert!(heads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_upstream_the_node_does_not_trust_is_never_sent_a_request() {
    let run = run();
    let stranger = TestCa::new();
    let heads = upstream(&run, stranger.server("api.model.example", &[])).await;
    let stream = connect(&run, Frontend::Tls, 443);
    assert!(step_tls(&run, stream, "api.model.example", &[])
        .await
        .is_err());
    assert!(heads.lock().unwrap().is_empty());
    let reasons = run.events.close_reasons();
    assert_eq!(reasons.len(), 1);
    assert!(
        reasons[0].starts_with("the upstream's TLS failed"),
        "{reasons:?}"
    );
}

#[tokio::test]
async fn a_terminated_host_at_a_private_address_is_refused() {
    let run = run();
    let stream = connect(&run, Frontend::Tls, 443);
    assert!(step_tls(&run, stream, "private.example.com", &[])
        .await
        .is_err());
    assert_eq!(run.events.denials(), vec![DenyReason::PrivateAddress]);
    assert!(run.dialer.dialled.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_secret_that_cannot_be_read_ends_the_connection_before_any_dial() {
    let run = run_with(None);
    let stream = connect(&run, Frontend::Tls, 443);
    assert!(step_tls(&run, stream, "api.model.example", &[])
        .await
        .is_err());
    assert!(run.dialer.dialled.lock().unwrap().is_empty());
    assert_eq!(
        run.events.close_reasons(),
        vec!["the secret model/api#key could not be read".to_string()]
    );
}

#[tokio::test]
async fn the_secret_is_read_again_for_each_connection() {
    let run = run();
    let _heads = upstream(&run, run.ca.server("api.model.example", &[])).await;
    for _ in 0..2 {
        let stream = connect(&run, Frontend::Tls, 443);
        let mut tls = step_tls(&run, stream, "api.model.example", &[])
            .await
            .unwrap();
        exchange(
            &mut tls,
            "GET / HTTP/1.1\r\nHost: api.model.example\r\n\r\n",
        )
        .await;
    }
    assert_eq!(*run.vault.reads.lock().unwrap(), 2);
}

#[tokio::test]
async fn only_a_container_with_a_terminate_rule_is_given_the_runs_ca() {
    let run = run();
    let ca = run.nal.run_ca_for(STEP).unwrap();
    assert!(ca.starts_with("-----BEGIN CERTIFICATE-----"), "{ca}");
    assert!(!ca.contains("PRIVATE KEY"));
    assert_eq!(run.nal.run_ca_for(PLAIN_STEP), None);
}

#[tokio::test]
async fn no_event_holds_the_secrets_value() {
    let run = run();
    let _heads = upstream(&run, run.ca.server("api.model.example", &[])).await;
    let stream = connect(&run, Frontend::Tls, 443);
    let mut tls = step_tls(&run, stream, "api.model.example", &[])
        .await
        .unwrap();
    exchange(
        &mut tls,
        "GET / HTTP/1.1\r\nHost: api.model.example\r\n\r\n",
    )
    .await;
    let events = format!("{:?}", run.events.0.lock().unwrap());
    assert!(!events.contains(KEY), "{events}");
    assert!(
        events.contains("injecting x-api-key from ((secret.model/api#key))"),
        "{events}"
    );
}

#[test]
fn inject_is_refused_where_it_could_send_the_secret_elsewhere() {
    let refused = |rule: &str| {
        serde_yaml::from_str::<NetworkPolicy>(&format!("egress:\n  - {rule}\n"))
            .expect_err(rule)
            .to_string()
    };
    let inject = |header: &str, secret: &str| {
        format!("inject: {{header: \"{header}\", secret: \"{secret}\"}}")
    };
    let key = "((secret.model/api#key))";
    let passthrough = refused(&format!(
        "{{host: api.example.com, ports: [443], protocol: http, {}}}",
        inject("x-api-key", key)
    ));
    assert!(
        passthrough.contains("inject needs tls: terminate"),
        "{passthrough}"
    );
    let wildcard = refused(&format!(
        "{{host: \"*.example.com\", ports: [443], protocol: http, tls: terminate, {}}}",
        inject("x-api-key", key)
    ));
    assert!(wildcard.contains("inject names one host"), "{wildcard}");
    let literal = refused(&format!(
        "{{host: api.example.com, ports: [443], protocol: http, tls: terminate, {}}}",
        inject("x-api-key", "sk-live")
    ));
    assert!(
        literal.contains("inject names a header and a ((secret.PATH#FIELD))"),
        "{literal}"
    );
    assert!(!literal.contains("sk-live"), "{literal}");
    for header in ["host", "Content-Length", "connection", "x api key"] {
        let e = refused(&format!(
            "{{host: api.example.com, ports: [443], protocol: http, tls: terminate, {}}}",
            inject(header, key)
        ));
        assert!(e.contains("is not a header inject can set"), "{e}");
    }
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `tls: terminate` (AEGIS ADR-169 D3, ADR-172 D3).
//!
//! A rule that asks for it has its host's TLS ended at the network layer,
//! which then reads each request: it holds the request to the rule's
//! `paths`, and adds the rule's `inject` header from the run's vault, so the
//! container never holds the secret.
//!
//! - **The run's CA** ([`RunCa`]) is made at the run's start. Its key is in
//!   this process's memory alone and goes with the run. It signs a leaf only
//!   for a host a terminate rule has already admitted.
//! - **The upstream** is verified against the Mozilla roots and the node's
//!   own bundle, never the container's, and nothing is sent to one that does
//!   not verify.
//! - **The secret** is read again for every connection, is set after every
//!   header of the same name the container sent is dropped, and is in no
//!   event and no log line. A response header that repeats it is dropped.
//!   A response body is streamed as it is.
//! - **The run's attestation** (D12) is added to every request to a host the
//!   node lists in `spec.network_layer.seal_audiences`, and to no other. It
//!   is signed for each request by the node's SEAL key, which the published
//!   key verifies; whatever the container sent under the header's name is
//!   dropped.

use super::nal::{Dialer, Upstream};
use crate::domain::network_decision::DenyReason;
use crate::domain::network_policy::{EgressRule, NetworkPolicy, SecretInjection};
use crate::domain::tenant::TenantId;
use crate::domain::workspace_secrets::{references, render, scrub, RunSecrets, SecretRef};
use bytes::Bytes;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::client::conn::{http1 as client_http1, http2 as client_http2};
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::server::conn::{http1 as server_http1, http2 as server_http2};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode, Uri, Version};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, SanType, SerialNumber, PKCS_ECDSA_P256_SHA256,
};
use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_rustls::rustls::client::Resumption;
use tokio_rustls::rustls::crypto::ring::default_provider;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName,
};
use tokio_rustls::rustls::server::Acceptor;
use tokio_rustls::rustls::{ClientConfig, RootCertStore, ServerConfig};
use tokio_rustls::{LazyConfigAcceptor, TlsConnector};

/// How long a TLS handshake, or an upstream's accept, may take.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a run's certificates are valid: longer than any run.
const CERTIFICATE_DAYS: i64 = 30;
const HTTP2: &[u8] = b"h2";
const HTTP11: &[u8] = b"http/1.1";

type Answer = BoxBody<Bytes, hyper::Error>;

// ─── The node's half ────────────────────────────────────────────────────────

/// What a node terminates TLS with: the roots it trusts an upstream by, and
/// the vault it reads an `inject` secret from.
#[derive(Clone)]
pub struct NodeTermination {
    client: ClientConfig,
    secrets: Option<Arc<dyn RunSecrets>>,
    seal: Option<SealAudiences>,
}

/// The hosts a node tells which run a request comes from, and what signs it.
#[derive(Clone)]
struct SealAudiences {
    hosts: Arc<HashSet<String>>,
    signer: Arc<dyn RunAttestor>,
}

impl NodeTermination {
    /// Trust the Mozilla roots and `node_bundle`, the node's own CA bundle in
    /// PEM; read secrets from `secrets`. With none, a rule that injects is
    /// refused.
    pub fn new(
        node_bundle: Option<&[u8]>,
        secrets: Option<Arc<dyn RunSecrets>>,
    ) -> Result<Self, String> {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        if let Some(pem) = node_bundle {
            let mut certificates = Vec::new();
            for certificate in CertificateDer::pem_slice_iter(pem) {
                certificates.push(
                    certificate.map_err(|e| format!("the node's CA bundle is not PEM: {e}"))?,
                );
            }
            roots.add_parsable_certificates(certificates);
        }
        let mut client = ClientConfig::builder_with_provider(Arc::new(default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|e| format!("the network layer's TLS client: {e}"))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        // One run's connection never resumes another's session.
        client.resumption = Resumption::disabled();
        Ok(Self {
            client,
            secrets,
            seal: None,
        })
    }

    /// Add the run's attestation, signed by `signer`, to every request to one
    /// of `audiences` (`spec.network_layer.seal_audiences`, D12). With no
    /// audience, nothing is added to any request.
    pub fn with_seal_audiences<I, S>(mut self, audiences: I, signer: Arc<dyn RunAttestor>) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let hosts: HashSet<String> = audiences
            .into_iter()
            .map(|host| audience(host.as_ref()))
            .collect();
        self.seal = (!hosts.is_empty()).then(|| SealAudiences {
            hosts: Arc::new(hosts),
            signer,
        });
        self
    }

    /// What signs a run's attestation for `host`, where the node lists it.
    fn attestor_for(&self, host: &str) -> Option<Arc<dyn RunAttestor>> {
        let seal = self.seal.as_ref()?;
        seal.hosts
            .contains(&audience(host))
            .then(|| seal.signer.clone())
    }

    /// Whether `run` may run under `policy`: every secret its rules inject
    /// can be read now. The refusal names the rule, and so its host.
    pub async fn check(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        policy: &NetworkPolicy,
    ) -> Result<(), String> {
        for rule in &policy.egress {
            if let Some(inject) = &rule.inject {
                self.read(tenant_id, run, inject)
                    .await
                    .map_err(|e| format!("egress rule {rule} cannot be served: {e}"))?;
            }
        }
        Ok(())
    }

    async fn read(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        inject: &SecretInjection,
    ) -> Result<HashMap<SecretRef, String>, String> {
        let secrets = self
            .secrets
            .as_ref()
            .ok_or("this node has no secret store to inject from")?;
        let mut values = HashMap::new();
        for (_, reference) in references(&inject.secret)? {
            let value = secrets.read(tenant_id, run, &reference).await?;
            values.insert(reference, value.expose().to_string());
        }
        Ok(values)
    }
}

// ─── The run's attestation ──────────────────────────────────────────────────

/// The JWS `typ` of a run's SEAL attestation (AEGIS ADR-169 D12): it keeps the
/// attestation and every other token the SEAL key signs from being presented
/// as each other.
pub const RUN_ATTESTATION_TYP: &str = "seal-run+jwt";

/// The request header that carries it to a host the node lists.
pub const RUN_ATTESTATION_HEADER: &str = "seal-attestation";

/// How long an attestation lives, `iat` to `exp`, in seconds. One is signed
/// for every request.
pub const RUN_ATTESTATION_LIFETIME_SECONDS: i64 = 300;

/// What the node signs for one request of one run to one listed host.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RunAttestationClaims {
    /// The deployment's SEAL issuer, as its security tokens name it.
    pub iss: String,
    /// The host the request goes to, as an origin: `https://host`, with the
    /// port where it is not 443.
    pub aud: String,
    pub iat: i64,
    pub exp: i64,
    pub jti: String,
    pub tenant_id: String,
    /// The run.
    pub exec_id: String,
}

/// Signs a run's attestation. The key stays with the signer: the network
/// layer holds only what was signed, and a container neither.
#[async_trait::async_trait]
pub trait RunAttestor: Send + Sync {
    /// The attestation of `run` of `tenant_id` for `audience`, as a compact
    /// JWS.
    async fn attest(
        &self,
        tenant_id: &str,
        run: uuid::Uuid,
        audience: &str,
    ) -> Result<String, String>;
}

#[async_trait::async_trait]
impl RunAttestor for crate::infrastructure::seal::signature::SecurityTokenIssuer {
    async fn attest(
        &self,
        tenant_id: &str,
        run: uuid::Uuid,
        audience: &str,
    ) -> Result<String, String> {
        let now = chrono::Utc::now().timestamp();
        let claims = RunAttestationClaims {
            iss: self.issuer().to_string(),
            aud: audience.to_string(),
            iat: now,
            exp: now + RUN_ATTESTATION_LIFETIME_SECONDS,
            jti: uuid::Uuid::new_v4().to_string(),
            tenant_id: tenant_id.to_string(),
            exec_id: run.to_string(),
        };
        self.sign_typed(RUN_ATTESTATION_TYP, &claims)
            .await
            .map_err(|e| e.to_string())
    }
}

/// A host's name as `seal_audiences` are compared: without a trailing dot, in
/// lower case.
fn audience(host: &str) -> String {
    host.trim().trim_end_matches('.').to_ascii_lowercase()
}

/// Whose attestation a connection's requests carry.
struct Attest {
    signer: Arc<dyn RunAttestor>,
    tenant_id: String,
    execution_id: uuid::Uuid,
}

// ─── The run's CA ───────────────────────────────────────────────────────────

/// A run's own certificate authority. Its key never leaves this value.
pub struct RunCa {
    certificate: CertificateDer<'static>,
    pem: String,
    issuer: Issuer<'static, KeyPair>,
    leaf_key: KeyPair,
}

impl RunCa {
    fn mint(run: uuid::Uuid) -> Result<Self, String> {
        let failed = |e: rcgen::Error| format!("the run's CA could not be made: {e}");
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(failed)?;
        let leaf_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(failed)?;
        let mut params = certificate_params(&format!("AEGIS run {run}"));
        params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        params.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::DigitalSignature,
        ];
        let certificate = params.self_signed(&key).map_err(failed)?;
        Ok(Self {
            certificate: certificate.der().clone(),
            pem: certificate.pem(),
            issuer: Issuer::new(params, key),
            leaf_key,
        })
    }

    /// The server side of a connection to `host`, speaking `alpn` alone.
    fn server(&self, host: &str, alpn: Option<Vec<u8>>) -> Result<ServerConfig, String> {
        let failed = |e: String| format!("a certificate for {host} could not be made: {e}");
        let mut params = certificate_params("AEGIS network layer");
        let name = host
            .to_string()
            .try_into()
            .map_err(|e: rcgen::Error| failed(e.to_string()))?;
        params.subject_alt_names = vec![SanType::DnsName(name)];
        params.is_ca = IsCa::ExplicitNoCa;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        params.use_authority_key_identifier_extension = true;
        let leaf = params
            .signed_by(&self.leaf_key, &self.issuer)
            .map_err(|e| failed(e.to_string()))?;
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.leaf_key.serialize_der()));
        let mut config = ServerConfig::builder_with_provider(Arc::new(default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|e| failed(e.to_string()))?
            .with_no_client_auth()
            .with_single_cert(vec![leaf.der().clone(), self.certificate.clone()], key)
            .map_err(|e| failed(e.to_string()))?;
        config.alpn_protocols = alpn.into_iter().collect();
        Ok(config)
    }
}

fn certificate_params(common_name: &str) -> CertificateParams {
    let mut params = CertificateParams::default();
    let mut subject = DistinguishedName::new();
    subject.push(DnType::OrganizationName, "AEGIS");
    subject.push(DnType::CommonName, common_name);
    params.distinguished_name = subject;
    params.serial_number = Some(SerialNumber::from_slice(uuid::Uuid::new_v4().as_bytes()));
    let now = time::OffsetDateTime::now_utc();
    // A container's clock may be a little behind the node's.
    params.not_before = now - time::Duration::minutes(5);
    params.not_after = now + time::Duration::days(CERTIFICATE_DAYS);
    params
}

/// A run's TLS termination: the node's half and the run's CA.
pub struct RunTermination {
    ca: RunCa,
    node: NodeTermination,
}

impl RunTermination {
    /// Make `run`'s CA.
    pub fn mint(run: uuid::Uuid, node: NodeTermination) -> Result<Self, String> {
        Ok(Self {
            ca: RunCa::mint(run)?,
            node,
        })
    }

    /// The CA's certificate, in PEM: what a container is given to trust.
    pub fn ca_pem(&self) -> &str {
        &self.ca.pem
    }
}

// ─── One connection ─────────────────────────────────────────────────────────

/// The bytes a connection exchanged with its upstream.
#[derive(Default)]
pub(super) struct Counts {
    received: AtomicU64,
    sent: AtomicU64,
}

impl Counts {
    pub(super) fn received(&self) -> u64 {
        self.received.load(Ordering::Relaxed)
    }

    pub(super) fn sent(&self) -> u64 {
        self.sent.load(Ordering::Relaxed)
    }
}

/// An admitted connection whose TLS the network layer ends.
pub(super) struct Terminated {
    pub(super) run: Arc<RunTermination>,
    pub(super) dialer: Arc<dyn Dialer>,
    /// The host's pinned address, for every dial of this connection.
    pub(super) address: SocketAddr,
    pub(super) host: String,
    /// The policy's terminate rules that hold `host` and the port.
    pub(super) rules: Vec<EgressRule>,
    pub(super) tenant_id: String,
    pub(super) execution_id: uuid::Uuid,
    /// Records a request the connection's rules refuse.
    pub(super) denied: Arc<dyn Fn(DenyReason) + Send + Sync>,
    pub(super) counts: Arc<Counts>,
}

impl Terminated {
    /// Serve the container's `stream`, `replay` holding what was read of it,
    /// until either side ends. Answers why it closed.
    pub(super) async fn serve<S>(self, stream: S, replay: Vec<u8>) -> String
    where
        S: AsyncRead + AsyncWrite + Unpin + Send,
    {
        match self.exchange(stream, replay).await {
            Ok(()) => "closed".to_string(),
            Err(reason) => reason,
        }
    }

    async fn exchange<S>(self, stream: S, replay: Vec<u8>) -> Result<(), String>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send,
    {
        let rules = self.injections().await?;
        // D12: a host the node lists is told which run each request comes from.
        let signer = self.run.node.attestor_for(&self.host);
        let attest = signer.map(|signer| Attest {
            signer,
            tenant_id: self.tenant_id.clone(),
            execution_id: self.execution_id,
        });
        let accepting = LazyConfigAcceptor::new(
            Acceptor::default(),
            Replayed {
                replay,
                at: 0,
                stream,
            },
        );
        let start = within("the container's TLS handshake", accepting).await?;
        let offered: Vec<Vec<u8>> = start
            .client_hello()
            .alpn()
            .into_iter()
            .flatten()
            .filter(|protocol| *protocol == HTTP2 || *protocol == HTTP11)
            .map(<[u8]>::to_vec)
            .collect();
        let upstream = UpstreamHost {
            dialer: self.dialer.clone(),
            address: self.address,
            host: self.host.clone(),
            client: self.run.node.client.clone(),
            offered,
            counts: self.counts.clone(),
        };
        // The upstream first: the container is offered what it speaks.
        let (sender, alpn) = upstream.connect().await?;
        let http2 = alpn.as_deref() == Some(HTTP2);
        let config = self.run.ca.server(&self.host, alpn)?;
        let tls = within(
            "the container's TLS handshake",
            start.into_stream(Arc::new(config)),
        )
        .await?;
        let requests = Arc::new(Requests {
            authority: if self.address.port() == 443 {
                self.host.clone()
            } else {
                format!("{}:{}", self.host, self.address.port())
            },
            host: self.host,
            rules,
            denied: self.denied,
            attest,
            upstream,
            sender: tokio::sync::Mutex::new(sender),
        });
        let service = service_fn(move |request| {
            let requests = requests.clone();
            async move { Ok::<_, Infallible>(requests.answer(request).await) }
        });
        let served = if http2 {
            server_http2::Builder::new(TokioExecutor::new())
                .serve_connection(TokioIo::new(tls), service)
                .await
        } else {
            server_http1::Builder::new()
                .serve_connection(TokioIo::new(tls), service)
                .await
        };
        served.map_err(|e| format!("reset: {e}"))
    }

    /// Each rule with the header it injects, its secret read now.
    async fn injections(&self) -> Result<Vec<ServedRule>, String> {
        let tenant_id = TenantId::new(&self.tenant_id)
            .map_err(|e| format!("the run's tenant could not be read: {e}"))?;
        let mut served = Vec::with_capacity(self.rules.len());
        for rule in &self.rules {
            let Some(inject) = &rule.inject else {
                served.push(ServedRule {
                    rule: rule.clone(),
                    header: None,
                    values: HashMap::new(),
                });
                continue;
            };
            let values = self
                .run
                .node
                .read(&tenant_id, self.execution_id, inject)
                .await?;
            // Neither error below may carry what it could not read.
            let name = HeaderName::from_bytes(inject.header.trim().as_bytes())
                .map_err(|_| format!("{:?} is not a header name", inject.header))?;
            let mut value = HeaderValue::from_str(&render(&inject.secret, &values)?)
                .map_err(|_| format!("the secret for {name} does not fit in a header"))?;
            value.set_sensitive(true);
            served.push(ServedRule {
                rule: rule.clone(),
                header: Some((name, value)),
                values,
            });
        }
        Ok(served)
    }
}

/// `step`, within the handshake's time, its failure naming `what`.
async fn within<T>(
    what: &str,
    step: impl std::future::Future<Output = io::Result<T>>,
) -> Result<T, String> {
    match tokio::time::timeout(HANDSHAKE_TIMEOUT, step).await {
        Ok(Ok(done)) => Ok(done),
        Ok(Err(e)) => Err(format!("{what} failed: {e}")),
        Err(_) => Err(format!("{what} did not finish in {HANDSHAKE_TIMEOUT:?}")),
    }
}

struct ServedRule {
    rule: EgressRule,
    header: Option<(HeaderName, HeaderValue)>,
    /// What was read for the header, to drop a response header repeating it.
    values: HashMap<SecretRef, String>,
}

/// The upstream of one connection, dialled again when it hung up between two
/// requests.
struct UpstreamHost {
    dialer: Arc<dyn Dialer>,
    address: SocketAddr,
    host: String,
    client: ClientConfig,
    offered: Vec<Vec<u8>>,
    counts: Arc<Counts>,
}

enum Sender {
    Http1(client_http1::SendRequest<Incoming>),
    Http2(client_http2::SendRequest<Incoming>),
}

impl Sender {
    async fn ready(&mut self) -> bool {
        match self {
            Sender::Http1(sender) => sender.ready().await.is_ok(),
            Sender::Http2(sender) => sender.ready().await.is_ok(),
        }
    }
}

impl UpstreamHost {
    /// Dial the pinned address, verify the host's certificate, and open HTTP
    /// on it. Answers the protocol agreed.
    async fn connect(&self) -> Result<(Sender, Option<Vec<u8>>), String> {
        let stream = within("the upstream's connection", self.dialer.dial(self.address)).await?;
        let name = ServerName::try_from(self.host.clone())
            .map_err(|e| format!("{} is not a server name: {e}", self.host))?;
        let mut client = self.client.clone();
        client.alpn_protocols = self.offered.clone();
        let tls = within(
            "the upstream's TLS",
            TlsConnector::from(Arc::new(client)).connect(
                name,
                Counted {
                    stream,
                    counts: self.counts.clone(),
                },
            ),
        )
        .await?;
        let alpn = tls.get_ref().1.alpn_protocol().map(<[u8]>::to_vec);
        let opened = |e: hyper::Error| format!("the upstream's HTTP failed: {e}");
        let io = TokioIo::new(tls);
        let sender = if alpn.as_deref() == Some(HTTP2) {
            let (sender, connection) = client_http2::handshake(TokioExecutor::new(), io)
                .await
                .map_err(opened)?;
            tokio::spawn(connection);
            Sender::Http2(sender)
        } else {
            let (sender, connection) = client_http1::handshake(io).await.map_err(opened)?;
            tokio::spawn(connection);
            Sender::Http1(sender)
        };
        Ok((sender, alpn))
    }
}

/// A request the network layer answers itself, in a sentence.
struct Refused(StatusCode, String);

/// The requests of one connection.
struct Requests {
    host: String,
    authority: String,
    rules: Vec<ServedRule>,
    denied: Arc<dyn Fn(DenyReason) + Send + Sync>,
    /// Set where the node lists `host` in its `seal_audiences`.
    attest: Option<Attest>,
    upstream: UpstreamHost,
    sender: tokio::sync::Mutex<Sender>,
}

impl Requests {
    async fn answer(&self, request: Request<Incoming>) -> Response<Answer> {
        match self.forward(request).await {
            Ok(response) => response,
            Err(Refused(status, sentence)) => {
                let body = Full::new(Bytes::from(format!(
                    "the AEGIS network layer refused this request: {sentence}\n"
                )))
                .map_err(|never: Infallible| match never {})
                .boxed();
                let mut response = Response::new(body);
                *response.status_mut() = status;
                response
                    .headers_mut()
                    .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
                response
            }
        }
    }

    async fn forward(&self, request: Request<Incoming>) -> Result<Response<Answer>, Refused> {
        let served = self.admit(&request)?;
        let (mut parts, body) = request.into_parts();
        let trailers = parts
            .headers
            .get(header::TE)
            .is_some_and(|te| te.as_bytes() == b"trailers");
        strip_hop_by_hop(&mut parts.headers);
        parts.headers.remove(header::EXPECT);
        if let Some((name, value)) = &served.header {
            parts.headers.remove(name);
            parts.headers.insert(name.clone(), value.clone());
        }
        let mut attested = None;
        if let Some(attest) = &self.attest {
            let unsigned = |e: &str| {
                Refused(
                    StatusCode::BAD_GATEWAY,
                    format!(
                        "the run's attestation for {} could not be made: {e}",
                        self.host
                    ),
                )
            };
            let audience = format!("https://{}", self.authority);
            let token = attest
                .signer
                .attest(&attest.tenant_id, attest.execution_id, &audience)
                .await
                .map_err(|e| unsigned(&e))?;
            let mut value = HeaderValue::from_str(&token)
                .map_err(|_| unsigned("it does not fit in a header"))?;
            value.set_sensitive(true);
            // Whatever the container sent under the name is dropped with it.
            parts.headers.insert(RUN_ATTESTATION_HEADER, value);
            attested = Some(token);
        }
        let path = parts
            .uri
            .path_and_query()
            .map_or("/", |path| path.as_str())
            .to_string();

        let gone = |e: String| Refused(StatusCode::BAD_GATEWAY, e);
        let failed = |e: hyper::Error| gone(format!("{} did not answer: {e}", self.host));
        let mut sender = self.sender.lock().await;
        if !sender.ready().await {
            *sender = self.upstream.connect().await.map_err(gone)?.0;
        }
        let http2 = match &*sender {
            Sender::Http2(sender) => Some(sender.clone()),
            Sender::Http1(_) => None,
        };
        parts.headers.remove(header::HOST);
        let uri = if http2.is_some() {
            parts.version = Version::HTTP_2;
            if trailers {
                parts
                    .headers
                    .insert(header::TE, HeaderValue::from_static("trailers"));
            }
            Uri::builder()
                .scheme("https")
                .authority(self.authority.as_str())
                .path_and_query(path)
                .build()
                .map_err(|e| e.to_string())
        } else {
            parts.version = Version::HTTP_11;
            let host = HeaderValue::from_str(&self.authority)
                .map_err(|e| Refused(StatusCode::BAD_REQUEST, e.to_string()))?;
            parts.headers.insert(header::HOST, host);
            path.parse::<Uri>().map_err(|e| e.to_string())
        };
        parts.uri = uri.map_err(|e| Refused(StatusCode::BAD_REQUEST, e))?;
        let request = Request::from_parts(parts, body);
        let response = match http2 {
            Some(mut stream) => {
                // Other requests of the connection go on beside this one.
                drop(sender);
                stream.send_request(request).await.map_err(failed)?
            }
            None => match &mut *sender {
                Sender::Http1(sender) => sender.send_request(request).await.map_err(failed)?,
                Sender::Http2(sender) => sender.send_request(request).await.map_err(failed)?,
            },
        };

        let (mut parts, body) = response.into_parts();
        strip_hop_by_hop(&mut parts.headers);
        drop_repeated_secrets(&mut parts.headers, &served.values);
        if let Some(token) = &attested {
            drop_repeated_attestation(&mut parts.headers, token);
        }
        parts.version = Version::HTTP_11;
        Ok(Response::from_parts(parts, body.boxed()))
    }

    /// The rule that admits `request`, or why none does.
    fn admit(&self, request: &Request<Incoming>) -> Result<&ServedRule, Refused> {
        // The TLS connection named one host, and its secret is for that host
        // alone: a request may not name another behind the same address.
        if !names_only(request, &self.host) {
            (self.denied)(DenyReason::SniMismatch);
            return Err(Refused(
                StatusCode::MISDIRECTED_REQUEST,
                format!("it does not name {}, as its TLS connection did", self.host),
            ));
        }
        if request.method() == Method::CONNECT || request.headers().contains_key(header::UPGRADE) {
            (self.denied)(DenyReason::NotInPolicy);
            return Err(Refused(
                StatusCode::FORBIDDEN,
                format!(
                    "{} is a tls: terminate rule, which carries no protocol upgrade",
                    self.host
                ),
            ));
        }
        let (method, path) = (request.method().as_str(), request.uri().path());
        let served = self
            .rules
            .iter()
            .find(|served| served.rule.admits_request(method, path));
        match served {
            // TRACE answers with the request's own headers.
            Some(served)
                if (served.header.is_none() && self.attest.is_none())
                    || request.method() != Method::TRACE =>
            {
                Ok(served)
            }
            _ => {
                (self.denied)(DenyReason::NotInPolicy);
                Err(Refused(
                    StatusCode::FORBIDDEN,
                    format!("no rule for {} admits {method} {path}", self.host),
                ))
            }
        }
    }
}

/// Whether `request` names `host`, and nothing else, in its target and in
/// every `Host` header.
fn names_only(request: &Request<Incoming>, host: &str) -> bool {
    let mut named = false;
    let targets = request.uri().authority().map(|a| Some(a.as_str()));
    let hosts = request
        .headers()
        .get_all(header::HOST)
        .iter()
        .map(|value| value.to_str().ok());
    for authority in targets.into_iter().chain(hosts) {
        let matches = authority
            .and_then(|a| a.parse::<hyper::http::uri::Authority>().ok())
            .is_some_and(|a| a.host().trim_end_matches('.').eq_ignore_ascii_case(host));
        if !matches {
            return false;
        }
        named = true;
    }
    named
}

/// Remove the headers that belong to one hop, those `Connection` names among
/// them, and the proxy's own.
fn strip_hop_by_hop(headers: &mut HeaderMap) {
    let named: Vec<HeaderName> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| HeaderName::from_bytes(name.trim().as_bytes()).ok())
        .collect();
    for name in named {
        headers.remove(name);
    }
    for name in [
        header::CONNECTION,
        header::PROXY_AUTHENTICATE,
        header::PROXY_AUTHORIZATION,
        header::TE,
        header::TRANSFER_ENCODING,
        header::UPGRADE,
    ] {
        headers.remove(name);
    }
    headers.remove("keep-alive");
    headers.remove("proxy-connection");
}

/// Drop every response header that repeats `token`, the attestation sent.
fn drop_repeated_attestation(headers: &mut HeaderMap, token: &str) {
    let repeats: Vec<HeaderName> = headers
        .iter()
        .filter(|(_, value)| String::from_utf8_lossy(value.as_bytes()).contains(token))
        .map(|(name, _)| name.clone())
        .collect();
    for name in repeats {
        headers.remove(name);
    }
}

/// Drop every response header that repeats a value of `values`.
fn drop_repeated_secrets(headers: &mut HeaderMap, values: &HashMap<SecretRef, String>) {
    if values.is_empty() {
        return;
    }
    let repeats: Vec<HeaderName> = headers
        .iter()
        .filter(|(_, value)| {
            let text = String::from_utf8_lossy(value.as_bytes());
            scrub(&text, values) != text
        })
        .map(|(name, _)| name.clone())
        .collect();
    for name in repeats {
        headers.remove(name);
    }
}

// ─── Streams ────────────────────────────────────────────────────────────────

/// A stream whose first bytes were already read.
struct Replayed<S> {
    replay: Vec<u8>,
    at: usize,
    stream: S,
}

impl<S: AsyncRead + Unpin> AsyncRead for Replayed<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = &mut *self;
        if this.at < this.replay.len() {
            let n = buf.remaining().min(this.replay.len() - this.at);
            buf.put_slice(&this.replay[this.at..this.at + n]);
            this.at += n;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.stream).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Replayed<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

/// An upstream whose bytes are counted.
struct Counted {
    stream: Box<dyn Upstream>,
    counts: Arc<Counts>,
}

impl AsyncRead for Counted {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let polled = Pin::new(&mut self.stream).poll_read(cx, buf);
        let read = buf.filled().len() - before;
        self.counts
            .received
            .fetch_add(read as u64, Ordering::Relaxed);
        polled
    }
}

impl AsyncWrite for Counted {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let polled = Pin::new(&mut self.stream).poll_write(cx, buf);
        if let Poll::Ready(Ok(written)) = &polled {
            self.counts
                .sent
                .fetch_add(*written as u64, Ordering::Relaxed);
        }
        polled
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

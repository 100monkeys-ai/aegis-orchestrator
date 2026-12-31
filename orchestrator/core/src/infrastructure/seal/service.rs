// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The SEAL service envelope on AEGIS's own hops (AEGIS ADR-167 D2, its
//! Update of 2026-12-20 "D2 as built"): one service's call to another
//! carries an envelope signed by the caller's Ed25519 key, with the
//! service token the SEAL issuer bound to that key.
//!
//! - [`SealServiceLayer`]: the receiver's tower layer for a gRPC server. It
//!   reads `seal-envelope-bin`, hashes the request message's bytes exactly as
//!   they arrived, runs the shared verifier's seven checks and puts the
//!   [`VerifiedCaller`] in the request's extensions. A refusal answers
//!   `UNAUTHENTICATED` and names the failed check in the log only.
//! - [`SealClientLayer`]: the caller's tower layer for a tonic channel. It
//!   hashes the message bytes it sends and signs the envelope over them.
//! - [`ServiceAttest`]: `POST /v1/seal/service-attest` on the platform
//!   listener. A platform certificate's SAN names the service and, through
//!   `spec.platform.service_roles`, its role; the certificate's serial number
//!   is its instance. The request proves possession of the key the token
//!   binds.
//!
//! The verifier itself is `seal-protocol`'s (vendored under
//! `vendor/seal-protocol`): no receiver writes its own.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::extract::State;
use axum::response::IntoResponse;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use base64::Engine as _;
use bytes::{BufMut, Bytes, BytesMut};
use ed25519_dalek::SigningKey;
use http_body_util::{BodyExt as _, Full, Limited};
use jsonwebtoken::DecodingKey;
use seal_protocol::{
    ed25519_thumbprint, Audience, Confirmation, IssuerKeys, JwksCache, MemoryReplayStore, Refusal,
    Request, RoleTable, ServiceClaims, ServiceEnvelope, SignedRequest, Verifier, VerifierConfig,
    GRPC_METADATA_KEY, GRPC_METHOD, HTTP_HEADER, MAX_TOKEN_LIFETIME_SECONDS, SERVICE_ATTEST_PATH,
    SERVICE_TOKEN_TYP,
};
use serde::{Deserialize, Serialize};
use tonic::body::Body;
use tonic::codegen::http;
use tower::{Layer, Service};

pub use seal_protocol::VerifiedCaller;

use super::signature::SecurityTokenIssuer;
use crate::infrastructure::platform_tls::{platform_san, PlatformService};

/// The largest unary request body the layers read: tonic's own default
/// decoding limit.
pub const MAX_GRPC_BODY_BYTES: usize = 4 * 1024 * 1024;

/// The largest attestation request body.
pub const MAX_ATTEST_BODY_BYTES: usize = 16 * 1024;

/// The audience the orchestrator answers to.
pub const ORCHESTRATOR_AUDIENCE: &str = "orchestrator";

pub use crate::domain::node_config::default_service_roles;

/// The audiences a role may be issued a service token for. `worker`
/// addresses the orchestrator only.
pub fn permitted_audiences(role: &str) -> &'static [&'static str] {
    match role {
        "worker" => &[ORCHESTRATOR_AUDIENCE],
        _ => &[],
    }
}

/// Unix seconds now.
pub fn unix_now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Where the layers read the time.
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

type BoxError = Box<dyn std::error::Error + Send + Sync>;
type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// The orchestrator's role table: `worker` calls `ExecutionEvents` only.
pub fn orchestrator_role_table() -> RoleTable {
    RoleTable::aegis()
}

/// The orchestrator's own verifier: it is the issuer, so its keys are its
/// own JWKS.
pub fn orchestrator_verifier(issuer: &SecurityTokenIssuer) -> anyhow::Result<Verifier> {
    let jwks = serde_json::to_vec(&issuer.jwks())?;
    let keys = JwksCache::from_document(&jwks, unix_now())
        .map_err(|e| anyhow::anyhow!("the SEAL issuer's JWKS: {e}"))?;
    Ok(Verifier::new(
        VerifierConfig {
            issuer: issuer.issuer().to_string(),
            receiver: ORCHESTRATOR_AUDIENCE.to_string(),
            roles: orchestrator_role_table(),
        },
        Arc::new(keys),
        Arc::new(MemoryReplayStore::default()),
    ))
}

/// The message of a unary gRPC body: exactly one uncompressed
/// length-prefixed frame. The digest covers these bytes as sent, never a
/// re-encoding.
pub fn grpc_message(body: &[u8]) -> Result<&[u8], String> {
    let Some((header, message)) = body.split_first_chunk::<5>() else {
        return Err("the body is not a gRPC frame".to_string());
    };
    if header[0] != 0 {
        return Err("a compressed gRPC message is not taken".to_string());
    }
    let length = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if message.len() != length {
        return Err("the body is not exactly one gRPC frame".to_string());
    }
    Ok(message)
}

/// `message` as one uncompressed gRPC frame.
pub fn grpc_frame(message: &[u8]) -> Bytes {
    let mut frame = BytesMut::with_capacity(message.len() + 5);
    frame.put_u8(0);
    frame.put_u32(message.len() as u32);
    frame.put_slice(message);
    frame.freeze()
}

/// Read a `seal-envelope-bin` value: base64 of the envelope's JSON, padded
/// or not, as gRPC binary metadata allows.
pub fn envelope_from_metadata(value: &[u8]) -> Result<ServiceEnvelope, String> {
    let text = std::str::from_utf8(value).map_err(|_| "seal-envelope-bin is not base64")?;
    let json = STANDARD_NO_PAD
        .decode(text.trim_end_matches('='))
        .map_err(|_| "seal-envelope-bin is not base64")?;
    ServiceEnvelope::from_json(&json).map_err(|e| e.to_string())
}

/// Why the receiver's layer refused a call. For the log only.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ServiceRefusal {
    #[error("SEAL service envelope refused: {0}")]
    Envelope(String),
    #[error(transparent)]
    Check(#[from] Refusal),
}

/// The receiver's tower layer: see the module documentation.
#[derive(Clone)]
pub struct SealServiceLayer {
    verifier: Arc<Verifier>,
    clock: Clock,
}

impl SealServiceLayer {
    pub fn new(verifier: Arc<Verifier>) -> Self {
        Self {
            verifier,
            clock: Arc::new(unix_now),
        }
    }

    /// Read the time from `clock` instead of the system's.
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }
}

impl<S> Layer<S> for SealServiceLayer {
    type Service = SealService<S>;

    fn layer(&self, inner: S) -> SealService<S> {
        SealService {
            inner,
            verifier: self.verifier.clone(),
            clock: self.clock.clone(),
        }
    }
}

/// The service [`SealServiceLayer`] makes.
#[derive(Clone)]
pub struct SealService<S> {
    inner: S,
    verifier: Arc<Verifier>,
    clock: Clock,
}

/// Run the seven checks over `request`'s envelope; answer the request, its
/// body as received, with the [`VerifiedCaller`] in its extensions.
pub async fn admit(
    verifier: &Verifier,
    now: i64,
    request: http::Request<Body>,
) -> Result<http::Request<Body>, ServiceRefusal> {
    let (mut parts, body) = request.into_parts();
    let envelope = parts
        .headers
        .get(GRPC_METADATA_KEY)
        .ok_or_else(|| ServiceRefusal::Envelope(format!("the call carries no {GRPC_METADATA_KEY}")))
        .and_then(|value| {
            envelope_from_metadata(value.as_bytes()).map_err(ServiceRefusal::Envelope)
        })?;
    let bytes = Limited::new(body, MAX_GRPC_BODY_BYTES)
        .collect()
        .await
        .map_err(|e| ServiceRefusal::Envelope(format!("the body could not be read: {e}")))?
        .to_bytes();
    let message = grpc_message(&bytes).map_err(ServiceRefusal::Envelope)?;
    let caller = verifier.verify(
        &envelope,
        &Request {
            method: GRPC_METHOD,
            path_or_rpc: parts.uri.path(),
            body: message,
            tenant_id: None,
            execution_id: None,
        },
        now,
    )?;
    parts.extensions.insert(caller);
    Ok(http::Request::from_parts(
        parts,
        Body::new(Full::new(bytes)),
    ))
}

impl<S, ResBody> Service<http::Request<Body>> for SealService<S>
where
    S: Service<http::Request<Body>, Response = http::Response<ResBody>> + Clone + Send + 'static,
    S::Future: Send + 'static,
    ResBody: Default + Send + 'static,
{
    type Response = http::Response<ResBody>;
    type Error = S::Error;
    type Future = BoxFuture<Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: http::Request<Body>) -> Self::Future {
        let ready = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, ready);
        let verifier = self.verifier.clone();
        let now = (self.clock)();
        Box::pin(async move {
            let rpc = request.uri().path().to_string();
            match admit(&verifier, now, request).await {
                Ok(admitted) => inner.call(admitted).await,
                Err(refusal) => {
                    tracing::warn!(rpc, "{refusal}");
                    Ok(tonic::Status::unauthenticated("unauthenticated").into_http())
                }
            }
        })
    }
}

/// Where the caller's layer reads its current service token.
pub trait ServiceTokenSource: Send + Sync {
    fn service_token(&self) -> String;
}

impl<F: Fn() -> String + Send + Sync> ServiceTokenSource for F {
    fn service_token(&self) -> String {
        self()
    }
}

/// A run's security token a call is made for: put it in the request's
/// extensions and [`SealClientLayer`] signs it in as `act_token`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActToken(pub crate::domain::secrets::SensitiveString);

/// The caller's tower layer: see the module documentation.
#[derive(Clone)]
pub struct SealClientLayer {
    key: Arc<SigningKey>,
    token: Arc<dyn ServiceTokenSource>,
    clock: Clock,
}

impl SealClientLayer {
    pub fn new(key: Arc<SigningKey>, token: Arc<dyn ServiceTokenSource>) -> Self {
        Self {
            key,
            token,
            clock: Arc::new(unix_now),
        }
    }

    /// Read the time from `clock` instead of the system's.
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }
}

impl<S> Layer<S> for SealClientLayer {
    type Service = SealClient<S>;

    fn layer(&self, inner: S) -> SealClient<S> {
        SealClient {
            inner,
            layer: self.clone(),
        }
    }
}

/// The service [`SealClientLayer`] makes.
#[derive(Clone)]
pub struct SealClient<S> {
    inner: S,
    layer: SealClientLayer,
}

/// Sign `request`'s envelope over its message's bytes and put it in
/// `seal-envelope-bin`.
pub async fn sign_request(
    layer: &SealClientLayer,
    request: http::Request<Body>,
) -> Result<http::Request<Body>, BoxError> {
    let (mut parts, body) = request.into_parts();
    let bytes = Limited::new(body, MAX_GRPC_BODY_BYTES)
        .collect()
        .await?
        .to_bytes();
    let message = grpc_message(&bytes)?;
    let token = layer.token.service_token();
    let act = parts
        .extensions
        .get::<ActToken>()
        .map(|act| act.0.expose().to_string());
    let envelope = ServiceEnvelope::sign(
        &layer.key,
        SignedRequest {
            security_token: &token,
            act_token: act.as_deref(),
            method: GRPC_METHOD,
            path_or_rpc: parts.uri.path(),
            body: message,
        },
        (layer.clock)(),
    )?;
    parts.headers.insert(
        GRPC_METADATA_KEY,
        http::HeaderValue::from_str(&STANDARD_NO_PAD.encode(envelope.to_json()))?,
    );
    Ok(http::Request::from_parts(
        parts,
        Body::new(Full::new(bytes)),
    ))
}

impl<S, ResBody> Service<http::Request<Body>> for SealClient<S>
where
    S: Service<http::Request<Body>, Response = http::Response<ResBody>> + Clone + Send + 'static,
    S::Future: Send + 'static,
    S::Error: Into<BoxError>,
{
    type Response = http::Response<ResBody>;
    type Error = BoxError;
    type Future = BoxFuture<Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, request: http::Request<Body>) -> Self::Future {
        let ready = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, ready);
        let layer = self.layer.clone();
        Box::pin(async move {
            let signed = sign_request(&layer, request).await?;
            inner.call(signed).await.map_err(Into::into)
        })
    }
}

/// The body of `POST /v1/seal/service-attest`. Nothing in it widens the
/// caller's identity: the service and its instance come from its
/// certificate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceAttestRequest {
    /// The receivers the token is for; each must be permitted for the role.
    pub audiences: Vec<String>,
    /// A lifetime shorter than an hour, in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_seconds: Option<i64>,
}

/// The answer of `POST /v1/seal/service-attest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceAttestResponse {
    /// The service token, `typ` `seal-service+jwt`.
    pub service_token: crate::domain::secrets::SensitiveString,
    pub sub: String,
    pub role: String,
    pub aud: Vec<String>,
    pub jti: String,
    pub expires_at: i64,
}

/// Why an attestation was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AttestRefusal {
    /// 401: the caller is not a service this listener attests, or its proof
    /// of possession failed. The reason is logged and not answered.
    #[error("service attestation refused: {0}")]
    Unauthenticated(String),
    /// 403: an audience the role may not address, named.
    #[error("{0}")]
    Forbidden(String),
    /// 400: the body is not an attestation request.
    #[error("{0}")]
    BadRequest(String),
    /// 500: the token could not be signed.
    #[error("the service token could not be signed: {0}")]
    Internal(String),
}

impl IntoResponse for AttestRefusal {
    fn into_response(self) -> axum::response::Response {
        let (status, message) = match &self {
            AttestRefusal::Unauthenticated(_) => (
                http::StatusCode::UNAUTHORIZED,
                "unauthenticated".to_string(),
            ),
            AttestRefusal::Forbidden(m) => (http::StatusCode::FORBIDDEN, m.clone()),
            AttestRefusal::BadRequest(m) => (http::StatusCode::BAD_REQUEST, m.clone()),
            AttestRefusal::Internal(_) => (
                http::StatusCode::INTERNAL_SERVER_ERROR,
                "the service token could not be signed".to_string(),
            ),
        };
        (status, axum::Json(serde_json::json!({ "error": message }))).into_response()
    }
}

/// No keys: a proof of possession carries no token to verify.
struct NoKeys;

impl IssuerKeys for NoKeys {
    fn key(&self, _kid: &str) -> Option<DecodingKey> {
        None
    }
}

/// `POST /v1/seal/service-attest`: see the module documentation.
pub struct ServiceAttest {
    issuer: Arc<SecurityTokenIssuer>,
    /// Service name to role: `spec.platform.service_roles`.
    roles: BTreeMap<String, String>,
    possession: Verifier,
    clock: Clock,
}

/// The lowercase hex of `bytes`.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl ServiceAttest {
    pub fn new(issuer: Arc<SecurityTokenIssuer>, roles: BTreeMap<String, String>) -> Self {
        let possession = Verifier::new(
            VerifierConfig {
                issuer: issuer.issuer().to_string(),
                receiver: ORCHESTRATOR_AUDIENCE.to_string(),
                roles: RoleTable::new(),
            },
            Arc::new(NoKeys),
            Arc::new(MemoryReplayStore::default()),
        );
        Self {
            issuer,
            roles,
            possession,
            clock: Arc::new(unix_now),
        }
    }

    /// Read the time from `clock` instead of the system's.
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    /// Attest the caller presenting `peer_certificate` (DER) with the
    /// `Seal-Envelope` header `envelope` over `body`, received at `now`.
    pub async fn attest(
        &self,
        peer_certificate: Option<&[u8]>,
        envelope: Option<&str>,
        path_and_query: &str,
        body: &[u8],
        now: i64,
    ) -> Result<ServiceAttestResponse, AttestRefusal> {
        let der = peer_certificate.ok_or_else(|| {
            AttestRefusal::Unauthenticated("the caller presented no platform certificate".into())
        })?;
        let san = platform_san(der).ok_or_else(|| {
            AttestRefusal::Unauthenticated("the certificate names no platform SAN".into())
        })?;
        let service = PlatformService::from_san(&san)
            .ok_or_else(|| AttestRefusal::Unauthenticated(format!("SAN {san} is no service")))?;
        let role = self.roles.get(service.name()).ok_or_else(|| {
            AttestRefusal::Unauthenticated(format!("SAN {san} has no service role"))
        })?;
        let (_, parsed) = x509_parser::parse_x509_certificate(der)
            .map_err(|_| AttestRefusal::Unauthenticated("the certificate does not parse".into()))?;
        let instance = hex(parsed.tbs_certificate.raw_serial());

        let envelope = envelope
            .ok_or_else(|| AttestRefusal::Unauthenticated(format!("no {HTTP_HEADER} header")))
            .and_then(|value| {
                ServiceEnvelope::from_header(value)
                    .map_err(|e| AttestRefusal::Unauthenticated(e.to_string()))
            })?;
        let key = self
            .possession
            .verify_possession(
                &envelope,
                &Request {
                    method: "POST",
                    path_or_rpc: path_and_query,
                    body,
                    tenant_id: None,
                    execution_id: None,
                },
                now,
            )
            .map_err(|refusal| AttestRefusal::Unauthenticated(refusal.to_string()))?;

        let request: ServiceAttestRequest = serde_json::from_slice(body).map_err(|e| {
            AttestRefusal::BadRequest(format!("the body is not an attestation request: {e}"))
        })?;
        if request.audiences.is_empty() {
            return Err(AttestRefusal::BadRequest("no audience is requested".into()));
        }
        let permitted = permitted_audiences(role);
        if let Some(refused) = request
            .audiences
            .iter()
            .find(|audience| !permitted.contains(&audience.as_str()))
        {
            return Err(AttestRefusal::Forbidden(format!(
                "role {role} may not be issued a token for audience {refused}"
            )));
        }
        let ttl = request.ttl_seconds.unwrap_or(MAX_TOKEN_LIFETIME_SECONDS);
        if !(1..=MAX_TOKEN_LIFETIME_SECONDS).contains(&ttl) {
            return Err(AttestRefusal::BadRequest(format!(
                "ttl_seconds must be from 1 to {MAX_TOKEN_LIFETIME_SECONDS}"
            )));
        }

        let claims = ServiceClaims {
            iss: self.issuer.issuer().to_string(),
            sub: format!("svc:{}/{instance}", service.name()),
            aud: match request.audiences.as_slice() {
                [one] => Audience::One(one.clone()),
                many => Audience::Many(many.to_vec()),
            },
            role: role.clone(),
            cnf: Confirmation {
                jkt: ed25519_thumbprint(&key),
            },
            tid: None,
            iat: now,
            exp: now + ttl,
            jti: uuid::Uuid::new_v4().to_string(),
        };
        let token = self
            .issuer
            .sign_typed(SERVICE_TOKEN_TYP, &claims)
            .await
            .map_err(|e| AttestRefusal::Internal(e.to_string()))?;
        tracing::info!(
            sub = claims.sub,
            role = claims.role,
            aud = ?request.audiences,
            jti = claims.jti,
            "issued a SEAL service token"
        );
        Ok(ServiceAttestResponse {
            service_token: token.into(),
            sub: claims.sub,
            role: claims.role,
            aud: request.audiences,
            jti: claims.jti,
            expires_at: claims.exp,
        })
    }

    /// The route, for the platform listener.
    pub fn router(self: Arc<Self>) -> axum::Router {
        axum::Router::new()
            .route(SERVICE_ATTEST_PATH, axum::routing::post(handle_attest))
            .with_state(self)
    }
}

async fn handle_attest(
    State(attest): State<Arc<ServiceAttest>>,
    request: axum::extract::Request,
) -> Result<axum::Json<ServiceAttestResponse>, AttestRefusal> {
    let (parts, body) = request.into_parts();
    let certificates = parts
        .extensions
        .get::<tonic::transport::server::TlsConnectInfo<tonic::transport::server::TcpConnectInfo>>()
        .and_then(|info| info.peer_certs());
    let end_entity = certificates
        .as_ref()
        .and_then(|chain| chain.first())
        .map(|der| der.as_ref());
    let envelope = parts
        .headers
        .get(HTTP_HEADER)
        .and_then(|value| value.to_str().ok());
    let path = parts
        .uri
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or(SERVICE_ATTEST_PATH);
    let body = axum::body::to_bytes(body, MAX_ATTEST_BODY_BYTES)
        .await
        .map_err(|_| AttestRefusal::BadRequest("the body is too large".into()))?;
    attest
        .attest(end_entity, envelope, path, &body, (attest.clock)())
        .await
        .map(axum::Json)
        .inspect_err(|refusal| match refusal {
            AttestRefusal::Unauthenticated(_) | AttestRefusal::Internal(_) => {
                tracing::warn!("{refusal}")
            }
            _ => tracing::info!("service attestation refused: {refusal}"),
        })
}

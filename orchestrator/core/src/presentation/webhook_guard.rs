// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # WebhookHmacGuard — HMAC-SHA256 webhook verification (ADR-021)
//!
//! Verifies the `X-Aegis-Signature: sha256=<hex>` header on incoming webhook
//! requests. Uses constant-time comparison (`subtle` crate) to prevent timing
//! attacks.
//!
//! ## Usage
//!
//! Call [`WebhookHmacGuard::from_request`] with the raw [`axum::extract::Request`]
//! and a [`WebhookSecretProvider`] to obtain a verified guard:
//!
//! ```rust,no_run
//! use aegis_orchestrator_core::presentation::webhook_guard::{
//!     WebhookHmacGuard, WebhookSecretProvider,
//! };
//! use aegis_orchestrator_core::domain::tenant::TenantId;
//! use axum::extract::Request;
//! use std::sync::Arc;
//!
//! async fn my_handler(
//!     req: Request,
//!     provider: Arc<dyn WebhookSecretProvider>,
//!     candidate_tenants: Vec<TenantId>,
//! ) {
//!     match WebhookHmacGuard::from_request(req, provider.as_ref(), &candidate_tenants).await {
//!         Ok(guard) => { /* guard.source, guard.tenant_id, guard.body */ }
//!         Err(e) => { /* reject */ }
//!     }
//! }
//! ```
//!
//! ## Secret Resolution
//!
//! Secrets are resolved via [`WebhookSecretProvider`] keyed by
//! `(tenant_id, source_name)`. Audit 002 §4.2 closed the original
//! source-only-keyed lookup that allowed a single shared secret to
//! authenticate webhooks claiming any tenant. The provider is now
//! tenant-scoped and the caller MUST supply the candidate tenant before
//! HMAC verification — typically by enumerating
//! `WorkflowRegistry::find_routes_by_source` and trying each candidate
//! tenant's secret with constant-time comparison.
//!
//! ## Replays (aegis-architecture ITEM-14)
//!
//! A verified delivery is accepted once: [`WebhookHmacGuard::accept_once`]
//! records its HMAC per `(tenant, source)` for [`WEBHOOK_REPLAY_WINDOW`], and
//! the same signed body again inside it is refused 409 `replayed_delivery`.
//! A source may also turn on signed timestamps
//! ([`WebhookSecretProvider::requires_timestamp`]): it then signs
//! `"<ts>.<body>"` and sends `X-Aegis-Timestamp: <ts>`, and a missing
//! timestamp, or one more than [`WEBHOOK_TIMESTAMP_TOLERANCE_SECS`] from this
//! node's clock, is refused. A source that does not keeps signing the body.
//!
//! Phase 1: [`EnvWebhookSecretProvider`] reads
//! `AEGIS_WEBHOOK_SECRET_<TENANT>_<SOURCE>` environment variables.
//! Phase 2 will swap to OpenBao KV at path
//! `aegis-system/kv/webhooks/{tenant}/{source}/hmac_secret` (ADR-034).

use crate::domain::tenant::TenantId;
use crate::infrastructure::seal::nonce_store::{NonceOutcome, NonceStore};
use async_trait::async_trait;
use axum::{
    body::Bytes,
    extract::Request,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::time::Duration;
use subtle::ConstantTimeEq;
use tracing::{debug, warn};

type HmacSha256 = Hmac<Sha256>;

/// Maximum webhook body size accepted before HMAC verification (1 MiB).
///
/// Audit 002 §4.21 closed an unbounded `usize::MAX` body read that
/// allowed a pre-auth memory-DoS. Stripe and other major providers
/// document maximum payload sizes well below this cap; the few sources
/// that need higher caps must register their own per-source override.
pub const MAX_WEBHOOK_BODY_BYTES: usize = 1_048_576;

/// How long an accepted delivery's HMAC is remembered per `(tenant, source)`:
/// the same signed body again inside it is a replay, answered 409 and
/// starting nothing (aegis-architecture ITEM-14, security ruling of
/// 2026-12-22).
pub const WEBHOOK_REPLAY_WINDOW: Duration = Duration::from_secs(24 * 3600);

/// The most a signed `X-Aegis-Timestamp` may differ from this node's clock,
/// for a source that turned signed timestamps on (ITEM-14): five minutes,
/// Stripe's tolerance.
pub const WEBHOOK_TIMESTAMP_TOLERANCE_SECS: u64 = 300;

// ──────────────────────────────────────────────────────────────────────────────
// WebhookSecretProvider trait
// ──────────────────────────────────────────────────────────────────────────────

/// One secret of a source that verifies now, and its version: what a sender
/// may name as `;keyid=<version>` beside its signature.
#[derive(Clone)]
pub struct ActiveSecret {
    pub version: u32,
    pub secret: Vec<u8>,
}

/// Provides HMAC secrets for webhook sources, keyed by `(tenant_id, source_name)`.
///
/// Phase 1: [`EnvWebhookSecretProvider`] reads environment variables.
/// Phase 2: Replace with OpenBao KV-backed implementation (ADR-034).
#[async_trait]
pub trait WebhookSecretProvider: Send + Sync {
    /// The secrets of the given `(tenant, source)` pair that verify at
    /// `now_unix`, the current one first (ADR-068 D3).
    ///
    /// Empty when no secret is configured for that pair.
    async fn active_secrets(
        &self,
        tenant_id: &TenantId,
        source_name: &str,
        now_unix: i64,
    ) -> Vec<ActiveSecret>;

    /// Whether the `(tenant, source)` turned signed timestamps on (ITEM-14):
    /// its deliveries sign `"<ts>.<body>"` and carry `X-Aegis-Timestamp`.
    /// Off unless the source opts in, so a sender that signs the body alone
    /// keeps working.
    async fn requires_timestamp(&self, _tenant_id: &TenantId, _source_name: &str) -> bool {
        false
    }
}

/// Phase 1: reads `AEGIS_WEBHOOK_SECRET_{UPPER_TENANT}_{UPPER_SOURCE}`
/// environment variables.
///
/// `(tenant=u-abc123, source=my-webhook)` →
/// env var `AEGIS_WEBHOOK_SECRET_U_ABC123_MY_WEBHOOK`.
///
/// Tenant and source are both upper-cased and have `-` / `.` replaced
/// with `_`. Keying secrets by `(tenant, source)` is mandatory — see
/// Finding 4.2.
pub struct EnvWebhookSecretProvider;

fn env_token(s: &str) -> String {
    s.to_uppercase().replace(['-', '.'], "_")
}

#[async_trait]
impl WebhookSecretProvider for EnvWebhookSecretProvider {
    /// One secret, version 1.
    async fn active_secrets(
        &self,
        tenant_id: &TenantId,
        source_name: &str,
        _now_unix: i64,
    ) -> Vec<ActiveSecret> {
        let env_key = format!(
            "AEGIS_WEBHOOK_SECRET_{}_{}",
            env_token(tenant_id.as_str()),
            env_token(source_name)
        );
        std::env::var(&env_key)
            .map(|s| ActiveSecret {
                version: 1,
                secret: s.into_bytes(),
            })
            .into_iter()
            .collect()
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Error type
// ──────────────────────────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum WebhookAuthError {
    /// The `X-Aegis-Signature` header is absent.
    MissingSignature,
    /// The header value is malformed (not `sha256=<hex>`, with an optional
    /// `;keyid=<version>`).
    MalformedSignature,
    /// The hex-encoded signature is not valid hex.
    InvalidHex,
    /// No secret is configured for this source.
    SecretNotFound { source: String },
    /// The HMAC signatures do not match.
    InvalidSignature,
    /// Failed to read the request body.
    BodyReadError(String),
    /// The source signs timestamps and the delivery carries no
    /// `X-Aegis-Timestamp`.
    MissingTimestamp,
    /// The signed timestamp is not a Unix time within
    /// [`WEBHOOK_TIMESTAMP_TOLERANCE_SECS`] of this node's clock.
    StaleTimestamp,
    /// This signed body was already accepted for this `(tenant, source)`
    /// inside [`WEBHOOK_REPLAY_WINDOW`].
    ReplayedDelivery,
    /// The record of accepted deliveries could not decide.
    DeliveryStoreUnavailable,
}

impl WebhookAuthError {
    fn status_and_code(&self) -> (StatusCode, &'static str) {
        match self {
            WebhookAuthError::MissingSignature => (StatusCode::UNAUTHORIZED, "missing_signature"),
            WebhookAuthError::MalformedSignature => {
                (StatusCode::BAD_REQUEST, "malformed_signature")
            }
            WebhookAuthError::InvalidHex => (StatusCode::BAD_REQUEST, "invalid_hex"),
            WebhookAuthError::SecretNotFound { .. } => {
                (StatusCode::UNAUTHORIZED, "secret_not_found")
            }
            WebhookAuthError::InvalidSignature => (StatusCode::UNAUTHORIZED, "invalid_signature"),
            WebhookAuthError::BodyReadError(_) => (StatusCode::BAD_REQUEST, "body_read_error"),
            WebhookAuthError::MissingTimestamp => (StatusCode::UNAUTHORIZED, "missing_timestamp"),
            WebhookAuthError::StaleTimestamp => (StatusCode::UNAUTHORIZED, "stale_timestamp"),
            WebhookAuthError::ReplayedDelivery => (StatusCode::CONFLICT, "replayed_delivery"),
            WebhookAuthError::DeliveryStoreUnavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                "delivery_store_unavailable",
            ),
        }
    }
}

impl IntoResponse for WebhookAuthError {
    fn into_response(self) -> Response {
        let (status, code) = self.status_and_code();
        // A forged or misconfigured delivery leaves a trace; the body and
        // the signature are never logged.
        tracing::warn!(error = code, status = status.as_u16(), "webhook refused");
        let body = serde_json::json!({
            "error": code,
            "message": self.to_string(),
        });
        (status, axum::Json(body)).into_response()
    }
}

impl std::fmt::Display for WebhookAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WebhookAuthError::MissingSignature => write!(f, "X-Aegis-Signature header is required"),
            WebhookAuthError::MalformedSignature => {
                write!(
                    f,
                    "X-Aegis-Signature must be in the format 'sha256=<hex>', with an optional ';keyid=<version>'"
                )
            }
            WebhookAuthError::InvalidHex => {
                write!(f, "X-Aegis-Signature contains invalid hex encoding")
            }
            WebhookAuthError::SecretNotFound { source } => {
                write!(f, "No HMAC secret configured for source '{source}'")
            }
            WebhookAuthError::InvalidSignature => {
                write!(f, "Webhook signature verification failed")
            }
            WebhookAuthError::BodyReadError(e) => write!(f, "Failed to read request body: {e}"),
            WebhookAuthError::MissingTimestamp => {
                write!(f, "X-Aegis-Timestamp header is required for this source")
            }
            WebhookAuthError::StaleTimestamp => write!(
                f,
                "X-Aegis-Timestamp is outside the {WEBHOOK_TIMESTAMP_TOLERANCE_SECS}-second window"
            ),
            WebhookAuthError::ReplayedDelivery => {
                write!(f, "this delivery was already accepted")
            }
            WebhookAuthError::DeliveryStoreUnavailable => {
                write!(f, "the record of accepted deliveries is unavailable")
            }
        }
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// WebhookHmacGuard
// ──────────────────────────────────────────────────────────────────────────────

/// Verifies the HMAC-SHA256 signature of an incoming webhook request.
///
/// On success, contains:
/// - `source`: the URL path segment (e.g. `"github"`, `"stripe"`)
/// - `body`: the verified raw request body bytes
///
/// Call [`WebhookHmacGuard::from_request`] to perform verification. This type
/// is intentionally not an axum extractor — callers hold the `AppState` and
/// pass the provider directly, which avoids the orphan-rule conflict that arises
/// when trying to implement `FromRef<Arc<AppState>>` for a type defined in a
/// foreign crate.
pub struct WebhookHmacGuard {
    pub source: String,
    /// Tenant whose `(tenant, source)` secret successfully verified the
    /// HMAC. Audit 002 §4.1 / §4.2: webhooks are unauthenticated, so the
    /// owning tenant can only be determined from the registration whose
    /// secret matched. Caller-supplied tenant headers are NEVER trusted.
    pub tenant_id: TenantId,
    pub body: Bytes,
    /// The verified HMAC, hex: what a replay of this delivery is known by
    /// (ITEM-14). Unsigned headers play no part in it.
    pub digest: String,
    /// The version of the secret that verified the HMAC (ADR-068 D3).
    pub key_version: u32,
}

impl WebhookHmacGuard {
    /// Verify the HMAC-SHA256 signature of `req` against every candidate
    /// `(tenant, source)` secret and return the matching tenant.
    ///
    /// `candidate_tenants` MUST be the set of tenants that have
    /// registered the source name in `WorkflowRegistry`. The body is
    /// read once with a finite cap (`MAX_WEBHOOK_BODY_BYTES`) BEFORE any
    /// HMAC work, closing audit 002 §4.21.
    ///
    /// Each candidate tenant's secret is fetched and the request HMAC
    /// is constant-time compared against it. We iterate the entire list
    /// even after a match to keep timing flat (audit 002 §4.2 / §4.13).
    ///
    /// Returns [`WebhookAuthError::InvalidSignature`] when no candidate
    /// matches, or [`WebhookAuthError::SecretNotFound`] when the
    /// candidate set is empty.
    pub async fn from_request(
        req: Request,
        provider: &dyn WebhookSecretProvider,
        candidate_tenants: &[TenantId],
    ) -> Result<Self, WebhookAuthError> {
        let now_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        Self::from_request_at(req, provider, candidate_tenants, now_unix).await
    }

    /// [`Self::from_request`] with this node's clock at `now_unix`, against
    /// which a source's signed timestamp is checked (ITEM-14).
    pub async fn from_request_at(
        req: Request,
        provider: &dyn WebhookSecretProvider,
        candidate_tenants: &[TenantId],
        now_unix: i64,
    ) -> Result<Self, WebhookAuthError> {
        // ── Extract source from the URI path (last segment) ───────────────────
        // Path: /v1/webhooks/{source}  → last segment = source
        let source = req
            .uri()
            .path()
            .split('/')
            .rfind(|s| !s.is_empty())
            .unwrap_or("unknown")
            .to_string();

        // ── Extract the signature header ──────────────────────────────────────
        // GitHub signs with the same HMAC-SHA256 `sha256=<hex>` scheme in its
        // own header, X-Hub-Signature-256 (AEGIS ADR-157 D4), whatever the
        // source is named; every other sender uses X-Aegis-Signature. Either
        // is the HMAC of the body with the source's secret.
        let sig_header = req
            .headers()
            .get("X-Hub-Signature-256")
            .or_else(|| req.headers().get("X-Aegis-Signature"))
            .ok_or(WebhookAuthError::MissingSignature)?
            .to_str()
            .map_err(|_| WebhookAuthError::MalformedSignature)?
            .to_string();

        // ADR-068 D3: a sender may name the version of the secret it signed
        // with. It only narrows which secret is tried, so it needs no
        // signature of its own.
        let signed = sig_header
            .strip_prefix("sha256=")
            .ok_or(WebhookAuthError::MalformedSignature)?;
        let (hex_sig, named_version) = match signed.split_once(";keyid=") {
            Some((hex_sig, version)) => {
                let version = version
                    .parse::<u32>()
                    .map_err(|_| WebhookAuthError::MalformedSignature)?;
                (hex_sig, Some(version))
            }
            None => (signed, None),
        };

        let expected_bytes = hex::decode(hex_sig).map_err(|_| WebhookAuthError::InvalidHex)?;

        // ── The signed timestamp, read for a source that turned it on ─────
        let timestamp = req
            .headers()
            .get("X-Aegis-Timestamp")
            .and_then(|v| v.to_str().ok())
            .map(|v| v.trim().to_string());

        if candidate_tenants.is_empty() {
            warn!(
                source = %source,
                "No tenant has registered this webhook source; rejecting"
            );
            return Err(WebhookAuthError::SecretNotFound {
                source: source.clone(),
            });
        }

        // ── Read body bytes (bounded) ─────────────────────────────────────────
        let body_bytes = axum::body::to_bytes(req.into_body(), MAX_WEBHOOK_BODY_BYTES)
            .await
            .map_err(|e| WebhookAuthError::BodyReadError(e.to_string()))?;

        // ── Try every (tenant, source) secret with constant-time compare ─────
        let mut matched: Option<(TenantId, u32, Vec<u8>)> = None;
        // Why a source that signs timestamps could not verify, answered when
        // no candidate matched (ITEM-14).
        let mut timestamp_refusal: Option<WebhookAuthError> = None;
        for tenant in candidate_tenants {
            let secrets = provider.active_secrets(tenant, &source, now_unix).await;
            if secrets.is_empty() {
                continue;
            }

            let signed_ts = if provider.requires_timestamp(tenant, &source).await {
                // This source signs "<ts>.<body>": a missing, malformed or
                // old timestamp cannot verify.
                let Some(ts) = timestamp.as_deref() else {
                    timestamp_refusal.get_or_insert(WebhookAuthError::MissingTimestamp);
                    continue;
                };
                match ts.parse::<i64>() {
                    Ok(t) if now_unix.abs_diff(t) <= WEBHOOK_TIMESTAMP_TOLERANCE_SECS => {}
                    _ => {
                        timestamp_refusal.get_or_insert(WebhookAuthError::StaleTimestamp);
                        continue;
                    }
                }
                Some(ts)
            } else {
                None
            };

            for active in &secrets {
                if named_version.is_some_and(|named| named != active.version) {
                    continue;
                }
                let mut mac = HmacSha256::new_from_slice(&active.secret)
                    .expect("HMAC accepts any key length");
                if let Some(ts) = signed_ts {
                    mac.update(ts.as_bytes());
                    mac.update(b".");
                }
                mac.update(&body_bytes);
                let computed = mac.finalize().into_bytes();

                let ct_match = computed.ct_eq(expected_bytes.as_slice());
                if ct_match.unwrap_u8() == 1 && matched.is_none() {
                    let digest = computed.as_slice().to_vec();
                    matched = Some((tenant.clone(), active.version, digest));
                    // Do not break: keep iteration count flat for timing.
                }
            }
        }

        let (tenant_id, key_version, digest) = matched.ok_or_else(|| {
            warn!(
                source = %source,
                "Webhook HMAC signature verification failed for all candidate tenants"
            );
            timestamp_refusal.unwrap_or(WebhookAuthError::InvalidSignature)
        })?;

        debug!(
            source = %source,
            tenant_id = %tenant_id,
            key_version,
            body_len = body_bytes.len(),
            "Webhook HMAC verified"
        );

        Ok(WebhookHmacGuard {
            source,
            tenant_id,
            body: body_bytes,
            digest: hex::encode(digest),
            key_version,
        })
    }

    /// Accept this delivery once (aegis-architecture ITEM-14): its verified
    /// HMAC is recorded per `(tenant, source)` in `store`, which keeps it for
    /// [`WEBHOOK_REPLAY_WINDOW`]; the same signed body again inside it is
    /// [`WebhookAuthError::ReplayedDelivery`] (409). Unsigned headers such
    /// as X-GitHub-Delivery play no part, so stripping one makes no replay
    /// new. A store that cannot decide refuses the delivery.
    pub async fn accept_once(&self, store: &dyn NonceStore) -> Result<(), WebhookAuthError> {
        match store.record(&self.body_key()).await {
            Ok(NonceOutcome::Fresh) => Ok(()),
            Ok(NonceOutcome::Replay) => Err(WebhookAuthError::ReplayedDelivery),
            Err(e) => {
                warn!(error = %e, "could not record a webhook delivery; refusing it");
                Err(WebhookAuthError::DeliveryStoreUnavailable)
            }
        }
    }

    /// Release this delivery (ITEM-14): it passed [`Self::accept_once`] and
    /// was then not accepted, so its HMAC is forgotten and the sender's
    /// retry of the same signed body is taken as new rather than answered
    /// 409 for [`WEBHOOK_REPLAY_WINDOW`]. A store that cannot forget is
    /// logged and the delivery stays recorded: a retry may then be refused,
    /// but nothing is started twice.
    pub async fn release(&self, store: &dyn NonceStore) {
        if let Err(e) = store.forget(&self.body_key()).await {
            warn!(error = %e, "could not release a webhook delivery that was not accepted");
        }
    }

    /// What this delivery is recorded by: its verified HMAC per
    /// `(tenant, source)`.
    fn body_key(&self) -> String {
        format!(
            "webhook-body:{}:{}:{}",
            self.tenant_id.as_str(),
            self.source,
            self.digest
        )
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Helper: compute signature for outbound testing
// ──────────────────────────────────────────────────────────────────────────────

/// Compute the `sha256=<hex>` signature for a body + secret.
///
/// Useful in tests and for generating `X-Aegis-Signature` in client code.
pub fn compute_webhook_signature(body: &[u8], secret: &[u8]) -> String {
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts any key length");
    mac.update(body);
    let result = mac.finalize().into_bytes();
    format!("sha256={}", hex::encode(result))
}

/// Compute the `sha256=<hex>` signature of `"<ts>.<body>"`, as a source that
/// turned signed timestamps on sends it, with `X-Aegis-Timestamp: <ts>`.
pub fn compute_webhook_signature_at(ts: i64, body: &[u8], secret: &[u8]) -> String {
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts any key length");
    mac.update(ts.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

// ──────────────────────────────────────────────────────────────────────────────
// Tests
// ──────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {

    /// A refused webhook is logged with its code (the source and the
    /// body never), so a forged delivery leaves a trace.
    #[test]
    fn a_refused_webhook_is_logged_with_its_code() {
        use std::sync::{Arc, Mutex};
        #[derive(Clone, Default)]
        struct Buf(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buf = Buf::default();
        let writer = buf.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        let response = tracing::subscriber::with_default(subscriber, || {
            WebhookAuthError::MissingSignature.into_response()
        });
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let logged = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert!(logged.contains("WARN"), "{logged}");
        assert!(logged.contains("missing_signature"), "{logged}");
    }

    use super::*;

    #[test]
    fn compute_signature_is_deterministic() {
        let body = b"hello world";
        let secret = b"s3cr3t";
        let sig1 = compute_webhook_signature(body, secret);
        let sig2 = compute_webhook_signature(body, secret);
        assert_eq!(sig1, sig2);
        assert!(sig1.starts_with("sha256="));
    }

    #[test]
    fn compute_signature_different_secrets_differ() {
        let body = b"hello world";
        let sig1 = compute_webhook_signature(body, b"secret-a");
        let sig2 = compute_webhook_signature(body, b"secret-b");
        assert_ne!(sig1, sig2);
    }

    #[test]
    fn compute_signature_different_bodies_differ() {
        let secret = b"s3cr3t";
        let sig1 = compute_webhook_signature(b"body-1", secret);
        let sig2 = compute_webhook_signature(b"body-2", secret);
        assert_ne!(sig1, sig2);
    }

    fn ten(slug: &str) -> TenantId {
        TenantId::from_realm_slug(slug).unwrap()
    }

    /// The one secret the environment holds for `(tenant, source)`.
    async fn env_secret(
        provider: &EnvWebhookSecretProvider,
        tenant: &str,
        source: &str,
    ) -> Option<Vec<u8>> {
        let mut secrets = provider.active_secrets(&ten(tenant), source, 0).await;
        assert!(secrets.len() <= 1);
        secrets.pop().map(|active| active.secret)
    }

    #[tokio::test]
    async fn env_provider_returns_none_for_missing_var() {
        let provider = EnvWebhookSecretProvider;
        let result = env_secret(&provider, "u-nonexistent", "nonexistent-source-xyz").await;
        assert_eq!(result, None);
    }

    #[tokio::test]
    async fn env_provider_normalises_tenant_and_source() {
        std::env::set_var("AEGIS_WEBHOOK_SECRET_U_TENANT_X_MY_SOURCE", "test-secret");
        let provider = EnvWebhookSecretProvider;
        let result = env_secret(&provider, "u-tenant-x", "my-source").await;
        assert_eq!(result, Some(b"test-secret".to_vec()));
        std::env::remove_var("AEGIS_WEBHOOK_SECRET_U_TENANT_X_MY_SOURCE");
    }

    #[tokio::test]
    async fn env_provider_distinguishes_tenants_for_same_source() {
        // Audit 002 §4.2 regression: two tenants registering the same
        // source name MUST get distinct secrets. Pre-fix the lookup was
        // keyed only by source, so a single env var authenticated both.
        std::env::set_var("AEGIS_WEBHOOK_SECRET_U_TENANT_A_SHARED_SRC", "secret-a");
        std::env::set_var("AEGIS_WEBHOOK_SECRET_U_TENANT_B_SHARED_SRC", "secret-b");
        let provider = EnvWebhookSecretProvider;
        let a = env_secret(&provider, "u-tenant-a", "shared-src")
            .await
            .unwrap();
        let b = env_secret(&provider, "u-tenant-b", "shared-src")
            .await
            .unwrap();
        assert_eq!(a, b"secret-a".to_vec());
        assert_eq!(b, b"secret-b".to_vec());
        assert_ne!(a, b);
        std::env::remove_var("AEGIS_WEBHOOK_SECRET_U_TENANT_A_SHARED_SRC");
        std::env::remove_var("AEGIS_WEBHOOK_SECRET_U_TENANT_B_SHARED_SRC");
    }

    #[tokio::test]
    async fn from_request_rejects_missing_signature_header() {
        use axum::body::Body;
        use axum::http::Request;

        let provider = EnvWebhookSecretProvider;
        let req = Request::builder()
            .uri("/v1/webhooks/test-source")
            .body(Body::from(b"hello".as_slice()))
            .unwrap();

        let result = WebhookHmacGuard::from_request(req, &provider, &[ten("u-test")]).await;
        assert!(
            matches!(result, Err(WebhookAuthError::MissingSignature)),
            "expected MissingSignature, got {:?}",
            result.err()
        );
    }

    #[tokio::test]
    async fn from_request_rejects_invalid_signature() {
        use axum::body::Body;
        use axum::http::Request;

        std::env::set_var("AEGIS_WEBHOOK_SECRET_U_TEST_TEST_SOURCE", "correct-secret");

        let provider = EnvWebhookSecretProvider;
        let wrong_sig = compute_webhook_signature(b"hello", b"wrong-secret");

        let req = Request::builder()
            .uri("/v1/webhooks/test-source")
            .header("X-Aegis-Signature", wrong_sig)
            .body(Body::from(b"hello".as_slice()))
            .unwrap();

        let result = WebhookHmacGuard::from_request(req, &provider, &[ten("u-test")]).await;
        std::env::remove_var("AEGIS_WEBHOOK_SECRET_U_TEST_TEST_SOURCE");

        assert!(
            matches!(result, Err(WebhookAuthError::InvalidSignature)),
            "expected InvalidSignature, got {:?}",
            result.err()
        );
    }

    #[tokio::test]
    async fn from_request_accepts_valid_signature() {
        use axum::body::Body;
        use axum::http::Request;

        std::env::set_var("AEGIS_WEBHOOK_SECRET_U_GOOD_GOOD_SOURCE", "my-secret");

        let provider = EnvWebhookSecretProvider;
        let body = b"payload";
        let sig = compute_webhook_signature(body, b"my-secret");

        let req = Request::builder()
            .uri("/v1/webhooks/good-source")
            .header("X-Aegis-Signature", sig)
            .body(Body::from(body.as_slice()))
            .unwrap();

        let result = WebhookHmacGuard::from_request(req, &provider, &[ten("u-good")]).await;
        std::env::remove_var("AEGIS_WEBHOOK_SECRET_U_GOOD_GOOD_SOURCE");

        let guard = result.expect("expected Ok guard");
        assert_eq!(guard.source, "good-source");
        assert_eq!(guard.body.as_ref(), b"payload");
        assert_eq!(guard.tenant_id, ten("u-good"));
    }

    /// Audit 002 §4.2 regression: tenant-A's HMAC signature MUST NOT
    /// validate against tenant-B's `(tenant, source)` secret. Pre-fix
    /// the provider was keyed only by source, so a leaked tenant-A
    /// secret would also authenticate envelopes claiming tenant-B.
    #[tokio::test]
    async fn from_request_rejects_cross_tenant_signature() {
        use axum::body::Body;
        use axum::http::Request;

        std::env::set_var("AEGIS_WEBHOOK_SECRET_U_TENANT_A_X_SRC", "secret-a");
        std::env::set_var("AEGIS_WEBHOOK_SECRET_U_TENANT_B_X_SRC", "secret-b");

        let provider = EnvWebhookSecretProvider;
        let body = b"payload";
        // Signed with tenant-A's secret …
        let sig = compute_webhook_signature(body, b"secret-a");
        // … but the candidate set we feed to the guard is only tenant-B.
        let req = Request::builder()
            .uri("/v1/webhooks/x-src")
            .header("X-Aegis-Signature", sig)
            .body(Body::from(body.as_slice()))
            .unwrap();

        let result = WebhookHmacGuard::from_request(req, &provider, &[ten("u-tenant-b")]).await;
        std::env::remove_var("AEGIS_WEBHOOK_SECRET_U_TENANT_A_X_SRC");
        std::env::remove_var("AEGIS_WEBHOOK_SECRET_U_TENANT_B_X_SRC");

        assert!(
            matches!(result, Err(WebhookAuthError::InvalidSignature)),
            "tenant-A signature must NOT validate under tenant-B's secret, got {:?}",
            result.err()
        );
    }

    /// Audit 002 §4.2: the guard MUST reject when no tenant has
    /// registered the source — there is no fallback to a global secret.
    #[tokio::test]
    async fn from_request_rejects_when_no_candidate_tenants() {
        use axum::body::Body;
        use axum::http::Request;

        let provider = EnvWebhookSecretProvider;
        let body = b"payload";
        let sig = compute_webhook_signature(body, b"any");
        let req = Request::builder()
            .uri("/v1/webhooks/orphan")
            .header("X-Aegis-Signature", sig)
            .body(Body::from(body.as_slice()))
            .unwrap();

        let result = WebhookHmacGuard::from_request(req, &provider, &[]).await;
        assert!(
            matches!(result, Err(WebhookAuthError::SecretNotFound { .. })),
            "expected SecretNotFound for empty candidate set, got {:?}",
            result.err()
        );
    }

    /// Audit 002 §4.21 regression: a body exceeding
    /// `MAX_WEBHOOK_BODY_BYTES` MUST be rejected before HMAC work
    /// (no `usize::MAX` cap). Pre-fix the guard read the entire body
    /// into memory, enabling pre-auth memory DoS.
    #[tokio::test]
    async fn from_request_rejects_body_over_max_cap() {
        use axum::body::Body;
        use axum::http::Request;

        std::env::set_var("AEGIS_WEBHOOK_SECRET_U_LIMIT_LIMIT_SRC", "limit-secret");

        let provider = EnvWebhookSecretProvider;
        let oversized = vec![b'x'; MAX_WEBHOOK_BODY_BYTES + 1];
        // Sign correctly so we know it is the body cap (not the HMAC)
        // that rejects.
        let sig = compute_webhook_signature(&oversized, b"limit-secret");

        let req = Request::builder()
            .uri("/v1/webhooks/limit-src")
            .header("X-Aegis-Signature", sig)
            .body(Body::from(oversized))
            .unwrap();

        let result = WebhookHmacGuard::from_request(req, &provider, &[ten("u-limit")]).await;
        std::env::remove_var("AEGIS_WEBHOOK_SECRET_U_LIMIT_LIMIT_SRC");

        assert!(
            matches!(result, Err(WebhookAuthError::BodyReadError(_))),
            "expected BodyReadError once the cap is exceeded, got {:?}",
            result.err()
        );
    }

    /// AEGIS ADR-157 D4: GitHub signs in its own header, X-Hub-Signature-256,
    /// with the same scheme, for a source of any name; X-Aegis-Signature
    /// verifies too, and a delivery signed in neither is refused.
    #[tokio::test]
    async fn a_github_delivery_is_verified_from_x_hub_signature_256() {
        use axum::body::Body;
        use axum::http::Request;

        std::env::set_var("AEGIS_WEBHOOK_SECRET_U_GH_GITHUB", "gh-secret");
        let provider = EnvWebhookSecretProvider;
        let body = b"{\"ref\":\"refs/heads/main\"}";
        let sig = compute_webhook_signature(body, b"gh-secret");

        let github = Request::builder()
            .uri("/v1/webhooks/github")
            .header("X-Hub-Signature-256", sig.clone())
            .body(Body::from(body.as_slice()))
            .unwrap();
        let accepted = WebhookHmacGuard::from_request(github, &provider, &[ten("u-gh")]).await;

        let wrong_header = Request::builder()
            .uri("/v1/webhooks/github")
            .header("X-Aegis-Signature", sig)
            .body(Body::from(body.as_slice()))
            .unwrap();
        let also = WebhookHmacGuard::from_request(wrong_header, &provider, &[ten("u-gh")]).await;
        let unsigned = Request::builder()
            .uri("/v1/webhooks/github")
            .body(Body::from(body.as_slice()))
            .unwrap();
        let refused = WebhookHmacGuard::from_request(unsigned, &provider, &[ten("u-gh")]).await;
        std::env::remove_var("AEGIS_WEBHOOK_SECRET_U_GH_GITHUB");

        assert!(
            accepted.is_ok(),
            "GitHub's own header verifies: {:?}",
            accepted.err()
        );
        assert!(also.is_ok(), "X-Aegis-Signature verifies: {:?}", also.err());
        assert!(
            matches!(refused, Err(WebhookAuthError::MissingSignature)),
            "a delivery signed in neither header is refused"
        );
    }

    // ── aegis-architecture ITEM-14: replayed deliveries ──────────────────────

    /// A provider with one secret for every (tenant, source), and the
    /// source's signed-timestamp setting.
    struct OneSecret {
        secret: &'static [u8],
        signed_timestamp: bool,
    }

    #[async_trait]
    impl WebhookSecretProvider for OneSecret {
        async fn active_secrets(
            &self,
            _tenant_id: &TenantId,
            _source_name: &str,
            _now_unix: i64,
        ) -> Vec<ActiveSecret> {
            vec![ActiveSecret {
                version: 1,
                secret: self.secret.to_vec(),
            }]
        }
        async fn requires_timestamp(&self, _tenant_id: &TenantId, _source_name: &str) -> bool {
            self.signed_timestamp
        }
    }

    fn delivery(uri: &str, headers: &[(&str, String)], body: &[u8]) -> Request {
        let mut builder = axum::http::Request::builder().uri(uri);
        for (name, value) in headers {
            builder = builder.header(*name, value.as_str());
        }
        builder.body(axum::body::Body::from(body.to_vec())).unwrap()
    }

    /// ITEM-14 (ruling of 2026-12-22, part 1): the same signed body sent
    /// twice is accepted once; the second answers 409 `replayed_delivery`,
    /// before anything it would start.
    #[tokio::test]
    async fn the_same_signed_body_sent_twice_is_accepted_once_then_409() {
        use crate::infrastructure::seal::nonce_store::InMemoryNonceStore;
        let provider = OneSecret {
            secret: b"replay-secret",
            signed_timestamp: false,
        };
        let store = InMemoryNonceStore::with_ttl(WEBHOOK_REPLAY_WINDOW);
        let body = b"{\"event\":\"deploy\"}";
        let sig = compute_webhook_signature(body, b"replay-secret");
        let mut answers = Vec::new();
        for _ in 0..2 {
            let req = delivery(
                "/v1/webhooks/ci",
                &[("X-Aegis-Signature", sig.clone())],
                body,
            );
            let guard = WebhookHmacGuard::from_request(req, &provider, &[ten("u-replay")])
                .await
                .expect("the signature verifies both times");
            answers.push(guard.accept_once(&store).await);
        }
        assert!(
            answers[0].is_ok(),
            "the first delivery is accepted: {:?}",
            answers[0]
        );
        let refused = answers.remove(1).expect_err("the second is a replay");
        assert!(
            matches!(refused, WebhookAuthError::ReplayedDelivery),
            "{refused:?}"
        );
        assert_eq!(refused.into_response().status(), StatusCode::CONFLICT);
        assert_eq!(WEBHOOK_REPLAY_WINDOW.as_secs(), 24 * 3600);
    }

    /// ITEM-14 (s05's note of 2026-12-22): a delivery that passed the check
    /// and was then not accepted is released, so the sender's retry of the
    /// same signed body is accepted, not answered 409 for 24 hours; once
    /// accepted, the same body is a replay again.
    #[tokio::test]
    async fn a_released_delivery_is_accepted_on_retry() {
        use crate::infrastructure::seal::nonce_store::InMemoryNonceStore;
        let provider = OneSecret {
            secret: b"retry-secret",
            signed_timestamp: false,
        };
        let store = InMemoryNonceStore::with_ttl(WEBHOOK_REPLAY_WINDOW);
        let body = b"{\"event\":\"retry\"}";
        let sig = compute_webhook_signature(body, b"retry-secret");
        let mut guards = Vec::new();
        for _ in 0..2 {
            let req = delivery(
                "/v1/webhooks/ci",
                &[("X-Aegis-Signature", sig.clone())],
                body,
            );
            guards.push(
                WebhookHmacGuard::from_request(req, &provider, &[ten("u-retry")])
                    .await
                    .expect("the signature verifies both times"),
            );
        }
        let (first, retry) = (&guards[0], &guards[1]);
        first
            .accept_once(&store)
            .await
            .expect("the first delivery passes the check");
        // A later step failed: the delivery was not accepted.
        first.release(&store).await;
        assert!(
            retry.accept_once(&store).await.is_ok(),
            "the retry of a released delivery is accepted"
        );
        assert!(
            matches!(
                retry.accept_once(&store).await,
                Err(WebhookAuthError::ReplayedDelivery)
            ),
            "once accepted, the same body is a replay again"
        );
    }

    /// ITEM-14: X-GitHub-Delivery is unsigned, so stripping it from a
    /// captured GitHub delivery must not make the replay new.
    #[tokio::test]
    async fn a_github_delivery_replayed_without_its_delivery_id_is_refused() {
        use crate::infrastructure::seal::nonce_store::InMemoryNonceStore;
        let provider = OneSecret {
            secret: b"gh-replay",
            signed_timestamp: false,
        };
        let store = InMemoryNonceStore::with_ttl(WEBHOOK_REPLAY_WINDOW);
        let body = b"{\"ref\":\"refs/heads/main\"}";
        let sig = compute_webhook_signature(body, b"gh-replay");
        let first = delivery(
            "/v1/webhooks/github",
            &[
                ("X-Hub-Signature-256", sig.clone()),
                (
                    "X-GitHub-Delivery",
                    "72d3162e-cc78-11e3-81ab-4c9367dc0958".into(),
                ),
            ],
            body,
        );
        let stripped = delivery("/v1/webhooks/github", &[("X-Hub-Signature-256", sig)], body);
        let first = WebhookHmacGuard::from_request(first, &provider, &[ten("u-gh-replay")])
            .await
            .unwrap();
        let stripped = WebhookHmacGuard::from_request(stripped, &provider, &[ten("u-gh-replay")])
            .await
            .unwrap();
        assert!(first.accept_once(&store).await.is_ok());
        assert!(matches!(
            stripped.accept_once(&store).await,
            Err(WebhookAuthError::ReplayedDelivery)
        ));
    }

    /// ITEM-14: the record is per (tenant, source): the same body to
    /// another source is not a replay.
    #[tokio::test]
    async fn the_same_body_to_another_source_is_not_a_replay() {
        use crate::infrastructure::seal::nonce_store::InMemoryNonceStore;
        let provider = OneSecret {
            secret: b"two-sources",
            signed_timestamp: false,
        };
        let store = InMemoryNonceStore::with_ttl(WEBHOOK_REPLAY_WINDOW);
        let body = b"{}";
        let sig = compute_webhook_signature(body, b"two-sources");
        for uri in ["/v1/webhooks/one", "/v1/webhooks/two"] {
            let req = delivery(uri, &[("X-Aegis-Signature", sig.clone())], body);
            let guard = WebhookHmacGuard::from_request(req, &provider, &[ten("u-two")])
                .await
                .unwrap();
            assert!(guard.accept_once(&store).await.is_ok(), "{uri}");
        }
    }

    /// ITEM-14 (ruling, part 2): a source that turned signed timestamps on
    /// verifies HMAC over "<ts>.<body>" with X-Aegis-Timestamp inside five
    /// minutes; a missing or old timestamp, or a body-only signature, is
    /// refused.
    #[tokio::test]
    async fn a_source_with_signed_timestamps_refuses_missing_old_and_unbound_ones() {
        let provider = OneSecret {
            secret: b"ts-secret",
            signed_timestamp: true,
        };
        let now = 1_766_400_000_i64;
        let body = b"{\"n\":1}";
        let at = |ts: i64| compute_webhook_signature_at(ts, body, b"ts-secret");

        let fresh = delivery(
            "/v1/webhooks/ts",
            &[
                ("X-Aegis-Signature", at(now - 10)),
                ("X-Aegis-Timestamp", (now - 10).to_string()),
            ],
            body,
        );
        let missing = delivery("/v1/webhooks/ts", &[("X-Aegis-Signature", at(now))], body);
        let old = delivery(
            "/v1/webhooks/ts",
            &[
                ("X-Aegis-Signature", at(now - 301)),
                ("X-Aegis-Timestamp", (now - 301).to_string()),
            ],
            body,
        );
        let unbound = delivery(
            "/v1/webhooks/ts",
            &[
                (
                    "X-Aegis-Signature",
                    compute_webhook_signature(body, b"ts-secret"),
                ),
                ("X-Aegis-Timestamp", now.to_string()),
            ],
            body,
        );
        let tenants = [ten("u-ts")];
        let fresh = WebhookHmacGuard::from_request_at(fresh, &provider, &tenants, now).await;
        let missing = WebhookHmacGuard::from_request_at(missing, &provider, &tenants, now).await;
        let old = WebhookHmacGuard::from_request_at(old, &provider, &tenants, now).await;
        let unbound = WebhookHmacGuard::from_request_at(unbound, &provider, &tenants, now).await;

        assert!(
            fresh.is_ok(),
            "a fresh signed timestamp verifies: {:?}",
            fresh.err()
        );
        assert!(
            matches!(missing, Err(WebhookAuthError::MissingTimestamp)),
            "{:?}",
            missing.err()
        );
        assert!(
            matches!(old, Err(WebhookAuthError::StaleTimestamp)),
            "{:?}",
            old.err()
        );
        assert!(
            matches!(unbound, Err(WebhookAuthError::InvalidSignature)),
            "{:?}",
            unbound.err()
        );
        assert_eq!(
            WebhookAuthError::StaleTimestamp.into_response().status(),
            StatusCode::UNAUTHORIZED
        );
    }

    /// ADR-068 D3: `;keyid=` names a version by its number, and anything
    /// else after the signature is refused. A provider with one secret has
    /// version 1.
    #[tokio::test]
    async fn a_signature_may_name_its_key_version_and_nothing_else() {
        let provider = OneSecret {
            secret: b"versioned",
            signed_timestamp: false,
        };
        let body = b"payload";
        let sig = compute_webhook_signature(body, b"versioned");
        let sent = |tail: &str| {
            delivery(
                "/v1/webhooks/ci",
                &[("X-Aegis-Signature", format!("{sig}{tail}"))],
                body,
            )
        };
        let tenants = [ten("u-versions")];

        let named = WebhookHmacGuard::from_request(sent(";keyid=1"), &provider, &tenants).await;
        assert_eq!(named.expect("version 1 verifies").key_version, 1);
        let other = WebhookHmacGuard::from_request(sent(";keyid=2"), &provider, &tenants).await;
        assert!(matches!(other, Err(WebhookAuthError::InvalidSignature)));
        for tail in [";keyid=", ";keyid=one", ";keyid=-1", ";keyid=1;x=2"] {
            let refused = WebhookHmacGuard::from_request(sent(tail), &provider, &tenants).await;
            assert!(
                matches!(refused, Err(WebhookAuthError::MalformedSignature)),
                "{tail}: {:?}",
                refused.err()
            );
        }
    }

    /// ITEM-14: a source that did not opt in keeps working as before, with
    /// or without a timestamp header.
    #[tokio::test]
    async fn a_source_without_signed_timestamps_still_verifies_the_body_alone() {
        let provider = OneSecret {
            secret: b"plain",
            signed_timestamp: false,
        };
        let body = b"payload";
        let req = delivery(
            "/v1/webhooks/plain",
            &[
                (
                    "X-Aegis-Signature",
                    compute_webhook_signature(body, b"plain"),
                ),
                ("X-Aegis-Timestamp", "1".to_string()),
            ],
            body,
        );
        let guard = WebhookHmacGuard::from_request(req, &provider, &[ten("u-plain")]).await;
        assert!(guard.is_ok(), "{:?}", guard.err());
    }
}

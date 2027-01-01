// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: MIT
//! The receiver's seven checks (RFC Appendix G.4).
//!
//! A refusal names the check that failed. A receiver logs it and answers
//! only "unauthenticated": the failed check is never in the answer.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use ed25519_dalek::{Signature, VerifyingKey};
use jsonwebtoken::{decode, decode_header, Algorithm, Validation};
use sha2::{Digest as _, Sha256};

use crate::envelope::{hex, payload_digest, ServiceEnvelope, PROTOCOL};
use crate::jwks::IssuerKeys;
use crate::token::{ed25519_thumbprint, ActClaims, ServiceClaims, SERVICE_TOKEN_TYP};
use crate::{MAX_SKEW_SECONDS, MAX_TOKEN_LIFETIME_SECONDS, SERVICE_ATTEST_PATH};

/// The seven checks, in the order they run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Check {
    /// 1. The token's signature against the issuer's key named by its `kid`.
    TokenSignature = 1,
    /// 2. `iss`, `aud` naming the receiver, and `exp`.
    TokenClaims = 2,
    /// 3. The envelope's signature, by the key whose thumbprint is `cnf.jkt`.
    EnvelopeSignature = 3,
    /// 4. The timestamp within 30 s, and the envelope unseen.
    Freshness = 4,
    /// 5. `method`, `path_or_rpc` and `payload_digest` are the request's.
    Binding = 5,
    /// 6. `role` permitted for the route.
    Role = 6,
    /// 7. The act token, when present.
    ActToken = 7,
}

impl Check {
    pub fn number(self) -> u8 {
        self as u8
    }

    pub fn name(self) -> &'static str {
        match self {
            Check::TokenSignature => "token_signature",
            Check::TokenClaims => "token_claims",
            Check::EnvelopeSignature => "envelope_signature",
            Check::Freshness => "freshness",
            Check::Binding => "binding",
            Check::Role => "role",
            Check::ActToken => "act_token",
        }
    }

    /// The check of a vector's `check` name.
    pub fn from_name(name: &str) -> Option<Self> {
        [
            Check::TokenSignature,
            Check::TokenClaims,
            Check::EnvelopeSignature,
            Check::Freshness,
            Check::Binding,
            Check::Role,
            Check::ActToken,
        ]
        .into_iter()
        .find(|c| c.name() == name)
    }
}

/// A refused envelope: the check that failed and why. For the log only.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("SEAL service envelope refused at check {} ({}): {reason}", check.number(), check.name())]
pub struct Refusal {
    pub check: Check,
    pub reason: String,
}

fn refuse<T>(check: Check, reason: impl Into<String>) -> Result<T, Refusal> {
    Err(Refusal {
        check,
        reason: reason.into(),
    })
}

/// The request as the receiver actually received it.
#[derive(Debug, Clone, Copy)]
pub struct Request<'a> {
    pub method: &'a str,
    pub path_or_rpc: &'a str,
    /// The body's bytes as received.
    pub body: &'a [u8],
    /// A tenant the request names in a plain field, if any.
    pub tenant_id: Option<&'a str>,
    /// An execution the request names in a plain field, if any.
    pub execution_id: Option<&'a str>,
}

/// Which role may call which routes (check 6), and which roles may present
/// an act token (check 7). Routes are matched by prefix.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoleTable {
    routes: HashMap<String, Vec<String>>,
    act_roles: HashSet<String>,
}

/// The gRPC path prefix of `ExecutionEvents`, the only service `worker` may call.
pub const EXECUTION_EVENTS_PREFIX: &str = "/aegis.execution_events.v1.ExecutionEvents/";

impl RoleTable {
    pub fn new() -> Self {
        Self::default()
    }

    /// Let `role` call every route starting with `prefix`.
    pub fn allow(mut self, role: &str, prefix: &str) -> Self {
        self.routes
            .entry(role.to_string())
            .or_default()
            .push(prefix.to_string());
        self
    }

    /// Let `role` present a run's act token.
    pub fn allow_act(mut self, role: &str) -> Self {
        self.act_roles.insert(role.to_string());
        self
    }

    /// The AEGIS table: `worker` calls
    /// `ExecutionEvents` only and never acts for a run; `orchestrator` and
    /// `gateway` may present act tokens. A receiver adds its own routes.
    pub fn aegis() -> Self {
        Self::new()
            .allow("worker", EXECUTION_EVENTS_PREFIX)
            .allow_act("orchestrator")
            .allow_act("gateway")
    }

    pub fn permits(&self, role: &str, path_or_rpc: &str) -> bool {
        self.routes
            .get(role)
            .is_some_and(|prefixes| prefixes.iter().any(|p| path_or_rpc.starts_with(p)))
    }

    pub fn may_act(&self, role: &str) -> bool {
        self.act_roles.contains(role)
    }
}

/// Remembers which envelopes have been seen (check 4).
pub trait ReplayStore: Send + Sync {
    /// Record `key` until `expires_at`; answer false when it was already
    /// recorded and has not expired. A key has expired once `now >=
    /// expires_at`.
    fn first_use(&self, key: &str, now: i64, expires_at: i64) -> bool;
}

/// A [`ReplayStore`] in this process's memory: enough for a receiver whose
/// callers reach one process per connection. Expired keys are dropped as
/// new ones arrive.
#[derive(Default)]
pub struct MemoryReplayStore {
    seen: Mutex<HashMap<String, i64>>,
}

impl ReplayStore for MemoryReplayStore {
    fn first_use(&self, key: &str, now: i64, expires_at: i64) -> bool {
        let mut seen = self.seen.lock().expect("the replay store lock");
        seen.retain(|_, until| *until > now);
        if seen.contains_key(key) {
            return false;
        }
        seen.insert(key.to_string(), expires_at);
        true
    }
}

/// What a receiver is: the issuer it trusts, its own name in `aud`, and
/// its role table.
#[derive(Debug, Clone)]
pub struct VerifierConfig {
    /// The issuer's origin, compared exactly with `iss`.
    pub issuer: String,
    /// This receiver's name in `aud`: `orchestrator`, `gateway`, ...
    pub receiver: String,
    pub roles: RoleTable,
}

/// Whether an expired act token is still within its grace for a finished
/// run. The receiver knows which runs finished; the library does not.
pub type ActGrace = dyn Fn(&ActClaims, i64) -> bool + Send + Sync;

/// A caller the seven checks admitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedCaller {
    pub claims: ServiceClaims,
    /// The run the call is made for, from its act token.
    pub act: Option<ActClaims>,
    /// SHA-256 of the canonical message, lowercase hex: the envelope's
    /// identity in a log or an event.
    pub envelope_digest: String,
}

/// The shared verifier. Every receiver builds one and runs every call's
/// envelope through [`Verifier::verify`].
pub struct Verifier {
    config: VerifierConfig,
    keys: Arc<dyn IssuerKeys>,
    replay: Arc<dyn ReplayStore>,
    act_grace: Option<Arc<ActGrace>>,
}

fn token_validation() -> Validation {
    let mut validation = Validation::new(Algorithm::RS256);
    // Checks 1 and 2 are told apart: this decode checks the signature
    // only, and the claims are checked after it.
    validation.validate_exp = false;
    validation.validate_nbf = false;
    validation.validate_aud = false;
    validation.required_spec_claims = HashSet::new();
    validation.leeway = 0;
    validation
}

impl Verifier {
    pub fn new(
        config: VerifierConfig,
        keys: Arc<dyn IssuerKeys>,
        replay: Arc<dyn ReplayStore>,
    ) -> Self {
        Self {
            config,
            keys,
            replay,
            act_grace: None,
        }
    }

    /// Accept an expired act token when `grace` says its run is within its
    /// grace (a finished run's late report).
    pub fn with_act_grace(mut self, grace: Arc<ActGrace>) -> Self {
        self.act_grace = Some(grace);
        self
    }

    pub fn config(&self) -> &VerifierConfig {
        &self.config
    }

    /// Run the seven checks over `envelope` for `request`, received at `now`
    /// (Unix seconds).
    pub fn verify(
        &self,
        envelope: &ServiceEnvelope,
        request: &Request<'_>,
        now: i64,
    ) -> Result<VerifiedCaller, Refusal> {
        let claims = self.check_token(&envelope.security_token)?;
        self.check_claims(&claims, now)?;
        let message = check_envelope_signature(envelope, Some(&claims.cnf.jkt))?;
        let digest = hex(&Sha256::digest(&message));
        self.check_freshness(envelope, &claims.jti, &digest, now)?;
        check_binding(envelope, request)?;
        if !self
            .config
            .roles
            .permits(&claims.role, &envelope.path_or_rpc)
        {
            return refuse(
                Check::Role,
                format!("role {} may not call {}", claims.role, envelope.path_or_rpc),
            );
        }
        let act = match &envelope.act_token {
            None => None,
            Some(act) => Some(self.check_act(&claims, act, request, now)?),
        };
        Ok(VerifiedCaller {
            claims,
            act,
            envelope_digest: digest,
        })
    }

    /// The attestation's proof of possession, on [`SERVICE_ATTEST_PATH`]
    /// only: an envelope with an empty `security_token` and no act token,
    /// signed by the key it carries, fresh, unseen and bound to the
    /// request. Answers the key. No other route takes an empty token.
    pub fn verify_possession(
        &self,
        envelope: &ServiceEnvelope,
        request: &Request<'_>,
        now: i64,
    ) -> Result<[u8; 32], Refusal> {
        if request.path_or_rpc != SERVICE_ATTEST_PATH {
            return refuse(
                Check::TokenSignature,
                format!(
                    "an envelope with no token is taken only on {SERVICE_ATTEST_PATH}, not {}",
                    request.path_or_rpc
                ),
            );
        }
        if !envelope.security_token.is_empty() || envelope.act_token.is_some() {
            return refuse(
                Check::TokenSignature,
                "a proof of possession carries no token and no act token",
            );
        }
        let message = check_envelope_signature(envelope, None)?;
        let digest = hex(&Sha256::digest(&message));
        self.check_freshness(envelope, "attest", &digest, now)?;
        check_binding(envelope, request)?;
        public_key(envelope)
    }

    /// Check 1: the token is a service token signed by the issuer's key
    /// named by its `kid`. Answers its claims, unchecked.
    fn check_token(&self, token: &str) -> Result<ServiceClaims, Refusal> {
        if token.is_empty() {
            return refuse(Check::TokenSignature, "the envelope carries no token");
        }
        let header = decode_header(token)
            .or_else(|e| refuse(Check::TokenSignature, format!("not a JWT: {e}")))?;
        if header.alg != Algorithm::RS256 {
            return refuse(
                Check::TokenSignature,
                format!("alg {:?}, not RS256", header.alg),
            );
        }
        if header.typ.as_deref() != Some(SERVICE_TOKEN_TYP) {
            return refuse(
                Check::TokenSignature,
                format!("typ {:?}, not {SERVICE_TOKEN_TYP}", header.typ),
            );
        }
        let kid = header.kid.ok_or_else(|| Refusal {
            check: Check::TokenSignature,
            reason: "the token names no kid".into(),
        })?;
        let key = self.keys.key(&kid).ok_or_else(|| Refusal {
            check: Check::TokenSignature,
            reason: format!("the issuer publishes no key {kid}"),
        })?;
        let data = decode::<serde_json::Value>(token, &key, &token_validation())
            .or_else(|e| refuse(Check::TokenSignature, format!("signature: {e}")))?;
        serde_json::from_value(data.claims)
            .or_else(|e| refuse(Check::TokenClaims, format!("claims: {e}")))
    }

    /// Check 2.
    fn check_claims(&self, claims: &ServiceClaims, now: i64) -> Result<(), Refusal> {
        if claims.iss != self.config.issuer {
            return refuse(
                Check::TokenClaims,
                format!("iss {}, not {}", claims.iss, self.config.issuer),
            );
        }
        if !claims.aud.names(&self.config.receiver) {
            return refuse(
                Check::TokenClaims,
                format!(
                    "aud {:?} does not name {}",
                    claims.aud.to_vec(),
                    self.config.receiver
                ),
            );
        }
        if claims.exp <= now {
            return refuse(Check::TokenClaims, format!("expired at {}", claims.exp));
        }
        if claims.iat > now + MAX_SKEW_SECONDS {
            return refuse(
                Check::TokenClaims,
                format!("issued in the future, {}", claims.iat),
            );
        }
        if claims.exp - claims.iat > MAX_TOKEN_LIFETIME_SECONDS {
            return refuse(
                Check::TokenClaims,
                format!(
                    "lives {} s, over {MAX_TOKEN_LIFETIME_SECONDS}",
                    claims.exp - claims.iat
                ),
            );
        }
        Ok(())
    }

    /// Check 4.
    fn check_freshness(
        &self,
        envelope: &ServiceEnvelope,
        jti: &str,
        digest: &str,
        now: i64,
    ) -> Result<(), Refusal> {
        if (now - envelope.timestamp).abs() > MAX_SKEW_SECONDS {
            return refuse(
                Check::Freshness,
                format!(
                    "timestamp {} is not within {MAX_SKEW_SECONDS} s of {now}",
                    envelope.timestamp
                ),
            );
        }
        let key = format!("{jti}:{digest}");
        // Remembered while freshness still admits the envelope, through
        // `now == timestamp + MAX_SKEW_SECONDS`: a store drops a key at
        // `expires_at`, so the record ends one second after that.
        if !self
            .replay
            .first_use(&key, now, envelope.timestamp + MAX_SKEW_SECONDS + 1)
        {
            return refuse(Check::Freshness, "the envelope was already used");
        }
        Ok(())
    }

    /// Check 7.
    fn check_act(
        &self,
        claims: &ServiceClaims,
        act_token: &str,
        request: &Request<'_>,
        now: i64,
    ) -> Result<ActClaims, Refusal> {
        if !self.config.roles.may_act(&claims.role) {
            return refuse(
                Check::ActToken,
                format!("role {} may not act for a run", claims.role),
            );
        }
        let header = decode_header(act_token)
            .or_else(|e| refuse(Check::ActToken, format!("not a JWT: {e}")))?;
        if header.alg != Algorithm::RS256 {
            return refuse(Check::ActToken, format!("alg {:?}, not RS256", header.alg));
        }
        // A run's security token is a plain JWT; a token of any other typ
        // (a service token, a mint attestation) is not one.
        if !matches!(header.typ.as_deref(), None | Some("JWT")) {
            return refuse(
                Check::ActToken,
                format!("typ {:?} is not a run's security token", header.typ),
            );
        }
        let kid = header.kid.ok_or_else(|| Refusal {
            check: Check::ActToken,
            reason: "the act token names no kid".into(),
        })?;
        let key = self.keys.key(&kid).ok_or_else(|| Refusal {
            check: Check::ActToken,
            reason: format!("the issuer publishes no key {kid}"),
        })?;
        let data = decode::<serde_json::Value>(act_token, &key, &token_validation())
            .or_else(|e| refuse(Check::ActToken, format!("signature: {e}")))?;
        let act: ActClaims = serde_json::from_value(data.claims)
            .or_else(|e| refuse(Check::ActToken, format!("claims: {e}")))?;
        if act.iss != self.config.issuer {
            return refuse(
                Check::ActToken,
                format!("iss {}, not {}", act.iss, self.config.issuer),
            );
        }
        if act.exp <= now
            && !self
                .act_grace
                .as_ref()
                .is_some_and(|grace| grace(&act, now))
        {
            return refuse(Check::ActToken, format!("expired at {}", act.exp));
        }
        if let Some(tenant) = request.tenant_id {
            if act.tenant_id.as_deref() != Some(tenant) {
                return refuse(
                    Check::ActToken,
                    format!(
                        "the request names tenant {tenant}, the act token {:?}",
                        act.tenant_id
                    ),
                );
            }
        }
        if let Some(execution) = request.execution_id {
            if act.exec_id != execution {
                return refuse(
                    Check::ActToken,
                    format!(
                        "the request names execution {execution}, the act token {}",
                        act.exec_id
                    ),
                );
            }
        }
        Ok(act)
    }
}

fn public_key(envelope: &ServiceEnvelope) -> Result<[u8; 32], Refusal> {
    URL_SAFE_NO_PAD
        .decode(&envelope.public_key)
        .ok()
        .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
        .ok_or_else(|| Refusal {
            check: Check::EnvelopeSignature,
            reason: "public_key is not 32 bytes of base64url".into(),
        })
}

/// Check 3: the envelope is a `seal/v1` envelope, its key is the one
/// `jkt` names (when there is a token), and its signature verifies.
/// Answers the canonical message.
fn check_envelope_signature(
    envelope: &ServiceEnvelope,
    jkt: Option<&str>,
) -> Result<Vec<u8>, Refusal> {
    if envelope.protocol != PROTOCOL {
        return refuse(
            Check::EnvelopeSignature,
            format!("protocol {}, not {PROTOCOL}", envelope.protocol),
        );
    }
    let key = public_key(envelope)?;
    if let Some(jkt) = jkt {
        if ed25519_thumbprint(&key) != jkt {
            return refuse(
                Check::EnvelopeSignature,
                "public_key is not the key the token is bound to (cnf.jkt)",
            );
        }
    }
    let verifying = VerifyingKey::from_bytes(&key)
        .or_else(|e| refuse(Check::EnvelopeSignature, format!("public_key: {e}")))?;
    let signature = STANDARD
        .decode(&envelope.signature)
        .ok()
        .and_then(|bytes| <[u8; 64]>::try_from(bytes).ok())
        .ok_or_else(|| Refusal {
            check: Check::EnvelopeSignature,
            reason: "signature is not 64 bytes of base64".into(),
        })?;
    let message = envelope
        .canonical_message()
        .or_else(|e| refuse(Check::EnvelopeSignature, e.to_string()))?;
    verifying
        .verify_strict(&message, &Signature::from_bytes(&signature))
        .or_else(|_| refuse(Check::EnvelopeSignature, "the signature does not verify"))?;
    Ok(message)
}

/// Check 5.
fn check_binding(envelope: &ServiceEnvelope, request: &Request<'_>) -> Result<(), Refusal> {
    if envelope.method != request.method {
        return refuse(
            Check::Binding,
            format!(
                "method {}, the request's {}",
                envelope.method, request.method
            ),
        );
    }
    if envelope.path_or_rpc != request.path_or_rpc {
        return refuse(
            Check::Binding,
            format!(
                "path_or_rpc {}, the request's {}",
                envelope.path_or_rpc, request.path_or_rpc
            ),
        );
    }
    if envelope.payload_digest != payload_digest(request.body) {
        return refuse(Check::Binding, "payload_digest is not the body's");
    }
    Ok(())
}

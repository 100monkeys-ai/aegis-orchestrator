// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The token exchange and the machine token (AEGIS ADR-164 W3, W5, W8, W10)
//!
//! [`TokenExchangeService::exchange`] answers `POST /v1/identity/token`.
//! Validation runs in W3's order and the first failure answers:
//!
//! 1. the request's parameters; the tenant, and its active issuer of the
//!    token's `iss` (read without trust only to choose the issuer);
//! 2. the header: a `kid`, and an `alg` the issuer names (RS256 or ES256,
//!    never `none` or `HS*`);
//! 3. the signature, against the issuer's cached keys, with the key's own
//!    algorithm;
//! 4. the claims: `aud`, `exp` and `nbf` with 60 s of leeway, `iat` and the
//!    issuer's longest lifetime, `jti`;
//! 5. the rate limits; then replay: `(issuer, jti)` inserted into the
//!    shared guard, a conflict refusing the token;
//! 6. exactly one active binding matching every one of its claims, or the
//!    one `scope=binding:<name>` names; a pull request's `ref` refused
//!    unless that binding allows one;
//! 7. the machine token signed, its audit row written, then the answer. A
//!    failed audit write answers 503 and the token is never answered.
//!
//! A refusal once the issuer is known is audited to the tenant; one before
//! it (bad parameters, an unknown tenant or issuer) is logged at `info`.
//! Every 400 counts against the client address's refusal budget. A refusal
//! that can pass ([`RefusalReason::retryable`]) lets the token's `(issuer,
//! jti)` go, so the same call sent again is not refused as a replay (AEGIS
//! ADR-173, Update `retryable-2026-12-23`).
//!
//! [`MachineTokenVerifier`] is how the routes that accept a machine token
//! check one: its signature through Transit, `typ`, `aud`, `iss`, `exp`,
//! and its binding re-read at the revision the token names.

use std::net::IpAddr;
use std::sync::Arc;

use base64::Engine;
use chrono::Utc;
use jsonwebtoken::{Algorithm, Validation};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::application::cluster::NodeTokenIssuer;
use crate::domain::secrets::{SecretStore, SensitiveString};
use crate::domain::shared_kernel::TenantId;
use crate::domain::workload_identity::{
    binding_target, issuer_target, Binding, Issuer, RegistryStatus, WorkloadIdentityRepository,
    ALLOWED_ALGORITHMS,
};
use crate::domain::workload_identity_exchange::{
    choose_binding, forget_unknown_person, is_pull_request_ref, machine_subject,
    parse_exchange_form, run_url, source_snapshot, subject_fingerprint, BindingChoice,
    ExchangeRefusal, MachineTokenBinding, MachineTokenClaims, RefusalReason, SubjectJtiStore,
    WorkloadAuditAction, WorkloadAuditLog, WorkloadAuditRow, CLOCK_LEEWAY_SECONDS,
    MACHINE_TOKEN_AUDIENCE, MACHINE_TOKEN_TRANSIT_KEY, MACHINE_TOKEN_TYP, REPLAY_MARGIN_SECONDS,
    TOKEN_TYPE_ACCESS_TOKEN,
};
use crate::infrastructure::rate_limit::exchange_limits::ExchangeRateLimits;
use crate::infrastructure::workload_identity_jwks::{IssuerKeyCache, KeyLookup};

/// A successful exchange's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExchangeGrant {
    /// The signed machine token; its Debug is redacted.
    pub access_token: SensitiveString,
    /// The binding's `token_ttl_seconds`.
    pub expires_in: u32,
    /// `binding:<name>`.
    pub scope: String,
}

impl ExchangeGrant {
    /// RFC 8693's answer body.
    pub fn body(&self) -> Value {
        json!({
            "access_token": self.access_token.expose(),
            "issued_token_type": TOKEN_TYPE_ACCESS_TOKEN,
            "token_type": "Bearer",
            "expires_in": self.expires_in,
            "scope": self.scope,
        })
    }
}

/// What is known of an exchange when it stops: what its audit row says.
#[derive(Default)]
struct Trail {
    issuer: Option<Issuer>,
    sub: Option<String>,
    subject_jti: Option<String>,
    src_fp: Option<String>,
    matched: Option<Value>,
    unmatched_claim: Option<String>,
    binding: Option<Binding>,
    issued_jti: Option<String>,
    /// The issuer and `jti` this exchange itself recorded in the replay
    /// guard.
    claimed: Option<(Uuid, String)>,
}

/// The exchange.
pub struct TokenExchangeService {
    registry: Arc<dyn WorkloadIdentityRepository>,
    keys: Arc<IssuerKeyCache>,
    jtis: Arc<dyn SubjectJtiStore>,
    audit: Arc<dyn WorkloadAuditLog>,
    signer: NodeTokenIssuer,
    /// The machine token's `iss`: the deployment's API origin.
    token_issuer: String,
    /// Where this deployment's own people sign in: the only issuers whose
    /// ids a run's starter is known by (aa ITEM-299).
    people_issuers: Vec<String>,
    limits: Arc<ExchangeRateLimits>,
}

impl TokenExchangeService {
    /// `transit` signs with the key `workload-identity`; `token_issuer` is
    /// the deployment's API origin, every machine token's `iss`.
    pub fn new(
        registry: Arc<dyn WorkloadIdentityRepository>,
        keys: Arc<IssuerKeyCache>,
        jtis: Arc<dyn SubjectJtiStore>,
        audit: Arc<dyn WorkloadAuditLog>,
        transit: Arc<dyn SecretStore>,
        token_issuer: String,
        limits: Arc<ExchangeRateLimits>,
    ) -> Self {
        Self {
            registry,
            keys,
            jtis,
            audit,
            signer: NodeTokenIssuer::new(transit, MACHINE_TOKEN_TRANSIT_KEY.to_string())
                .with_typ(MACHINE_TOKEN_TYP),
            token_issuer,
            people_issuers: Vec::new(),
            limits,
        }
    }

    /// Name a run's starter by the ids of `issuers`, the deployment's own
    /// sign-in realms. Without any, no run names its person.
    pub fn with_people_issuers(mut self, issuers: Vec<String>) -> Self {
        self.people_issuers = issuers;
        self
    }

    /// Answer one exchange request from `client` (the address core trusts).
    pub async fn exchange(
        &self,
        content_type: Option<&str>,
        body: &[u8],
        client: IpAddr,
    ) -> Result<ExchangeGrant, ExchangeRefusal> {
        let mut trail = Trail::default();
        let answer = self
            .exchange_once(content_type, body, client, &mut trail)
            .await;
        if let (Err(refusal), Some((issuer_id, jti))) = (&answer, &trail.claimed) {
            if refusal.reason.retryable() {
                if let Err(e) = self.jtis.release(*issuer_id, jti).await {
                    tracing::warn!(error = %e, "a token that was not exchanged stays spent");
                }
            }
        }
        answer
    }

    /// One exchange, its audit row written; `trail` gathers what is known of
    /// it.
    async fn exchange_once(
        &self,
        content_type: Option<&str>,
        body: &[u8],
        client: IpAddr,
        trail: &mut Trail,
    ) -> Result<ExchangeGrant, ExchangeRefusal> {
        if self.limits.client_held(client) {
            tracing::info!(
                client = %client,
                "token exchange held: the address spent its refusal budget"
            );
            return Err(ExchangeRefusal::new(RefusalReason::RateLimited));
        }
        match self.decide(content_type, body, trail).await {
            Ok(grant) => {
                let Some(issuer) = trail.issuer.as_ref() else {
                    return Err(ExchangeRefusal::new(RefusalReason::ExchangeUnavailable));
                };
                let row = audit_row(
                    WorkloadAuditAction::TokenExchanged,
                    issuer,
                    trail,
                    "issued",
                );
                if let Err(e) = self.audit.append(&row).await {
                    tracing::warn!(error = %e, "the exchange's audit row could not be written; no token is answered");
                    return Err(ExchangeRefusal::new(RefusalReason::ExchangeUnavailable));
                }
                Ok(grant)
            }
            Err(mut refusal) => {
                if refusal.reason.counts_against_client() && !self.limits.record_refusal(client) {
                    refusal = ExchangeRefusal::new(RefusalReason::RateLimited);
                }
                match trail.issuer.as_ref() {
                    Some(issuer) => {
                        let row = audit_row(
                            WorkloadAuditAction::ExchangeRefused,
                            issuer,
                            trail,
                            refusal.reason.code(),
                        );
                        if let Err(e) = self.audit.append(&row).await {
                            tracing::warn!(error = %e, "the exchange's refusal could not be audited");
                            return Err(ExchangeRefusal::new(RefusalReason::ExchangeUnavailable));
                        }
                    }
                    None => tracing::info!(
                        reason = refusal.reason.code(),
                        client = %client,
                        "token exchange refused before its tenant was known"
                    ),
                }
                Err(refusal)
            }
        }
    }

    /// W3's steps 1 to 7, up to the signed token; `trail` gathers what the
    /// audit row says.
    async fn decide(
        &self,
        content_type: Option<&str>,
        body: &[u8],
        trail: &mut Trail,
    ) -> Result<ExchangeGrant, ExchangeRefusal> {
        use RefusalReason::*;
        let unavailable = |what: &str, e: &dyn std::fmt::Display| {
            tracing::warn!(error = %e, "token exchange: {what} failed");
            ExchangeRefusal::new(ExchangeUnavailable)
        };

        // 1. The parameters, the tenant and its issuer.
        let request = parse_exchange_form(content_type, body)?;
        let token = request.subject_token.expose();
        let (header, unverified) = split_unverified(token).ok_or(ExchangeMalformed)?;
        let iss = unverified
            .get("iss")
            .and_then(Value::as_str)
            .ok_or(IssuerNotTrusted)?;
        let issuer = self
            .registry
            .find_issuer(&request.audience, iss)
            .await
            .map_err(|e| unavailable("the issuer lookup", &e))?
            .filter(|i| i.spec.status == RegistryStatus::Active)
            .ok_or(IssuerNotTrusted)?;
        trail.src_fp = Some(subject_fingerprint(token));
        trail.issuer = Some(issuer.clone());

        // 2. The header.
        let kid = header
            .get("kid")
            .and_then(Value::as_str)
            .filter(|k| !k.is_empty())
            .ok_or(TokenSignatureInvalid)?;
        let alg = header.get("alg").and_then(Value::as_str).unwrap_or("");
        if !ALLOWED_ALGORITHMS.contains(&alg) || !issuer.spec.algorithms.iter().any(|a| a == alg) {
            return Err(TokenSignatureInvalid.into());
        }

        // 3. The signature, with the key's own algorithm.
        let key = match self.keys.key(issuer.id, &issuer.spec.jwks_url, kid).await {
            KeyLookup::Found(key) => key,
            KeyLookup::Unknown => return Err(TokenSignatureInvalid.into()),
            KeyLookup::Unavailable(why) => {
                tracing::warn!(issuer_id = %issuer.id, why = %why, "token exchange: the issuer's keys are unavailable");
                return Err(ExchangeRefusal::keys_unavailable(&issuer.spec.jwks_url));
            }
        };
        if !key.verifies(alg) {
            return Err(TokenSignatureInvalid.into());
        }
        let mut validation = Validation::new(if alg == "ES256" {
            Algorithm::ES256
        } else {
            Algorithm::RS256
        });
        validation.validate_exp = false;
        validation.validate_nbf = false;
        validation.validate_aud = false;
        validation.required_spec_claims.clear();
        validation.leeway = 0;
        let claims = jsonwebtoken::decode::<Map<String, Value>>(token, &key.key, &validation)
            .map_err(|_| ExchangeRefusal::new(TokenSignatureInvalid))?
            .claims;
        trail.sub = claims
            .get("sub")
            .and_then(Value::as_str)
            .map(str::to_string);

        // 4. The claims.
        if !audience_contains(&claims, &issuer.spec.audience) {
            return Err(TokenAudienceMismatch.into());
        }
        let now = Utc::now().timestamp();
        let exp = int_claim(&claims, "exp").ok_or(TokenExpired)?;
        if now > exp + CLOCK_LEEWAY_SECONDS {
            return Err(TokenExpired.into());
        }
        if claims.contains_key("nbf") {
            let nbf = int_claim(&claims, "nbf").ok_or(TokenNotYetValid)?;
            if nbf > now + CLOCK_LEEWAY_SECONDS {
                return Err(TokenNotYetValid.into());
            }
        }
        let iat = int_claim(&claims, "iat").ok_or(TokenLifetimeTooLong)?;
        if exp - iat > i64::from(issuer.spec.max_token_lifetime_seconds) {
            return Err(TokenLifetimeTooLong.into());
        }
        let jti = claims
            .get("jti")
            .and_then(Value::as_str)
            .filter(|j| !j.is_empty() && j.len() <= 256)
            .ok_or(TokenMissingJti)?;
        trail.subject_jti = Some(jti.to_string());

        // 5. The rate limits, then replay.
        if !self
            .limits
            .admit_exchange(request.audience.as_str(), &issuer.spec.issuer)
        {
            return Err(RateLimited.into());
        }
        let guard_until =
            chrono::DateTime::from_timestamp(exp + REPLAY_MARGIN_SECONDS, 0).ok_or(TokenExpired)?;
        match self.jtis.claim(issuer.id, jti, guard_until).await {
            Ok(true) => trail.claimed = Some((issuer.id, jti.to_string())),
            Ok(false) => return Err(TokenReplayed.into()),
            Err(e) => return Err(unavailable("the replay guard", &e)),
        }

        // 6. The binding.
        let bindings: Vec<Binding> = self
            .registry
            .list_bindings(&request.audience)
            .await
            .map_err(|e| unavailable("the binding lookup", &e))?
            .into_iter()
            .filter(|b| b.issuer_id == issuer.id)
            .collect();
        let binding = match choose_binding(
            &bindings,
            issuer.spec.kind,
            &claims,
            request.binding.as_deref(),
        ) {
            BindingChoice::Chosen(b) => b.clone(),
            BindingChoice::NoMatch { closest_unmatched } => {
                trail.unmatched_claim = closest_unmatched;
                return Err(NoBindingMatches.into());
            }
            BindingChoice::Ambiguous => return Err(BindingAmbiguous.into()),
            BindingChoice::Disabled(b) => {
                trail.binding = Some(b.clone());
                return Err(ExchangeRefusal::binding_disabled(&b.spec.name));
            }
        };
        trail.matched = Some(Value::Object(
            binding
                .spec
                .claim_matches
                .iter()
                .map(|(n, v)| (n.clone(), Value::String(v.clone())))
                .collect(),
        ));
        trail.binding = Some(binding.clone());
        if is_pull_request_ref(&claims) && !binding.spec.allow_pull_request_refs {
            return Err(PullRequestRefRefused.into());
        }

        // 7. The machine token.
        let issued_at = Utc::now().timestamp();
        let issued_jti = Uuid::new_v4().to_string();
        let run = issuer
            .spec
            .run_url_template
            .as_deref()
            .and_then(|t| run_url(t, &claims));
        let mut src = source_snapshot(issuer.spec.kind, &claims, &binding.spec, run);
        forget_unknown_person(&mut src, &self.people_issuers);
        let machine = MachineTokenClaims {
            iss: self.token_issuer.clone(),
            aud: MACHINE_TOKEN_AUDIENCE.to_string(),
            sub: machine_subject(&request.audience, issuer.id),
            tenant_id: request.audience.as_str().to_string(),
            binding: MachineTokenBinding {
                id: binding.id,
                revision: binding.revision,
            },
            jti: issued_jti.clone(),
            iat: issued_at,
            exp: issued_at + i64::from(binding.spec.token_ttl_seconds),
            src,
            src_fp: subject_fingerprint(token),
        };
        let access_token = self
            .signer
            .issue(&machine)
            .await
            .map_err(|e| unavailable("signing the machine token", &e))?;
        trail.issued_jti = Some(issued_jti);
        Ok(ExchangeGrant {
            access_token: SensitiveString::new(access_token),
            expires_in: binding.spec.token_ttl_seconds,
            scope: format!("binding:{}", binding.spec.name),
        })
    }
}

/// A JWT's header and payload, read without trust.
fn split_unverified(token: &str) -> Option<(Map<String, Value>, Map<String, Value>)> {
    let mut parts = token.split('.');
    let (Some(h), Some(p), Some(_), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let decode = |seg: &str| -> Option<Map<String, Value>> {
        serde_json::from_slice(&b64.decode(seg).ok()?).ok()
    };
    Some((decode(h)?, decode(p)?))
}

/// Whether the token's `aud`, a string or a list, carries `audience`.
fn audience_contains(claims: &Map<String, Value>, audience: &str) -> bool {
    match claims.get("aud") {
        Some(Value::String(aud)) => aud == audience,
        Some(Value::Array(auds)) => auds.iter().any(|a| a.as_str() == Some(audience)),
        _ => false,
    }
}

/// A numeric date claim, in whole seconds.
fn int_claim(claims: &Map<String, Value>, name: &str) -> Option<i64> {
    let v = claims.get(name)?;
    v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))
}

/// The exchange's audit row (W8). It names the subject token only by its
/// fingerprint.
fn audit_row(
    action: WorkloadAuditAction,
    issuer: &Issuer,
    trail: &Trail,
    outcome: &str,
) -> WorkloadAuditRow {
    WorkloadAuditRow {
        actor_id: machine_subject(&issuer.tenant_id, issuer.id),
        action,
        target_resource: trail
            .binding
            .as_ref()
            .map(|b| binding_target(b.id))
            .unwrap_or_else(|| issuer_target(issuer.id)),
        after_state: json!({
            "tenant_id": issuer.tenant_id.as_str(),
            "issuer_id": issuer.id,
            "iss": issuer.spec.issuer,
            "sub": trail.sub,
            "matched_claims": trail.matched,
            "unmatched_claim": trail.unmatched_claim,
            "subject_jti": trail.subject_jti,
            "src_fp": trail.src_fp,
            "issued_jti": trail.issued_jti,
            "binding": trail.binding.as_ref().map(|b| json!({
                "id": b.id,
                "name": b.spec.name,
                "revision": b.revision,
            })),
            "outcome": outcome,
        }),
    }
}

/// Why a machine token is not accepted.
#[derive(Debug, Clone, PartialEq)]
pub enum MachineTokenRefusal {
    /// Bad signature, expired, or the wrong `typ`, `aud` or `iss`.
    Invalid(&'static str),
    /// Its binding is gone, inactive or revised (or its issuer is). The
    /// token's signature verified, so its claims say whose it was.
    BindingWithdrawn(Box<MachineTokenClaims>),
    /// Transit or the registry could not be asked.
    Unavailable(String),
}

/// A machine token that verified, with its binding as it now stands.
#[derive(Debug, Clone, PartialEq)]
pub struct VerifiedMachineToken {
    pub claims: MachineTokenClaims,
    pub tenant: TenantId,
    pub binding: Binding,
}

/// Checks machine tokens for the routes that accept one.
pub struct MachineTokenVerifier {
    transit: Arc<dyn SecretStore>,
    token_issuer: String,
    registry: Arc<dyn WorkloadIdentityRepository>,
}

impl MachineTokenVerifier {
    pub fn new(
        transit: Arc<dyn SecretStore>,
        token_issuer: String,
        registry: Arc<dyn WorkloadIdentityRepository>,
    ) -> Self {
        Self {
            transit,
            token_issuer,
            registry,
        }
    }

    /// Verify `token` now.
    pub async fn verify(&self, token: &str) -> Result<VerifiedMachineToken, MachineTokenRefusal> {
        use MachineTokenRefusal::{BindingWithdrawn, Invalid, Unavailable};
        let mut parts = token.split('.');
        let (Some(h), Some(c), Some(sig), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(Invalid("not a JWT"));
        };
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let header: Map<String, Value> = b64
            .decode(h)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .ok_or(Invalid("header"))?;
        if header.get("alg").and_then(Value::as_str) != Some("RS256") {
            return Err(Invalid("alg"));
        }
        if header.get("typ").and_then(Value::as_str) != Some(MACHINE_TOKEN_TYP) {
            return Err(Invalid("typ"));
        }
        let kid = header
            .get("kid")
            .and_then(Value::as_str)
            .filter(|k| {
                k.strip_prefix('v')
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            })
            .ok_or(Invalid("kid"))?;
        let claims: MachineTokenClaims = b64
            .decode(c)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .ok_or(Invalid("claims"))?;
        if claims.aud != MACHINE_TOKEN_AUDIENCE {
            return Err(Invalid("aud"));
        }
        if claims.iss != self.token_issuer {
            return Err(Invalid("iss"));
        }
        if Utc::now().timestamp() >= claims.exp {
            return Err(Invalid("expired"));
        }
        let signature = b64.decode(sig).map_err(|_| Invalid("signature"))?;
        let transit_signature = format!(
            "vault:{kid}:{}",
            base64::engine::general_purpose::STANDARD.encode(signature)
        );
        let verified = self
            .transit
            .transit_verify(
                MACHINE_TOKEN_TRANSIT_KEY,
                format!("{h}.{c}").as_bytes(),
                &transit_signature,
            )
            .await
            .map_err(|e| Unavailable(e.to_string()))?;
        if !verified {
            return Err(Invalid("signature"));
        }

        // The binding, as it now stands, at the token's revision.
        let tenant = TenantId::new(claims.tenant_id.clone()).map_err(|_| Invalid("tenant"))?;
        let binding = self
            .registry
            .find_binding_by_id(&tenant, claims.binding.id)
            .await
            .map_err(|e| Unavailable(e.to_string()))?
            .ok_or_else(|| BindingWithdrawn(Box::new(claims.clone())))?;
        if binding.spec.status != RegistryStatus::Active
            || binding.revision != claims.binding.revision
        {
            return Err(BindingWithdrawn(Box::new(claims)));
        }
        let issuer_active = self
            .registry
            .list_issuers(&tenant)
            .await
            .map_err(|e| Unavailable(e.to_string()))?
            .iter()
            .any(|i| i.id == binding.issuer_id && i.spec.status == RegistryStatus::Active);
        if !issuer_active {
            return Err(BindingWithdrawn(Box::new(claims)));
        }
        if claims.sub != machine_subject(&tenant, binding.issuer_id) {
            return Err(Invalid("sub"));
        }
        Ok(VerifiedMachineToken {
            claims,
            tenant,
            binding,
        })
    }
}

#[cfg(test)]
#[path = "workload_identity_exchange_tests.rs"]
pub(crate) mod tests;

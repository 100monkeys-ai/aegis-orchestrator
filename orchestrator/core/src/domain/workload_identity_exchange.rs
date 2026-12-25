// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The token exchange (AEGIS ADR-164 W3, W5, W8)
//!
//! A CI job presents its OIDC token (the *subject token*) at
//! `POST /v1/identity/token`, RFC 8693, naming the tenant whose trusted
//! issuers and bindings decide. One binding's reach is answered as a short
//! lived AEGIS token, the *machine token*, signed through OpenBao Transit.
//!
//! This module holds what the exchange decides by itself, as pure
//! functions and records: the request's parameters, the refusals and their
//! sentences, how a token's claims match a binding, the machine token's
//! claims, the replay guard's and the audit's ports.
//!
//! The presented subject token is never stored, logged or audited: only its
//! SHA-256 ([`subject_fingerprint`]).

use std::collections::BTreeMap;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::domain::repository::RepositoryError;
use crate::domain::secrets::SensitiveString;
use crate::domain::shared_kernel::TenantId;
use crate::domain::workload_identity::{
    validate_claim_rules, Binding, BindingSpec, IssuerKind, RegistryStatus,
};

/// RFC 8693's grant type.
pub const GRANT_TYPE_TOKEN_EXCHANGE: &str = "urn:ietf:params:oauth:grant-type:token-exchange";
/// The subject token types accepted, treated the same.
pub const TOKEN_TYPE_JWT: &str = "urn:ietf:params:oauth:token-type:jwt";
pub const TOKEN_TYPE_ID_TOKEN: &str = "urn:ietf:params:oauth:token-type:id_token";
/// The one token type issued.
pub const TOKEN_TYPE_ACCESS_TOKEN: &str = "urn:ietf:params:oauth:token-type:access_token";

/// The machine token's `typ` header.
pub const MACHINE_TOKEN_TYP: &str = "aegis-machine+jwt";
/// The machine token's `aud`.
pub const MACHINE_TOKEN_AUDIENCE: &str = "aegis-machine";
/// The OpenBao Transit key that signs machine tokens and nothing else.
pub const MACHINE_TOKEN_TRANSIT_KEY: &str = "workload-identity";

/// The clock skew allowed on a subject token's `exp` and `nbf`.
pub const CLOCK_LEEWAY_SECONDS: i64 = 60;
/// How long past its token's `exp` a replay guard row is kept.
pub const REPLAY_MARGIN_SECONDS: i64 = 60;
/// The largest exchange request body read.
pub const MAX_EXCHANGE_BODY_BYTES: usize = 64 * 1024;

/// The prefix of a `scope` naming one binding.
pub const BINDING_SCOPE_PREFIX: &str = "binding:";

/// Why an exchange was refused: RFC 6749's `error` and a stable `reason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RefusalReason {
    ExchangeMalformed,
    UnsupportedTokenType,
    IssuerNotTrusted,
    TokenSignatureInvalid,
    TokenAudienceMismatch,
    TokenExpired,
    TokenNotYetValid,
    TokenLifetimeTooLong,
    TokenMissingJti,
    TokenReplayed,
    NoBindingMatches,
    BindingDisabled,
    PullRequestRefRefused,
    BindingAmbiguous,
    RateLimited,
    IssuerKeysUnavailable,
    ExchangeUnavailable,
}

impl RefusalReason {
    pub fn status(&self) -> u16 {
        match self {
            Self::RateLimited => 429,
            Self::IssuerKeysUnavailable | Self::ExchangeUnavailable => 503,
            _ => 400,
        }
    }

    /// RFC 6749's `error`.
    pub fn error(&self) -> &'static str {
        match self {
            Self::ExchangeMalformed | Self::UnsupportedTokenType => "invalid_request",
            Self::BindingAmbiguous => "invalid_scope",
            Self::RateLimited => "slow_down",
            Self::IssuerKeysUnavailable | Self::ExchangeUnavailable => "temporarily_unavailable",
            _ => "invalid_grant",
        }
    }

    /// The stable code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::ExchangeMalformed => "exchange_malformed",
            Self::UnsupportedTokenType => "unsupported_token_type",
            Self::IssuerNotTrusted => "issuer_not_trusted",
            Self::TokenSignatureInvalid => "token_signature_invalid",
            Self::TokenAudienceMismatch => "token_audience_mismatch",
            Self::TokenExpired => "token_expired",
            Self::TokenNotYetValid => "token_not_yet_valid",
            Self::TokenLifetimeTooLong => "token_lifetime_too_long",
            Self::TokenMissingJti => "token_missing_jti",
            Self::TokenReplayed => "token_replayed",
            Self::NoBindingMatches => "no_binding_matches",
            Self::BindingDisabled => "binding_disabled",
            Self::PullRequestRefRefused => "pull_request_ref_refused",
            Self::BindingAmbiguous => "binding_ambiguous",
            Self::RateLimited => "rate_limited",
            Self::IssuerKeysUnavailable => "issuer_keys_unavailable",
            Self::ExchangeUnavailable => "exchange_unavailable",
        }
    }

    /// The sentence shown verbatim to the caller.
    pub fn sentence(&self) -> &'static str {
        match self {
            Self::ExchangeMalformed => {
                "The exchange request is missing a parameter or has one it does not accept."
            }
            Self::UnsupportedTokenType => {
                "Only a JWT subject token exchanged for an access token is accepted."
            }
            Self::IssuerNotTrusted => "This tenant trusts no issuer named by this token.",
            Self::TokenSignatureInvalid => {
                "The token's signature does not verify against the issuer's published keys."
            }
            Self::TokenAudienceMismatch => "The token was not issued for this exchange.",
            Self::TokenExpired => "The token has expired, or carries no expiry.",
            Self::TokenNotYetValid => "The token is not valid yet.",
            Self::TokenLifetimeTooLong => {
                "The token carries no issue time, or lives longer than this issuer allows."
            }
            Self::TokenMissingJti => {
                "The token carries no jti, so its single use can't be checked."
            }
            Self::TokenReplayed => "This token has already been exchanged. Request a fresh one.",
            Self::NoBindingMatches => "No binding of this tenant matches this token's claims.",
            Self::BindingDisabled => {
                "The binding that matches this token is disabled. A tenant admin enables it again to resume this workload's runs."
            }
            Self::PullRequestRefRefused => {
                "Tokens from pull-request refs are not accepted by this binding."
            }
            Self::BindingAmbiguous => {
                "More than one binding matches this token. Name one with scope=binding:<name>."
            }
            Self::RateLimited => "Too many exchanges. Try again in a moment.",
            Self::IssuerKeysUnavailable => {
                "The issuer's published keys could not be fetched. Try again shortly."
            }
            Self::ExchangeUnavailable => "The exchange is unavailable. Try again shortly.",
        }
    }

    /// Whether this refusal counts against the client address's refusal
    /// budget: every 400 but `binding_disabled`, whose caller proved who it
    /// is (ADR-164, Update of 2026-12-22).
    pub fn counts_against_client(&self) -> bool {
        self.status() == 400 && *self != Self::BindingDisabled
    }
}

/// A refusal and the sentence it answers with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExchangeRefusal {
    pub reason: RefusalReason,
    pub description: String,
}

impl ExchangeRefusal {
    pub fn new(reason: RefusalReason) -> Self {
        Self {
            reason,
            description: reason.sentence().to_string(),
        }
    }

    /// `issuer_keys_unavailable`, naming the JWKS URL that failed, so a
    /// wrong URL is found on first use.
    pub fn keys_unavailable(jwks_url: &str) -> Self {
        Self {
            reason: RefusalReason::IssuerKeysUnavailable,
            description: format!(
                "The issuer's published keys could not be fetched from {jwks_url}. Try again shortly."
            ),
        }
    }

    /// `binding_disabled`, naming the binding: the token proved who it is
    /// and matched every claim the binding names.
    pub fn binding_disabled(name: &str) -> Self {
        Self {
            reason: RefusalReason::BindingDisabled,
            description: format!(
                "The binding {name} that matches this token is disabled. A tenant admin enables it again to resume this workload's runs."
            ),
        }
    }

    /// RFC 6749's error body plus the stable `reason`.
    pub fn body(&self) -> Value {
        json!({
            "error": self.reason.error(),
            "error_description": self.description,
            "reason": self.reason.code(),
        })
    }
}

impl From<RefusalReason> for ExchangeRefusal {
    fn from(reason: RefusalReason) -> Self {
        Self::new(reason)
    }
}

/// A well-formed exchange request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExchangeRequest {
    /// The caller's subject token; its Debug is redacted.
    pub subject_token: SensitiveString,
    /// The tenant whose issuers and bindings decide.
    pub audience: TenantId,
    /// The binding `scope=binding:<name>` names.
    pub binding: Option<String>,
}

const ACCEPTED_PARAMETERS: [&str; 6] = [
    "grant_type",
    "subject_token",
    "subject_token_type",
    "requested_token_type",
    "audience",
    "scope",
];

/// Parse an exchange request: `application/x-www-form-urlencoded` with
/// exactly W3's parameters, each at most once.
pub fn parse_exchange_form(
    content_type: Option<&str>,
    body: &[u8],
) -> Result<ExchangeRequest, ExchangeRefusal> {
    let malformed = || ExchangeRefusal::new(RefusalReason::ExchangeMalformed);
    let form_type = content_type
        .and_then(|ct| ct.split(';').next())
        .map(|ct| {
            ct.trim()
                .eq_ignore_ascii_case("application/x-www-form-urlencoded")
        })
        .unwrap_or(false);
    if !form_type || body.len() > MAX_EXCHANGE_BODY_BYTES {
        return Err(malformed());
    }
    let mut params: BTreeMap<String, String> = BTreeMap::new();
    for (name, value) in url::form_urlencoded::parse(body) {
        if !ACCEPTED_PARAMETERS.contains(&name.as_ref()) {
            return Err(malformed());
        }
        if params
            .insert(name.into_owned(), value.into_owned())
            .is_some()
        {
            return Err(malformed());
        }
    }
    let get = |name: &str| params.get(name).map(String::as_str);
    if get("grant_type") != Some(GRANT_TYPE_TOKEN_EXCHANGE) {
        return Err(malformed());
    }
    let subject_token = get("subject_token")
        .filter(|t| !t.is_empty())
        .ok_or_else(malformed)?;
    let subject_type = get("subject_token_type").ok_or_else(malformed)?;
    if subject_type != TOKEN_TYPE_JWT && subject_type != TOKEN_TYPE_ID_TOKEN {
        return Err(ExchangeRefusal::new(RefusalReason::UnsupportedTokenType));
    }
    if let Some(requested) = get("requested_token_type") {
        if requested != TOKEN_TYPE_ACCESS_TOKEN {
            return Err(ExchangeRefusal::new(RefusalReason::UnsupportedTokenType));
        }
    }
    let audience = get("audience")
        .filter(|a| a.starts_with("u-") || a.starts_with("t-"))
        .and_then(|a| TenantId::new(a).ok())
        .ok_or_else(malformed)?;
    let binding = match get("scope") {
        None => None,
        Some(scope) => {
            let name = scope
                .strip_prefix(BINDING_SCOPE_PREFIX)
                .filter(|n| {
                    !n.is_empty()
                        && n.len() <= 64
                        && n.chars()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                })
                .ok_or_else(malformed)?;
            Some(name.to_string())
        }
    };
    Ok(ExchangeRequest {
        subject_token: SensitiveString::new(subject_token),
        audience,
        binding,
    })
}

/// The SHA-256 of the presented subject token string, lowercase hex: the
/// only trace of it ever kept.
pub fn subject_fingerprint(subject_token: &str) -> String {
    hex::encode(Sha256::digest(subject_token.as_bytes()))
}

/// A claim's value as compared with a binding's: a string as itself, a
/// whole number as its decimal string. Anything else matches nothing.
pub fn claim_string(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) if n.is_u64() || n.is_i64() => Some(n.to_string()),
        _ => None,
    }
}

/// The first claim of `spec.claim_matches` (by name) that `claims` doesn't
/// carry with exactly its value; `None` when every one matches.
pub fn first_unmatched_claim<'a>(
    spec: &'a BindingSpec,
    claims: &Map<String, Value>,
) -> Option<&'a str> {
    spec.claim_matches
        .iter()
        .find(|(name, want)| claims.get(*name).and_then(claim_string).as_ref() != Some(*want))
        .map(|(name, _)| name.as_str())
}

/// Whether the token's `ref` is a pull request's.
pub fn is_pull_request_ref(claims: &Map<String, Value>) -> bool {
    claims
        .get("ref")
        .and_then(Value::as_str)
        .is_some_and(|r| r.starts_with("refs/pull/"))
}

/// Which binding a token's claims choose (W3 step 6).
#[derive(Debug, Clone, PartialEq)]
pub enum BindingChoice<'a> {
    Chosen(&'a Binding),
    /// No binding matches; the closest one's first unmatched claim, for
    /// the tenant's audit row only.
    NoMatch {
        closest_unmatched: Option<String>,
    },
    Ambiguous,
    /// No active binding matches, and a disabled one does: the tenant
    /// stopped this workload (ADR-164, Update of 2026-12-22).
    Disabled(&'a Binding),
}

/// Whether `binding` matches `claims` but for its status: it meets its
/// kind's claim rules, `scope` names it when given, and every claim it names
/// matches.
fn matches_but_for_status(
    binding: &Binding,
    kind: IssuerKind,
    claims: &Map<String, Value>,
    scope: Option<&str>,
) -> bool {
    validate_claim_rules(
        kind,
        &binding.spec.claim_matches,
        binding.spec.allow_pull_request_refs,
    )
    .is_ok()
        && scope.is_none_or(|name| binding.spec.name == name)
        && first_unmatched_claim(&binding.spec, claims).is_none()
}

/// Choose the one active binding of `bindings` (an issuer of `kind`'s)
/// whose claims all match, or the one `scope` names if it matches. A
/// binding that no longer meets its kind's claim rules matches nothing.
/// When none does, a disabled binding that would have is answered as
/// [`BindingChoice::Disabled`].
pub fn choose_binding<'a>(
    bindings: &'a [Binding],
    kind: IssuerKind,
    claims: &Map<String, Value>,
    scope: Option<&str>,
) -> BindingChoice<'a> {
    let usable = bindings.iter().filter(|b| {
        b.spec.status == RegistryStatus::Active
            && validate_claim_rules(kind, &b.spec.claim_matches, b.spec.allow_pull_request_refs)
                .is_ok()
            && scope.is_none_or(|name| b.spec.name == name)
    });
    let mut matching = Vec::new();
    let mut closest: Option<(usize, String)> = None;
    for binding in usable {
        match first_unmatched_claim(&binding.spec, claims) {
            None => matching.push(binding),
            Some(name) => {
                let matched = binding
                    .spec
                    .claim_matches
                    .iter()
                    .filter(|(n, want)| {
                        claims.get(*n).and_then(claim_string).as_ref() == Some(*want)
                    })
                    .count();
                if closest.as_ref().is_none_or(|(best, _)| matched > *best) {
                    closest = Some((matched, name.to_string()));
                }
            }
        }
    }
    let disabled = bindings.iter().find(|b| {
        b.spec.status == RegistryStatus::Disabled && matches_but_for_status(b, kind, claims, scope)
    });
    match (matching.as_slice(), disabled) {
        ([one], _) => BindingChoice::Chosen(one),
        ([], Some(b)) => BindingChoice::Disabled(b),
        ([], None) => BindingChoice::NoMatch {
            closest_unmatched: closest.map(|(_, name)| name),
        },
        _ => BindingChoice::Ambiguous,
    }
}

/// An issuer's `run_url_template` with each `{claim}` replaced by the
/// token's claim; `None` when a placeholder names a claim the token lacks.
pub fn run_url(template: &str, claims: &Map<String, Value>) -> Option<String> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let close = after.find('}')?;
        let value = claims.get(&after[..close]).and_then(claim_string)?;
        out.push_str(&value);
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    Some(out)
}

/// The GitHub claims a session's attest row carries beside those matched.
const GITHUB_CONTEXT_CLAIMS: [&str; 6] = [
    "repository",
    "sha",
    "ref",
    "workflow_ref",
    "run_id",
    "event_name",
];

/// The Carbon Forge pipeline run's context a session's attest row carries
/// beside the claims matched (Carbon Forge ADR-0229, zaru ITEM-1458): the
/// run's event and its tree's migration state. Any other generic issuer's
/// token carries neither, and its `src` is unchanged.
const CARBON_CONTEXT_CLAIMS: [&str; 2] = ["run_event", "migration_state"];

/// The claim a Carbon Forge pipeline run's token carries saying whether the
/// run may have its deploy environment (Carbon Forge ADR-0229 D1.3, D1.6):
/// `false` for an automatic run of a tree that has not cut over, `true` for
/// a manual run a person starts and for a run of a tree that cut over or
/// never migrated. Kept in `src` as the boolean it is.
pub const DEPLOY_ENVIRONMENT_CLAIM: &str = "deploy_environment";

/// The claim a Carbon Forge pipeline run's token carries when it runs on a
/// cut whose commit its pipeline names: the commit that cut has in its
/// tree's git archive, from Carbon Forge's record (zaru ITEM-2025). Signed,
/// so neither the run's input nor any of its steps can set it.
pub const COMMIT_CLAIM: &str = "commit_sha";

/// The `src` snapshot of a subject token: its `iss` and `sub`, the claims
/// the binding matched, for GitHub the run's context, for Carbon Forge the
/// pipeline run's context, its `deploy_environment` and `commit_sha` when
/// it carries them, and the run's URL.
pub fn source_snapshot(
    kind: IssuerKind,
    claims: &Map<String, Value>,
    binding: &BindingSpec,
    run_url: Option<String>,
) -> Value {
    let mut src = Map::new();
    for name in ["iss", "sub"] {
        if let Some(v) = claims.get(name).and_then(claim_string) {
            src.insert(name.to_string(), Value::String(v));
        }
    }
    let context: &[&str] = match kind {
        IssuerKind::Github => &GITHUB_CONTEXT_CLAIMS,
        IssuerKind::Generic => &CARBON_CONTEXT_CLAIMS,
    };
    for name in binding
        .claim_matches
        .keys()
        .map(String::as_str)
        .chain(context.iter().copied())
    {
        if let Some(v) = claims.get(name).and_then(claim_string) {
            src.insert(name.to_string(), Value::String(v));
        }
    }
    if let Some(flag) = claims
        .get(DEPLOY_ENVIRONMENT_CLAIM)
        .and_then(Value::as_bool)
    {
        src.insert(DEPLOY_ENVIRONMENT_CLAIM.to_string(), Value::Bool(flag));
    }
    if let (IssuerKind::Generic, Some(commit)) =
        (kind, claims.get(COMMIT_CLAIM).and_then(Value::as_str))
    {
        src.insert(COMMIT_CLAIM.to_string(), Value::String(commit.to_string()));
    }
    if let Some(url) = run_url {
        src.insert("run_url".to_string(), Value::String(url));
    }
    Value::Object(src)
}

/// The binding a machine token was issued for, at the revision it then had.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineTokenBinding {
    pub id: Uuid,
    pub revision: i64,
}

/// The machine token's claims (W5).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MachineTokenClaims {
    pub iss: String,
    pub aud: String,
    /// `wi:<tenant>:<issuer id>`.
    pub sub: String,
    pub tenant_id: String,
    pub binding: MachineTokenBinding,
    pub jti: String,
    pub iat: i64,
    pub exp: i64,
    pub src: Value,
    pub src_fp: String,
}

/// A workload identity's subject: `wi:<tenant>:<issuer id>`.
pub fn machine_subject(tenant: &TenantId, issuer_id: Uuid) -> String {
    format!("wi:{}:{issuer_id}", tenant.as_str())
}

/// The realm a workload's identity names: none of Keycloak's.
pub const WORKLOAD_REALM: &str = "workload";

/// The workload behind a SEAL session its machine token attested, and behind
/// every run that session starts (W6, W9, W12): the binding at the revision
/// the token named, the issuer, and the source claims (`src`: for GitHub the
/// repository, commit, ref, workflow and run, and the run's URL when the
/// issuer has a template). Recorded on the session, on each run it starts
/// and on each call of theirs waiting for a person; never a token and never
/// a value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkloadInitiator {
    pub binding: MachineTokenBinding,
    pub issuer: Uuid,
    pub src: Value,
}

impl WorkloadInitiator {
    /// The initiator of a verified machine token's claims, for the binding
    /// and issuer it was verified against.
    pub fn of_token(claims: &MachineTokenClaims, issuer: Uuid) -> Self {
        Self {
            binding: claims.binding.clone(),
            issuer,
            src: claims.src.clone(),
        }
    }

    /// The workload's subject in `tenant`, `wi:<tenant>:<issuer id>`: the
    /// sub its session and its runs are recorded under.
    pub fn subject(&self, tenant: &TenantId) -> String {
        machine_subject(tenant, self.issuer)
    }

    /// The workload as a caller under `sub` in `tenant`: no person, no
    /// email, never an operator, in a realm that is none of Keycloak's.
    pub fn identity(&self, sub: &str, tenant: &TenantId) -> crate::domain::iam::UserIdentity {
        crate::domain::iam::UserIdentity {
            sub: sub.to_string(),
            realm_slug: WORKLOAD_REALM.to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: crate::domain::iam::IdentityKind::Workload {
                tenant_id: tenant.clone(),
                binding: self.binding.id,
                issuer: self.issuer,
            },
        }
    }

    /// Whether the workload's run may have its deploy environment: only
    /// when its token said `deploy_environment: true` (Carbon Forge ADR-0229
    /// D1.3, D1.6). A token that said `false`, or said nothing, gives the
    /// run no environment and no publish binding.
    pub fn deploy_environment(&self) -> bool {
        self.src
            .get(DEPLOY_ENVIRONMENT_CLAIM)
            .and_then(Value::as_bool)
            == Some(true)
    }

    /// The commit the run's cut has in its tree's git archive, as its token
    /// said ([`COMMIT_CLAIM`]).
    pub fn commit_sha(&self) -> Option<&str> {
        self.src.get(COMMIT_CLAIM).and_then(Value::as_str)
    }

    /// Whether the workload's run shadows its tree's old CI: its token said
    /// `deploy_environment: false`, an automatic run of a tree that has not
    /// cut over (Carbon Forge ADR-0229 D1.3). Such a run is held to a
    /// proposed run's restrictions. A token that said nothing is no shadow.
    pub fn shadows(&self) -> bool {
        self.src
            .get(DEPLOY_ENVIRONMENT_CLAIM)
            .and_then(Value::as_bool)
            == Some(false)
    }

    /// A source claim as a string, when the token carried one.
    fn src_str(&self, name: &str) -> Option<&str> {
        self.src.get(name).and_then(Value::as_str)
    }

    /// What a person answering the workload's call is shown beside the
    /// call (W9): the binding, the commit and the run's URL, with the
    /// repository and ref they belong to. A claim the token did not carry is
    /// null.
    pub fn card(&self) -> Value {
        json!({
            "binding": {"id": self.binding.id, "revision": self.binding.revision},
            "issuer": self.issuer,
            "repository": self.src_str("repository"),
            "ref": self.src_str("ref"),
            "sha": self.src_str("sha"),
            "run_url": self.src_str("run_url"),
        })
    }
}

/// The shared replay guard: `(issuer, jti)` pairs already exchanged.
#[async_trait]
pub trait SubjectJtiStore: Send + Sync {
    /// Record `(issuer_id, jti)` until `expires_at`. `true` when it was not
    /// yet recorded; `false` when it was (a replay).
    async fn claim(
        &self,
        issuer_id: Uuid,
        jti: &str,
        expires_at: DateTime<Utc>,
    ) -> Result<bool, RepositoryError>;

    /// Delete every pair whose `expires_at` has passed; how many went.
    async fn delete_expired(&self, now: DateTime<Utc>) -> Result<u64, RepositoryError>;
}

/// The replay guard in process: for tests and a node with no database.
#[derive(Default)]
pub struct InMemorySubjectJtiStore {
    seen: parking_lot::Mutex<BTreeMap<(Uuid, String), DateTime<Utc>>>,
}

impl InMemorySubjectJtiStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl SubjectJtiStore for InMemorySubjectJtiStore {
    async fn claim(
        &self,
        issuer_id: Uuid,
        jti: &str,
        expires_at: DateTime<Utc>,
    ) -> Result<bool, RepositoryError> {
        let mut seen = self.seen.lock();
        let key = (issuer_id, jti.to_string());
        if seen.contains_key(&key) {
            return Ok(false);
        }
        seen.insert(key, expires_at);
        Ok(true)
    }

    async fn delete_expired(&self, now: DateTime<Utc>) -> Result<u64, RepositoryError> {
        let mut seen = self.seen.lock();
        let before = seen.len();
        seen.retain(|_, exp| *exp > now);
        Ok((before - seen.len()) as u64)
    }
}

/// The `admin_audit_log.action` of a workload identity's act (W8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkloadAuditAction {
    TokenExchanged,
    ExchangeRefused,
    MachineValueRead,
    MachineValueRefused,
    SessionAttested,
}

impl WorkloadAuditAction {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::TokenExchanged => "identity.token_exchanged",
            Self::ExchangeRefused => "identity.exchange_refused",
            Self::MachineValueRead => "vault.machine_value_read",
            Self::MachineValueRefused => "vault.machine_value_refused",
            Self::SessionAttested => "identity.session_attested",
        }
    }
}

/// One `admin_audit_log` row of a workload identity's act. It never
/// carries a token or a value: only the subject token's fingerprint.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkloadAuditRow {
    /// The workload's subject, `wi:<tenant>:<issuer id>`.
    pub actor_id: String,
    pub action: WorkloadAuditAction,
    /// The binding's target when one was chosen, else the issuer's.
    pub target_resource: String,
    pub after_state: Value,
}

/// Where exchange audit rows are written.
#[async_trait]
pub trait WorkloadAuditLog: Send + Sync {
    async fn append(&self, row: &WorkloadAuditRow) -> Result<(), RepositoryError>;
}

/// The audit log in process: for tests. `fail` makes every write fail.
#[derive(Default)]
pub struct InMemoryWorkloadAuditLog {
    rows: parking_lot::Mutex<Vec<WorkloadAuditRow>>,
    fail: std::sync::atomic::AtomicBool,
}

impl InMemoryWorkloadAuditLog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn rows(&self) -> Vec<WorkloadAuditRow> {
        self.rows.lock().clone()
    }

    pub fn fail_writes(&self, fail: bool) {
        self.fail.store(fail, std::sync::atomic::Ordering::SeqCst);
    }
}

#[async_trait]
impl WorkloadAuditLog for InMemoryWorkloadAuditLog {
    async fn append(&self, row: &WorkloadAuditRow) -> Result<(), RepositoryError> {
        if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(RepositoryError::Database(
                "the audit log refused the write".to_string(),
            ));
        }
        self.rows.lock().push(row.clone());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(pairs: &[(&str, &str)]) -> Vec<u8> {
        url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(pairs)
            .finish()
            .into_bytes()
    }

    const FORM: Option<&str> = Some("application/x-www-form-urlencoded");
    const TENANT: &str = "t-465fa94f-36a6-464b-b82d-88f2bc07b03e";

    fn good() -> Vec<(&'static str, &'static str)> {
        vec![
            ("grant_type", GRANT_TYPE_TOKEN_EXCHANGE),
            ("subject_token", "a.b.c"),
            ("subject_token_type", TOKEN_TYPE_JWT),
            ("audience", TENANT),
        ]
    }

    fn reason(r: Result<ExchangeRequest, ExchangeRefusal>) -> &'static str {
        r.err().map(|e| e.reason.code()).unwrap_or("accepted")
    }

    #[test]
    fn the_exchange_form_takes_exactly_its_parameters() {
        let ok = parse_exchange_form(FORM, &form(&good())).unwrap();
        assert_eq!(ok.audience.as_str(), TENANT);
        assert_eq!(ok.binding, None);

        let mut scoped = good();
        scoped.push(("scope", "binding:deploy"));
        scoped.push(("requested_token_type", TOKEN_TYPE_ACCESS_TOKEN));
        let ok = parse_exchange_form(FORM, &form(&scoped)).unwrap();
        assert_eq!(ok.binding.as_deref(), Some("deploy"));

        let mut id_token = good();
        id_token[2] = ("subject_token_type", TOKEN_TYPE_ID_TOKEN);
        assert_eq!(
            reason(parse_exchange_form(FORM, &form(&id_token))),
            "accepted"
        );

        assert_eq!(
            reason(parse_exchange_form(
                Some("application/json"),
                &form(&good())
            )),
            "exchange_malformed"
        );
        for drop in 0..4 {
            let mut missing = good();
            missing.remove(drop);
            assert_eq!(
                reason(parse_exchange_form(FORM, &form(&missing))),
                "exchange_malformed",
                "without {:?}",
                good()[drop].0
            );
        }
        let mut extra = good();
        extra.push(("actor_token", "x"));
        assert_eq!(
            reason(parse_exchange_form(FORM, &form(&extra))),
            "exchange_malformed"
        );
        let mut twice = good();
        twice.push(("audience", TENANT));
        assert_eq!(
            reason(parse_exchange_form(FORM, &form(&twice))),
            "exchange_malformed"
        );
        let mut bad_scope = good();
        bad_scope.push(("scope", "openid"));
        assert_eq!(
            reason(parse_exchange_form(FORM, &form(&bad_scope))),
            "exchange_malformed"
        );
        let mut bad_tenant = good();
        bad_tenant[3] = ("audience", "aegis-system");
        assert_eq!(
            reason(parse_exchange_form(FORM, &form(&bad_tenant))),
            "exchange_malformed"
        );

        let mut saml = good();
        saml[2] = (
            "subject_token_type",
            "urn:ietf:params:oauth:token-type:saml2",
        );
        assert_eq!(
            reason(parse_exchange_form(FORM, &form(&saml))),
            "unsupported_token_type"
        );
        let mut refresh = good();
        refresh.push((
            "requested_token_type",
            "urn:ietf:params:oauth:token-type:refresh_token",
        ));
        assert_eq!(
            reason(parse_exchange_form(FORM, &form(&refresh))),
            "unsupported_token_type"
        );
    }

    #[test]
    fn each_refusal_has_its_status_error_and_sentence_and_names_no_record() {
        use RefusalReason::*;
        let all = [
            ExchangeMalformed,
            UnsupportedTokenType,
            IssuerNotTrusted,
            TokenSignatureInvalid,
            TokenAudienceMismatch,
            TokenExpired,
            TokenNotYetValid,
            TokenLifetimeTooLong,
            TokenMissingJti,
            TokenReplayed,
            NoBindingMatches,
            BindingDisabled,
            PullRequestRefRefused,
            BindingAmbiguous,
            RateLimited,
            IssuerKeysUnavailable,
            ExchangeUnavailable,
        ];
        for r in all {
            assert!(!r.sentence().contains("ADR"), "{r:?}");
            let expected = match r {
                ExchangeMalformed | UnsupportedTokenType => (400, "invalid_request"),
                BindingAmbiguous => (400, "invalid_scope"),
                RateLimited => (429, "slow_down"),
                IssuerKeysUnavailable | ExchangeUnavailable => (503, "temporarily_unavailable"),
                _ => (400, "invalid_grant"),
            };
            assert_eq!((r.status(), r.error()), expected, "{r:?}");
        }
    }

    #[test]
    fn a_disabled_binding_is_named_and_spends_nothing_of_the_callers_budget() {
        assert!(!RefusalReason::BindingDisabled.counts_against_client());
        assert!(RefusalReason::NoBindingMatches.counts_against_client());
        assert_eq!(
            ExchangeRefusal::binding_disabled("ci").description,
            "The binding ci that matches this token is disabled. A tenant admin enables it again to resume this workload's runs."
        );
    }

    #[test]
    fn a_run_url_fills_its_placeholders_or_is_left_out() {
        let claims: Map<String, Value> = serde_json::from_value(json!({
            "repository": "acme/app", "run_id": "42", "attempt": 3
        }))
        .unwrap();
        assert_eq!(
            run_url(
                "https://github.com/{repository}/actions/runs/{run_id}",
                &claims
            )
            .as_deref(),
            Some("https://github.com/acme/app/actions/runs/42")
        );
        assert_eq!(run_url("https://x.example/{missing}", &claims), None);
        assert_eq!(
            run_url("https://x.example/{attempt}", &claims).as_deref(),
            Some("https://x.example/3")
        );
    }

    /// zaru ITEM-1436 (Carbon Forge ADR-0229 D1.3, D1.6): a Carbon Forge
    /// run's `deploy_environment` is kept in `src` as the boolean it is,
    /// beside its run event and migration state, and its initiator has a
    /// deploy environment only when the claim says true.
    #[test]
    fn a_carbon_runs_deploy_environment_claim_is_kept_in_its_source() {
        let sub = "carbon-forge:instance:i:workspace:w:tree:t:pipeline:deploy";
        let binding: BindingSpec = serde_json::from_value(json!({
            "name": "pipelines",
            "claim_matches": { "sub": sub },
            "profile": Uuid::new_v4(),
            "security_context": "zaru-pro",
        }))
        .unwrap();
        let initiator = |flag: Option<bool>| {
            let mut claims = Map::new();
            claims.insert("iss".into(), json!("https://carbonforge.dev"));
            claims.insert("sub".into(), json!(sub));
            claims.insert("run_event".into(), json!("cut.taken"));
            claims.insert("migration_state".into(), json!("shadowing"));
            if let Some(flag) = flag {
                claims.insert(DEPLOY_ENVIRONMENT_CLAIM.into(), json!(flag));
            }
            WorkloadInitiator {
                binding: MachineTokenBinding {
                    id: Uuid::new_v4(),
                    revision: 1,
                },
                issuer: Uuid::new_v4(),
                src: source_snapshot(IssuerKind::Generic, &claims, &binding, None),
            }
        };
        let shadow = initiator(Some(false));
        assert_eq!(shadow.src[DEPLOY_ENVIRONMENT_CLAIM], json!(false));
        assert_eq!(shadow.src["run_event"], "cut.taken");
        assert_eq!(shadow.src["migration_state"], "shadowing");
        assert!(!shadow.deploy_environment());
        assert!(initiator(Some(true)).deploy_environment());
        let silent = initiator(None);
        assert!(silent.src.get(DEPLOY_ENVIRONMENT_CLAIM).is_none());
        assert!(!silent.deploy_environment());
    }

    /// zaru ITEM-2025: the commit a Carbon Forge run's cut has in its tree's
    /// archive is kept in `src` as signed, and no other kind of issuer's is.
    #[test]
    fn a_carbon_runs_commit_claim_is_kept_in_its_source() {
        let commit = "89abcdef0123456789abcdef0123456789abcdef";
        let sub = "carbon-forge:instance:i:workspace:w:tree:t:pipeline:deploy";
        let binding: BindingSpec = serde_json::from_value(json!({
            "name": "pipelines",
            "claim_matches": { "sub": sub },
            "profile": Uuid::new_v4(),
            "security_context": "zaru-pro",
        }))
        .unwrap();
        let commit_of = |kind: IssuerKind, claim: Option<Value>| {
            let mut claims = Map::new();
            claims.insert("iss".into(), json!("https://carbonforge.dev"));
            claims.insert("sub".into(), json!(sub));
            if let Some(claim) = claim {
                claims.insert("commit_sha".into(), claim);
            }
            WorkloadInitiator {
                binding: MachineTokenBinding {
                    id: Uuid::new_v4(),
                    revision: 1,
                },
                issuer: Uuid::new_v4(),
                src: source_snapshot(kind, &claims, &binding, None),
            }
            .commit_sha()
            .map(str::to_string)
        };
        let kept = commit_of(IssuerKind::Generic, Some(json!(commit)));
        assert_eq!(kept.as_deref(), Some(commit));
        assert_eq!(commit_of(IssuerKind::Github, Some(json!(commit))), None);
        assert_eq!(commit_of(IssuerKind::Generic, Some(json!(7))), None);
        assert_eq!(commit_of(IssuerKind::Generic, None), None);
    }
}

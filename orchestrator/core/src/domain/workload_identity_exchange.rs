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

    /// Whether the same exchange, sent again with nothing changed, can
    /// succeed (AEGIS ADR-173, Update `retryable-2026-12-23`, X2): a rate
    /// limit, or a part of the exchange that did not answer.
    pub fn retryable(&self) -> bool {
        matches!(
            self,
            Self::RateLimited | Self::IssuerKeysUnavailable | Self::ExchangeUnavailable
        )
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

    /// RFC 6749's error body plus the stable `reason`, and whether the same
    /// call can succeed later.
    pub fn body(&self) -> Value {
        json!({
            "error": self.reason.error(),
            "error_description": self.description,
            "reason": self.reason.code(),
            "retryable": self.reason.retryable(),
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
const GITHUB_CONTEXT_CLAIMS: [&str; 7] = [
    "repository",
    "sha",
    "ref",
    "workflow_ref",
    "run_id",
    "event_name",
    REF_PROTECTED_CLAIM,
];

/// The GitLab claims a session's attest row carries beside those matched:
/// what started the pipeline, and the ref it runs on.
const GITLAB_CONTEXT_CLAIMS: [&str; 3] = ["pipeline_source", "ref_path", REF_PROTECTED_CLAIM];

/// The claim GitHub and GitLab sign saying whether the run's ref is
/// protected there.
const REF_PROTECTED_CLAIM: &str = "ref_protected";

/// Kept in `src`, as a boolean no claim of a token is kept as: the binding
/// itself names the one branch the run is on.
const BRANCH_NAMED_BY_BINDING: &str = "branch_named_by_binding";

/// The prefix of a branch's full ref; a tag's and a pull request's differ.
const BRANCH_REF_PREFIX: &str = "refs/heads/";

/// The events on which GitHub and GitLab start a run by themselves, with the
/// files of the branch it is on.
const PUSH_OR_SCHEDULE: [&str; 2] = ["push", "schedule"];

/// The Carbon Forge pipeline run's context a session's attest row carries
/// beside the claims matched (Carbon Forge ADR-0229, zaru ITEM-1458): the
/// run's event, its cut or its lane, whose pipeline file it runs and its
/// tree's migration state, and who started it (aa ITEM-299;
/// [`WorkloadInitiator::starter`]). Any other generic issuer's token carries
/// none of them, and its `src` is unchanged.
const CARBON_CONTEXT_CLAIMS: [&str; 12] = [
    "run_event",
    "run_cut",
    "lane",
    "pipeline_from",
    "migration_state",
    "started_as",
    "started_by",
    "started_by_iss",
    "started_by_sub",
    "seat_id",
    "seat",
    "seat_session",
];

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

/// The claim a Carbon Forge pipeline run's token carries saying where the
/// run's files come from: `trunk`, or `lane` for files not landed. Kept in
/// `src` beside the run's event.
const RUN_ON_CLAIM: &str = "run_on";

/// The claim a pipeline run's token carries when its files are a fork's. Kept
/// in `src` as the boolean it is.
pub const FROM_FORK_CLAIM: &str = "from_fork";

/// The events on which Carbon Forge starts a pipeline run by itself, with the
/// input its pipeline file holds. Not among them: `manual`, whose inputs a
/// person gives; `lane.updated`, on files not landed; `cut.prepared`, on a
/// cut nobody approved yet; and `pipeline.concluded`, whose claims do not say
/// how the first run of its chain started.
const STARTED_BY_ITSELF_EVENTS: [&str; 3] = ["lane.landed", "cut.taken", "schedule"];

/// Whether `binding` itself names the branch a GitHub or GitLab token of
/// `claims`, which it matches, is for: GitHub's `ref`; GitLab's `ref_path`,
/// or its default `sub`, which ends in the branch.
fn binding_names_the_branch(
    kind: IssuerKind,
    claims: &Map<String, Value>,
    binding: &BindingSpec,
) -> bool {
    match kind {
        IssuerKind::Github => binding.claim_matches.contains_key("ref"),
        IssuerKind::Generic => {
            binding.claim_matches.contains_key("ref_path")
                || claims
                    .get("ref_path")
                    .and_then(Value::as_str)
                    .and_then(|path| path.strip_prefix(BRANCH_REF_PREFIX))
                    .zip(binding.claim_matches.get("sub"))
                    .is_some_and(|(branch, sub)| {
                        sub.ends_with(&format!(":ref_type:branch:ref:{branch}"))
                    })
        }
    }
}

/// The `src` snapshot of a subject token: its `iss` and `sub`, the claims
/// the binding matched, for GitHub and GitLab the run's context and whether
/// the binding names its branch, for Carbon Forge the pipeline run's context,
/// its `deploy_environment` and `commit_sha` when it carries them, and the
/// run's URL.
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
    let of_gitlab = claims.get("iss").and_then(Value::as_str)
        == Some(crate::domain::workload_identity::GITLAB_ISSUER);
    let context: &[&str] = match kind {
        IssuerKind::Github => &GITHUB_CONTEXT_CLAIMS,
        IssuerKind::Generic if of_gitlab => &GITLAB_CONTEXT_CLAIMS,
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
    if kind == IssuerKind::Github || of_gitlab {
        // GitLab's documentation leaves open whether it is a string.
        if let Some(protected) = claims.get(REF_PROTECTED_CLAIM).and_then(Value::as_bool) {
            src.insert(
                REF_PROTECTED_CLAIM.to_string(),
                Value::String(protected.to_string()),
            );
        }
        if binding_names_the_branch(kind, claims, binding) {
            src.insert(BRANCH_NAMED_BY_BINDING.to_string(), Value::Bool(true));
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
    if let Some(flag) = claims.get(FROM_FORK_CLAIM).and_then(Value::as_bool) {
        src.insert(FROM_FORK_CLAIM.to_string(), Value::Bool(flag));
    }
    if let Some(run_on) = claims.get(RUN_ON_CLAIM).and_then(claim_string) {
        src.insert(RUN_ON_CLAIM.to_string(), Value::String(run_on));
    }
    if let Some(url) = run_url {
        src.insert("run_url".to_string(), Value::String(url));
    }
    Value::Object(src)
}

/// Take the person's id out of a snapshot when its issuer is none of
/// `issuers`, where this deployment's own people sign in (aa ITEM-299): an id
/// another service gave can equal the id of somebody else here. The run then
/// does not name its person. The issuer it did name stays.
pub fn forget_unknown_person(src: &mut Value, issuers: &[String]) {
    let Some(claims) = src.as_object_mut() else {
        return;
    };
    let known = claims
        .get("started_by_iss")
        .and_then(Value::as_str)
        .is_some_and(|issuer| issuers.iter().any(|known| known == issuer));
    if !known {
        claims.remove("started_by_sub");
    }
}

/// What started a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StarterKind {
    /// A person, themselves.
    Person,
    /// An agent, for a person.
    Agent,
    /// An event of the run's tree: a landing, a cut or a schedule.
    Event,
    /// A workload whose token does not say who started it.
    Workload,
    /// The run's record does not say.
    Unrecorded,
}

/// The seat an agent held when it started a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StarterSeat {
    pub id: String,
    pub name: Option<String>,
    pub session: Option<String>,
}

/// Who started a run (aa ITEM-299), from what its starter's verified token
/// said and never from the run's input. `seat` is `None` for a starter that
/// held none; only for [`StarterKind::Workload`] and
/// [`StarterKind::Unrecorded`] is it not known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunStarter {
    pub kind: StarterKind,
    /// The person's user id, when the token named one.
    pub person: Option<String>,
    /// The person's Carbon Forge user id, for a pipeline's run.
    pub carbon_user: Option<String>,
    pub seat: Option<StarterSeat>,
}

impl RunStarter {
    /// The starter a run's record names: what its workload's token said, or
    /// the person who started it directly, whose sign-in names no seat. A
    /// record that holds a workload's subject alone names no person.
    pub fn of_record(
        workload: Option<&WorkloadInitiator>,
        subject: Option<&str>,
        identity_kind: Option<&crate::domain::iam::IdentityKind>,
    ) -> Self {
        if let Some(workload) = workload {
            return workload.starter();
        }
        let by_workload = matches!(
            identity_kind,
            Some(crate::domain::iam::IdentityKind::Workload { .. })
        );
        let (kind, person) = match subject {
            Some(sub) if by_workload || sub.starts_with(MACHINE_SUBJECT_PREFIX) => {
                (StarterKind::Workload, None)
            }
            Some(sub) => (StarterKind::Person, Some(sub.to_string())),
            None => (StarterKind::Unrecorded, None),
        };
        Self {
            kind,
            person,
            carbon_user: None,
            seat: None,
        }
    }
}

impl std::fmt::Display for RunStarter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let person = match (&self.person, &self.carbon_user) {
            (Some(person), _) => format!("the person {person}"),
            (None, Some(user)) => format!("the Carbon Forge user {user}"),
            (None, None) => "a person it does not name".to_string(),
        };
        match (self.kind, &self.seat) {
            (StarterKind::Person, _) => write!(f, "{person}"),
            (StarterKind::Agent, Some(seat)) => write!(
                f,
                "an agent in the seat {}, for {person}",
                seat.name.as_deref().unwrap_or(&seat.id)
            ),
            (StarterKind::Agent, None) => write!(f, "an agent with no seat, for {person}"),
            (StarterKind::Event, _) => write!(f, "an event of its tree, no person"),
            (StarterKind::Workload, _) => write!(f, "a workload that does not say for whom"),
            (StarterKind::Unrecorded, _) => write!(f, "not recorded"),
        }
    }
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

/// What every workload identity's subject begins with, and no person's.
const MACHINE_SUBJECT_PREFIX: &str = "wi:";

/// A workload identity's subject: `wi:<tenant>:<issuer id>`.
pub fn machine_subject(tenant: &TenantId, issuer_id: Uuid) -> String {
    format!("{MACHINE_SUBJECT_PREFIX}{}:{issuer_id}", tenant.as_str())
}

/// Whether `sub` is the subject of a workload of `tenant`
/// ([`machine_subject`]), which is no person and no member of a team.
pub fn is_machine_subject(tenant: &TenantId, sub: &str) -> bool {
    sub.strip_prefix("wi:")
        .and_then(|rest| rest.strip_prefix(tenant.as_str()))
        .and_then(|rest| rest.strip_prefix(':'))
        .is_some_and(|issuer| Uuid::parse_str(issuer).is_ok())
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

/// The part of a Carbon Forge workload's subject that names the pipeline;
/// what stands before it names the tree and its workspace.
const PIPELINE_OF_SUBJECT: &str = ":pipeline:";

/// Where the files of a Carbon Forge pipeline run come from, as its token
/// signed it ([`WorkloadInitiator::signed_origin`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignedOrigin {
    /// The trunk, or a cut that is taken.
    Trunk,
    /// A cut that is prepared and not taken.
    Candidate,
    /// A lane: files that have not landed.
    Lane,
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

    /// Whether the run's files are a fork's, as its token said; `None` when it
    /// did not say.
    pub fn signed_from_fork(&self) -> Option<bool> {
        self.src.get(FROM_FORK_CLAIM).and_then(Value::as_bool)
    }

    /// Whether Carbon Forge signed that the run is on a lane and that its
    /// files are no fork's.
    pub fn on_a_lane_of_no_fork(&self) -> bool {
        self.signed_tree().is_some()
            && self.src_str(RUN_ON_CLAIM) == Some("lane")
            && self.signed_from_fork() == Some(false)
    }

    /// Who started the workload's run, as its token named them (aa ITEM-299).
    pub fn starter(&self) -> RunStarter {
        let text = |name: &str| self.src_str(name).map(str::to_string);
        let kind = match self.src_str("started_as") {
            Some("person") => StarterKind::Person,
            Some("agent") => StarterKind::Agent,
            Some("event") => StarterKind::Event,
            _ => StarterKind::Workload,
        };
        RunStarter {
            kind,
            person: text("started_by_sub"),
            carbon_user: text("started_by"),
            seat: text("seat_id").map(|id| StarterSeat {
                id,
                name: text("seat"),
                session: text("seat_session"),
            }),
        }
    }

    /// The cut the run was started on, as its token signed it; `None` when
    /// the token named none.
    pub fn cut(&self) -> Option<&str> {
        self.src_str("run_cut")
    }

    /// The tree whose pipeline the run is, with its workspace, as Carbon
    /// Forge's token names it in its subject; `None` for any other issuer.
    pub fn signed_tree(&self) -> Option<&str> {
        if self.src_str("iss") != Some(crate::domain::workload_identity::CARBON_FORGE_ISSUER) {
            return None;
        }
        self.src_str("sub")?
            .split_once(PIPELINE_OF_SUBJECT)
            .map(|(tree, _)| tree)
            .filter(|tree| tree.contains(":tree:"))
    }

    /// Where the run's files come from, by its token alone; never by the
    /// run's input, which any starter writes. A run that another run starts
    /// keeps that run's workload, and so its origin. `None` when the token
    /// does not say it, and for any other issuer.
    pub fn signed_origin(&self) -> Option<SignedOrigin> {
        self.signed_tree()?;
        let event = self.src_str("run_event")?;
        match self.src_str(RUN_ON_CLAIM)? {
            "lane" => Some(SignedOrigin::Lane),
            "trunk" if event == crate::domain::execution_token::CUT_PREPARED_EVENT => {
                Some(SignedOrigin::Candidate)
            }
            "trunk" if event == "manual" || STARTED_BY_ITSELF_EVENTS.contains(&event) => {
                Some(SignedOrigin::Trunk)
            }
            _ => None,
        }
    }

    /// The lane a lane's run is on, as its token names it; `None` for a run
    /// that is not a lane's, by [`Self::signed_origin`].
    pub fn signed_lane(&self) -> Option<&str> {
        match self.signed_origin()? {
            SignedOrigin::Lane => self.src_str("lane"),
            SignedOrigin::Trunk | SignedOrigin::Candidate => None,
        }
    }

    /// Whether the pipeline file the run follows is its lane's own version
    /// and not the trunk's, as its token says.
    pub fn runs_a_lanes_own_file(&self) -> bool {
        self.signed_tree().is_some() && self.src_str("pipeline_from") == Some("lane")
    }

    /// Whether a person or their agent started the run by hand and its token
    /// does not name the person.
    pub fn hides_its_person(&self) -> bool {
        self.src_str("run_event") == Some("manual") && self.src_str("started_by_sub").is_none()
    }

    /// Whether the run's own CI signed that it started by itself from landed
    /// files, so that its input is what was landed (AEGIS ADR-164, zaru
    /// Q-127): Carbon Forge on the trunk; GitHub or GitLab on a push to a
    /// branch, or on a schedule, where the branch is protected or is the one
    /// the binding names. A claim the token did not carry says no, and so
    /// does any other issuer.
    pub fn started_by_itself_from_landed_files(&self) -> bool {
        use crate::domain::workload_identity::{
            CARBON_FORGE_ISSUER, GITHUB_ACTIONS_ISSUER, GITLAB_ISSUER,
        };
        match self.src_str("iss") {
            Some(CARBON_FORGE_ISSUER) => {
                self.src_str(RUN_ON_CLAIM) == Some("trunk")
                    && self
                        .src_str("run_event")
                        .is_some_and(|event| STARTED_BY_ITSELF_EVENTS.contains(&event))
            }
            Some(GITHUB_ACTIONS_ISSUER) => self.pushed_or_scheduled("event_name", "ref"),
            Some(GITLAB_ISSUER) => self.pushed_or_scheduled("pipeline_source", "ref_path"),
            _ => false,
        }
    }

    /// Whether the claim `event` says a push or a schedule, and the claim
    /// `git_ref` a branch that is protected or that the binding names.
    fn pushed_or_scheduled(&self, event: &str, git_ref: &str) -> bool {
        self.src_str(event)
            .is_some_and(|event| PUSH_OR_SCHEDULE.contains(&event))
            && self
                .src_str(git_ref)
                .is_some_and(|git_ref| git_ref.starts_with(BRANCH_REF_PREFIX))
            && (self.src_str(REF_PROTECTED_CLAIM) == Some("true")
                || self
                    .src
                    .get(BRANCH_NAMED_BY_BINDING)
                    .and_then(Value::as_bool)
                    == Some(true))
    }

    /// Whether the workload's run carries a lane's code, which nobody has
    /// reviewed (Carbon Forge ADR-0217, Update of 2026-12-23, C4): its token
    /// said `run_on: lane`, or it is a Carbon Forge pipeline's and did not
    /// say `trunk`. Another issuer's token carries none.
    pub fn carries_lane_code(&self) -> bool {
        match self.src_str(RUN_ON_CLAIM) {
            Some("trunk") => false,
            Some("lane") => true,
            _ => {
                self.src_str("run_event").is_some()
                    || self.src_str("sub").is_some_and(|sub| {
                        sub.starts_with("carbon-forge:instance:") && sub.contains(":pipeline:")
                    })
            }
        }
    }

    /// A source claim as a string, when the token carried one.
    fn src_str(&self, name: &str) -> Option<&str> {
        self.src.get(name).and_then(Value::as_str)
    }

    /// What a person answering the workload's call is shown beside the
    /// call (W9): the binding, the commit and the run's URL, with the
    /// repository and ref they belong to, and who started the run. A claim the token did not carry is
    /// null.
    pub fn card(&self) -> Value {
        json!({
            "binding": {"id": self.binding.id, "revision": self.binding.revision},
            "issuer": self.issuer,
            "repository": self.src_str("repository"),
            "ref": self.src_str("ref"),
            "sha": self.src_str("sha"),
            "run_url": self.src_str("run_url"),
            "started_by": self.starter(),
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

    /// Forget `(issuer_id, jti)`, for the call that recorded it and answered
    /// no token for it.
    async fn release(&self, issuer_id: Uuid, jti: &str) -> Result<(), RepositoryError>;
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

    async fn release(&self, issuer_id: Uuid, jti: &str) -> Result<(), RepositoryError> {
        self.seen.lock().remove(&(issuer_id, jti.to_string()));
        Ok(())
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
    const TENANT: &str = "t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d";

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

    /// AEGIS ADR-164 (zaru Q-127): a Carbon Forge run's `run_on` is kept
    /// beside its event, and the two say whether it started by itself from
    /// landed files.
    #[test]
    fn a_carbon_runs_event_and_place_say_whether_it_started_by_itself() {
        let sub = "carbon-forge:instance:i:workspace:w:tree:t:pipeline:deploy";
        let binding: BindingSpec = serde_json::from_value(json!({
            "name": "pipelines",
            "claim_matches": { "sub": sub },
            "profile": Uuid::new_v4(),
            "security_context": "zaru-pro",
        }))
        .unwrap();
        let initiator = |event: &str, run_on: &str| {
            let mut claims = Map::new();
            claims.insert("iss".into(), json!("https://carbonforge.dev"));
            claims.insert("sub".into(), json!(sub));
            claims.insert("run_event".into(), json!(event));
            claims.insert("run_on".into(), json!(run_on));
            WorkloadInitiator {
                binding: MachineTokenBinding {
                    id: Uuid::new_v4(),
                    revision: 1,
                },
                issuer: Uuid::new_v4(),
                src: source_snapshot(IssuerKind::Generic, &claims, &binding, None),
            }
        };
        let landed = initiator("lane.landed", "trunk");
        assert_eq!(landed.src["run_on"], "trunk");
        assert!(landed.started_by_itself_from_landed_files());
        assert!(!initiator("manual", "trunk").started_by_itself_from_landed_files());
        assert!(!initiator("lane.updated", "lane").started_by_itself_from_landed_files());
    }

    /// AEGIS ADR-050 E10: where a run's files come from is read from its
    /// token's claims, and a claim that is missing says nothing.
    #[test]
    fn a_runs_origin_is_what_its_token_signed() {
        let tree = "carbon-forge:instance:i:workspace:w:tree:t";
        let run = |claims: Value| {
            let mut src = json!({
                "iss": "https://carbonforge.dev",
                "sub": format!("{tree}:pipeline:ci"),
                "run_on": "trunk",
                "run_event": "lane.landed",
            });
            for (name, value) in claims.as_object().expect("claims") {
                src[name.as_str()] = value.clone();
            }
            WorkloadInitiator {
                binding: MachineTokenBinding {
                    id: Uuid::new_v4(),
                    revision: 1,
                },
                issuer: Uuid::new_v4(),
                src,
            }
        };
        assert_eq!(run(json!({})).signed_tree(), Some(tree));
        let trunk = Some(SignedOrigin::Trunk);
        let candidate = Some(SignedOrigin::Candidate);
        let lane = Some(SignedOrigin::Lane);
        for (claims, origin) in [
            (json!({}), trunk),
            (json!({ "run_event": "cut.taken" }), trunk),
            (json!({ "run_event": "schedule" }), trunk),
            (json!({ "run_event": "manual" }), trunk),
            (json!({ "run_event": "cut.prepared" }), candidate),
            (json!({ "run_on": "lane" }), lane),
            (json!({ "run_event": "pipeline.concluded" }), None),
            (json!({ "run_on": null }), None),
            (json!({ "run_event": null }), None),
            (json!({ "sub": tree }), None),
            (json!({ "iss": "https://ci.example.com" }), None),
        ] {
            assert_eq!(run(claims.clone()).signed_origin(), origin, "{claims}");
        }
    }

    /// AEGIS ADR-050 E10: the lane a Carbon Forge run is on, and whether its
    /// pipeline file is that lane's own, are kept in `src` by a binding that
    /// matches its `sub` alone. Another issuer's claims of those names say
    /// nothing.
    #[test]
    fn a_runs_lane_and_whose_file_it_runs_are_kept_in_its_source() {
        let sub = "carbon-forge:instance:i:workspace:w:tree:t:pipeline:ci";
        let binding: BindingSpec = serde_json::from_value(json!({
            "name": "pipelines",
            "claim_matches": { "sub": sub },
            "profile": Uuid::new_v4(),
            "security_context": "zaru-pro",
        }))
        .unwrap();
        let run = |iss: &str, run_on: &str, file: &str| {
            let mut claims = Map::new();
            claims.insert("iss".into(), json!(iss));
            claims.insert("sub".into(), json!(sub));
            claims.insert("run_event".into(), json!("manual"));
            claims.insert("run_on".into(), json!(run_on));
            claims.insert("lane".into(), json!("feat/x"));
            claims.insert("pipeline_from".into(), json!(file));
            WorkloadInitiator {
                binding: MachineTokenBinding {
                    id: Uuid::new_v4(),
                    revision: 1,
                },
                issuer: Uuid::new_v4(),
                src: source_snapshot(IssuerKind::Generic, &claims, &binding, None),
            }
        };
        let forge = "https://carbonforge.dev";
        let own_file = run(forge, "lane", "lane");
        assert_eq!(own_file.signed_lane(), Some("feat/x"));
        assert!(own_file.runs_a_lanes_own_file());
        let trunks_file = run(forge, "lane", "trunk");
        assert_eq!(trunks_file.signed_lane(), Some("feat/x"));
        assert!(!trunks_file.runs_a_lanes_own_file());
        assert_eq!(run(forge, "trunk", "trunk").signed_lane(), None);
        let other = run("https://ci.example.com", "lane", "lane");
        assert_eq!(other.signed_lane(), None);
        assert!(!other.runs_a_lanes_own_file());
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

    /// Carbon Forge ADR-0217, Update of 2026-12-23, C4: the
    /// `run_on` of a Carbon Forge run's token is kept in `src` by a binding
    /// that matches its `sub` alone.
    #[test]
    fn a_carbon_runs_run_on_claim_is_kept_in_its_source() {
        let sub = "carbon-forge:instance:i:workspace:w:tree:t:pipeline:ci";
        let binding: BindingSpec = serde_json::from_value(json!({
            "name": "pipelines",
            "claim_matches": { "sub": sub },
            "profile": Uuid::new_v4(),
            "security_context": "zaru-pro",
        }))
        .unwrap();
        for on in ["lane", "trunk"] {
            let mut claims = Map::new();
            claims.insert("iss".into(), json!("https://carbonforge.dev"));
            claims.insert("sub".into(), json!(sub));
            claims.insert("run_on".into(), json!(on));
            let src = source_snapshot(IssuerKind::Generic, &claims, &binding, None);
            assert_eq!(src["run_on"], on);
        }
    }

    /// The same Update, C4: a Carbon pipeline token that does not say
    /// `trunk` is a lane's; an archive push and another issuer's job carry
    /// no lane code.
    #[test]
    fn a_workload_carries_lane_code_unless_its_token_says_trunk() {
        let carries = |src: Value| {
            WorkloadInitiator {
                binding: MachineTokenBinding {
                    id: Uuid::new_v4(),
                    revision: 1,
                },
                issuer: Uuid::new_v4(),
                src,
            }
            .carries_lane_code()
        };
        let pipeline = "carbon-forge:instance:i:workspace:w:tree:t:pipeline:ci";
        assert!(carries(json!({ "sub": pipeline, "run_on": "lane" })));
        assert!(!carries(json!({ "sub": pipeline, "run_on": "trunk" })));
        assert!(carries(json!({ "sub": pipeline })));
        assert!(carries(json!({ "sub": pipeline, "run_on": "Trunk" })));
        assert!(carries(json!({ "run_event": "manual" })));
        let push = "carbon-forge:instance:i:workspace:w:tree:t:archive-push";
        assert!(!carries(json!({ "sub": push })));
        assert!(!carries(
            json!({ "sub": "repo:acme/app:ref:refs/heads/main" })
        ));
    }

    /// aa ITEM-299: a Carbon Forge run's token names who started it, and the
    /// run keeps it: the person, and the seat of an agent that held one. A
    /// run of an agent with no seat says so, and a token that names no
    /// starter is read as a workload's and never as "no seat".
    #[test]
    fn a_carbon_runs_starter_is_kept_and_read() {
        let binding: BindingSpec = serde_json::from_value(json!({
            "name": "pipelines",
            "claim_matches": { "sub": "carbon" },
            "profile": Uuid::new_v4(),
            "security_context": "zaru-pro",
        }))
        .unwrap();
        let run = |extra: Value| {
            let mut claims = Map::new();
            claims.insert("iss".into(), json!("https://carbonforge.dev"));
            claims.insert("sub".into(), json!("carbon"));
            claims.insert("run_event".into(), json!("manual"));
            for (name, value) in extra.as_object().expect("claims") {
                claims.insert(name.clone(), value.clone());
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
        let seated = run(json!({
            "started_as": "agent",
            "started_by": "carbon-user",
            "started_by_iss": "https://auth.example.test/realms/r",
            "started_by_sub": "person-1",
            "seat_id": "seat-id",
            "seat": "SEAT-3 fleet",
            "seat_session": "session-1",
            "run_cut": "v1.2.0",
        }));
        assert_eq!(seated.cut(), Some("v1.2.0"));
        assert_eq!(
            json!(seated.starter()),
            json!({
                "kind": "agent",
                "person": "person-1",
                "carbon_user": "carbon-user",
                "seat": { "id": "seat-id", "name": "SEAT-3 fleet", "session": "session-1" },
            })
        );
        assert_eq!(seated.card()["started_by"], json!(seated.starter()));
        assert!(seated.starter().to_string().contains("SEAT-3 fleet"));
        assert!(!seated.hides_its_person());

        let seatless = run(json!({ "started_as": "agent", "started_by_sub": "person-1" }));
        assert_eq!(seatless.starter().seat, None);
        assert!(seatless.starter().to_string().contains("no seat"));

        let event = run(json!({ "started_as": "event", "run_event": "cut.taken" }));
        assert_eq!(event.starter().kind, StarterKind::Event);
        assert_eq!(event.starter().person, None);
        assert!(!event.hides_its_person());

        let silent = run(json!({}));
        assert_eq!(silent.cut(), None);
        assert_eq!(silent.starter().kind, StarterKind::Workload);
        assert!(!silent.starter().to_string().contains("no seat"));
        assert!(silent.hides_its_person());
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

    /// DEC-117 clause 10: a run keeps what its token said of its files being
    /// a fork's.
    #[test]
    fn a_carbon_runs_fork_claim_is_kept_and_read() {
        let binding: BindingSpec = serde_json::from_value(json!({
            "name": "pipelines",
            "claim_matches": { "sub": "carbon" },
            "profile": Uuid::new_v4(),
            "security_context": "zaru-pro",
        }))
        .unwrap();
        for claim in [None, Some(false), Some(true)] {
            let mut claims = Map::new();
            claims.insert("iss".into(), json!("https://carbonforge.dev"));
            claims.insert("sub".into(), json!("carbon"));
            if let Some(claim) = claim {
                claims.insert(FROM_FORK_CLAIM.into(), json!(claim));
            }
            let initiator = WorkloadInitiator {
                binding: MachineTokenBinding {
                    id: Uuid::new_v4(),
                    revision: 1,
                },
                issuer: Uuid::new_v4(),
                src: source_snapshot(IssuerKind::Generic, &claims, &binding, None),
            };
            assert_eq!(initiator.signed_from_fork(), claim);
        }
    }
}

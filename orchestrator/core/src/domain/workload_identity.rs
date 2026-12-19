// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The workload identity registry (AEGIS ADR-164 W1, W1a, W2)
//!
//! A tenant trusts an OIDC **issuer** (GitHub Actions, Carbon Forge, a
//! GitLab) and registers **bindings** under it: the claims a token of that
//! issuer must carry, and the profile, security context and vault paths an
//! identity matching them acts through. Both are tenant data, changed only
//! by the approval-gated `aegis.identity.*` tools; every change is written
//! with one `admin_audit_log` row carrying the whole record before and after
//! ([`IdentityAuditAction`]). The records hold no secret.
//!
//! The rules a record must meet are pure functions here, checked when a
//! record is put:
//!
//! - an issuer's `issuer` and `jwks_url` are https URLs on the same host;
//!   its algorithms are a subset of RS256 and ES256; its tokens live at most
//!   an hour; and its `audience` names this tenant at this deployment's API
//!   origin, never GitHub's default audience ([`validate_issuer`]);
//! - a binding's claims meet its issuer kind's rules ([`validate_claim_rules`]);
//! - each vault path is `<path>#<field>` inside the tenant's own secret
//!   store ([`validate_vault_path`]);
//! - an issued token lives 60 to 900 seconds.

use std::collections::BTreeMap;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::domain::repository::RepositoryError;
use crate::domain::shared_kernel::TenantId;

/// The `iss` of GitHub Actions' tokens: the only issuer of kind `github`.
pub const GITHUB_ACTIONS_ISSUER: &str = "https://token.actions.githubusercontent.com";

/// GitLab.com's OIDC issuer. Kind `generic`; a binding matches `sub` exactly.
pub const GITLAB_ISSUER: &str = "https://gitlab.com";

/// Carbon Forge's OIDC issuer. Kind `generic`, ES256, tokens of at most 120
/// seconds. A binding matches `sub` exactly. The subject is
/// `carbon-forge:instance:<id>:workspace:<id>:...` (Carbon ADR-0217).
pub const CARBON_FORGE_ISSUER: &str = "https://carbonforge.dev";

/// The signing algorithms an issuer may name.
pub const ALLOWED_ALGORITHMS: [&str; 2] = ["RS256", "ES256"];

/// The longest an issuer's tokens may live, and the default.
pub const MAX_TOKEN_LIFETIME_SECONDS: u32 = 3600;

/// The bounds and default of an issued token's life.
pub const MIN_TOKEN_TTL_SECONDS: u32 = 60;
pub const MAX_TOKEN_TTL_SECONDS: u32 = 900;
pub const DEFAULT_TOKEN_TTL_SECONDS: u32 = 300;

/// The most claims one binding may match.
pub const MAX_CLAIM_MATCHES: usize = 32;

/// The most vault paths one binding may grant.
pub const MAX_VAULT_PATHS: usize = 64;

/// Which claim rules an issuer's bindings meet (W1a).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssuerKind {
    /// GitHub Actions: matched on immutable numeric ids.
    Github,
    /// Any other issuer: matched on `sub`.
    Generic,
}

impl IssuerKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Github => "github",
            Self::Generic => "generic",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "github" => Some(Self::Github),
            "generic" => Some(Self::Generic),
            _ => None,
        }
    }
}

/// Whether a record is in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RegistryStatus {
    #[default]
    Active,
    Disabled,
}

impl RegistryStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Disabled => "disabled",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "active" => Some(Self::Active),
            "disabled" => Some(Self::Disabled),
            _ => None,
        }
    }
}

fn default_max_token_lifetime() -> u32 {
    MAX_TOKEN_LIFETIME_SECONDS
}

fn default_token_ttl() -> u32 {
    DEFAULT_TOKEN_TTL_SECONDS
}

/// An issuer as a put gives it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssuerSpec {
    /// The tenant's label.
    pub name: String,
    /// The exact `iss` its tokens carry.
    pub issuer: String,
    pub jwks_url: String,
    pub kind: IssuerKind,
    /// The exact `aud` its tokens must carry.
    pub audience: String,
    pub algorithms: Vec<String>,
    #[serde(default = "default_max_token_lifetime")]
    pub max_token_lifetime_seconds: u32,
    /// With `{claim}` placeholders, for approval cards.
    #[serde(default)]
    pub run_url_template: Option<String>,
    #[serde(default)]
    pub status: RegistryStatus,
}

/// A stored issuer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Issuer {
    pub id: Uuid,
    pub tenant_id: TenantId,
    #[serde(flatten)]
    pub spec: IssuerSpec,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Claim name to the exact string its value must equal. A number given for
/// a value is read as its decimal string, as a numeric claim is compared.
fn claim_matches<'de, D: Deserializer<'de>>(d: D) -> Result<BTreeMap<String, String>, D::Error> {
    let raw = BTreeMap::<String, Value>::deserialize(d)?;
    raw.into_iter()
        .map(|(name, value)| match value {
            Value::String(s) => Ok((name, s)),
            Value::Number(n) if n.is_u64() || n.is_i64() => Ok((name, n.to_string())),
            _ => Err(serde::de::Error::custom(format!(
                "claim_matches.{name} must be a string or a whole number"
            ))),
        })
        .collect()
}

/// A binding as a put gives it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BindingSpec {
    pub name: String,
    #[serde(deserialize_with = "claim_matches")]
    pub claim_matches: BTreeMap<String, String>,
    #[serde(default)]
    pub allow_pull_request_refs: bool,
    /// The profile that bounds the identity's tools and bindings.
    pub profile: Uuid,
    /// The one security context a session may attest under.
    pub security_context: String,
    /// `<path>#<field>` entries the identity may read.
    #[serde(default)]
    pub vault_paths: Vec<String>,
    #[serde(default = "default_token_ttl")]
    pub token_ttl_seconds: u32,
    #[serde(default)]
    pub status: RegistryStatus,
}

/// A stored binding. Its `revision` starts at 1 and moves on every put.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Binding {
    pub id: Uuid,
    pub issuer_id: Uuid,
    pub tenant_id: TenantId,
    #[serde(flatten)]
    pub spec: BindingSpec,
    pub revision: i64,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// The audience an issuer's tokens must carry to reach `tenant`:
/// `<API origin>/tenants/<tenant id>`.
pub fn tenant_audience(api_origin: &str, tenant: &TenantId) -> String {
    format!(
        "{}/tenants/{}",
        api_origin.trim_end_matches('/'),
        tenant.as_str()
    )
}

/// A configured API origin: an https URL with a host and nothing after it.
pub fn validate_api_origin(origin: &str) -> Result<(), String> {
    let url = url::Url::parse(origin).map_err(|e| format!("{origin:?} is not a URL: {e}"))?;
    if url.scheme() != "https" || url.host_str().is_none() {
        return Err(format!("{origin:?} must be an https URL with a host"));
    }
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        return Err(format!(
            "{origin:?} must be an origin alone, with no path, query or fragment"
        ));
    }
    Ok(())
}

fn https_url(field: &str, raw: &str) -> Result<url::Url, String> {
    let url = url::Url::parse(raw).map_err(|_| format!("`{field}` {raw:?} is not a URL"))?;
    if url.scheme() != "https" {
        return Err(format!("`{field}` {raw:?} must be an https URL"));
    }
    if url.host_str().is_none() {
        return Err(format!("`{field}` {raw:?} names no host"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(format!("`{field}` must carry no credentials"));
    }
    if url.fragment().is_some() {
        return Err(format!("`{field}` {raw:?} must carry no fragment"));
    }
    Ok(url)
}

fn valid_name(field: &str, name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if ok {
        Ok(())
    } else {
        Err(format!(
            "`{field}` {name:?} must be 1 to 64 letters, digits, '-', '_' or '.'"
        ))
    }
}

/// Whether `audience` is GitHub's default for a repository owner,
/// `https://github.com/<owner>`, which names no tenant.
fn is_github_default_audience(audience: &str) -> bool {
    audience
        .trim_end_matches('/')
        .strip_prefix("https://github.com/")
        .is_some()
}

/// The rules an issuer must meet in `tenant` at a deployment whose API
/// origin is `api_origin` (W1).
pub fn validate_issuer(
    spec: &IssuerSpec,
    tenant: &TenantId,
    api_origin: &str,
) -> Result<(), String> {
    valid_name("name", &spec.name)?;
    let issuer = https_url("issuer", &spec.issuer)?;
    if issuer.query().is_some() {
        return Err(format!("`issuer` {:?} must carry no query", spec.issuer));
    }
    let jwks = https_url("jwks_url", &spec.jwks_url)?;
    if jwks.host_str() != issuer.host_str() || jwks.port() != issuer.port() {
        return Err(format!(
            "`jwks_url` must be on the issuer's own host, {}; {:?} is not",
            issuer.host_str().unwrap_or_default(),
            spec.jwks_url
        ));
    }
    if spec.kind == IssuerKind::Github && spec.issuer != GITHUB_ACTIONS_ISSUER {
        return Err(format!(
            "an issuer of kind `github` is GitHub Actions, {GITHUB_ACTIONS_ISSUER}; use kind `generic` for {:?}",
            spec.issuer
        ));
    }
    if is_github_default_audience(&spec.audience) {
        return Err(format!(
            "`audience` {:?} is GitHub's default, which names no workspace; set the workflow's audience to {}",
            spec.audience,
            tenant_audience(api_origin, tenant)
        ));
    }
    let expected = tenant_audience(api_origin, tenant);
    if spec.audience != expected {
        return Err(format!(
            "`audience` must name this workspace: {expected}, not {:?}",
            spec.audience
        ));
    }
    if spec.algorithms.is_empty() {
        return Err("`algorithms` must name at least one of RS256 and ES256".to_string());
    }
    for (i, alg) in spec.algorithms.iter().enumerate() {
        if !ALLOWED_ALGORITHMS.contains(&alg.as_str()) {
            return Err(format!(
                "`algorithms` may name only RS256 and ES256, not {alg:?}"
            ));
        }
        if spec.algorithms[..i].contains(alg) {
            return Err(format!("`algorithms` names {alg} twice"));
        }
    }
    if spec.max_token_lifetime_seconds == 0
        || spec.max_token_lifetime_seconds > MAX_TOKEN_LIFETIME_SECONDS
    {
        return Err(format!(
            "`max_token_lifetime_seconds` must be 1 to {MAX_TOKEN_LIFETIME_SECONDS}, not {}",
            spec.max_token_lifetime_seconds
        ));
    }
    if let Some(template) = &spec.run_url_template {
        https_url("run_url_template", template)?;
    }
    Ok(())
}

fn is_decimal_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 20 && value.bytes().all(|b| b.is_ascii_digit())
}

/// The claims a binding of an issuer of `kind` must match (W1a).
///
/// - `github`: the numeric `repository_id` and `repository_owner_id`, and at
///   least one of `ref` or `environment`. A repository matched by name alone
///   is refused, and a `refs/pull/` ref needs `allow_pull_request_refs`.
/// - `generic`: `sub`.
pub fn validate_claim_rules(
    kind: IssuerKind,
    claims: &BTreeMap<String, String>,
    allow_pull_request_refs: bool,
) -> Result<(), String> {
    if claims.is_empty() {
        return Err("`claim_matches` must name at least one claim".to_string());
    }
    if claims.len() > MAX_CLAIM_MATCHES {
        return Err(format!(
            "`claim_matches` may name at most {MAX_CLAIM_MATCHES} claims"
        ));
    }
    for (name, value) in claims {
        if name.is_empty() || value.is_empty() {
            return Err("every claim in `claim_matches` needs a name and a value".to_string());
        }
    }
    match kind {
        IssuerKind::Github => {
            let has = |c: &str| claims.contains_key(c);
            if !(has("repository_id") && has("repository_owner_id")) {
                return Err(if has("repository") || has("repository_owner") {
                    "a repository matched by name alone is refused: names can be reused; \
                     match GitHub's numeric `repository_id` and `repository_owner_id`"
                        .to_string()
                } else {
                    "a GitHub binding must match GitHub's numeric `repository_id` and \
                     `repository_owner_id`"
                        .to_string()
                });
            }
            for id in ["repository_id", "repository_owner_id"] {
                if !is_decimal_id(&claims[id]) {
                    return Err(format!(
                        "`{id}` must be GitHub's numeric id, not {:?}",
                        claims[id]
                    ));
                }
            }
            if !(has("ref") || has("environment")) {
                return Err(
                    "a GitHub binding must match at least one of `ref` or `environment`"
                        .to_string(),
                );
            }
            if let Some(r) = claims.get("ref") {
                if r.starts_with("refs/pull/") && !allow_pull_request_refs {
                    return Err(format!(
                        "`ref` {r:?} is a pull request's; set allow_pull_request_refs to match one"
                    ));
                }
            }
        }
        IssuerKind::Generic => {
            if !claims.contains_key("sub") {
                return Err("a binding of a generic issuer must match `sub` exactly".to_string());
            }
        }
    }
    Ok(())
}

/// One `<path>#<field>` a binding may read: relative to the tenant's own
/// `secrets/` store, segments of `[A-Za-z0-9._-]` with no `.` or `..`
/// segment and no leading `/`, and a field of `[A-Za-z0-9_-]` (W7).
pub fn validate_vault_path(entry: &str) -> Result<(), String> {
    let refused = |why: &str| {
        Err(format!(
            "vault path {entry:?} {why}; each must be <path>#<field> inside the workspace's secrets"
        ))
    };
    let Some((path, field)) = entry.split_once('#') else {
        return refused("names no field");
    };
    if path.starts_with('/') {
        return refused("is absolute");
    }
    if path.split('/').any(|s| s == "..") {
        return refused("climbs out with '..'");
    }
    if crate::domain::workspace_secrets::SecretRef::parse(entry).is_none() || field.contains('#') {
        return refused("leaves the store or has a segment outside [A-Za-z0-9._-]");
    }
    Ok(())
}

/// The rules a binding of an issuer of `kind` must meet (W1, W1a, W7).
pub fn validate_binding(spec: &BindingSpec, kind: IssuerKind) -> Result<(), String> {
    valid_name("name", &spec.name)?;
    validate_claim_rules(kind, &spec.claim_matches, spec.allow_pull_request_refs)?;
    if spec.security_context.trim().is_empty() {
        return Err("`security_context` is required".to_string());
    }
    if spec.vault_paths.len() > MAX_VAULT_PATHS {
        return Err(format!(
            "`vault_paths` may name at most {MAX_VAULT_PATHS} entries"
        ));
    }
    for entry in &spec.vault_paths {
        validate_vault_path(entry)?;
    }
    if !(MIN_TOKEN_TTL_SECONDS..=MAX_TOKEN_TTL_SECONDS).contains(&spec.token_ttl_seconds) {
        return Err(format!(
            "`token_ttl_seconds` must be {MIN_TOKEN_TTL_SECONDS} to {MAX_TOKEN_TTL_SECONDS}, not {}",
            spec.token_ttl_seconds
        ));
    }
    Ok(())
}

/// AEGIS ADR-164 W1, Update of 2026-12-17: a binding's `security_context`
/// may carry no Zaru tier above `owner`'s, the tier of the person whose
/// binding it is. A workload's session is held to its context's tier (its
/// tools, its rate limits), so a context above the owner's would run their
/// CI at a tier they do not hold. A context that names no Zaru tier is not
/// capped here: the attestation refuses an `aegis-system-*` one for a
/// workload, whose realm is the workspace's people's.
pub fn context_within_tier(
    context: &str,
    owner: &crate::domain::iam::ZaruTier,
) -> Result<(), String> {
    match crate::domain::iam::ZaruTier::from_security_context_name(context) {
        Some(tier) if tier.rank() > owner.rank() => Err(format!(
            "The binding's security context {context} is above its owner's tier ({}); \
             a binding may use a context up to {}.",
            owner.to_security_context_name(),
            owner.to_security_context_name()
        )),
        _ => Ok(()),
    }
}

/// The `admin_audit_log.action` of each registry change (W2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IdentityAuditAction {
    IssuerPut,
    IssuerDeleted,
    BindingPut,
    BindingDeleted,
}

impl IdentityAuditAction {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::IssuerPut => "identity.issuer_put",
            Self::IssuerDeleted => "identity.issuer_deleted",
            Self::BindingPut => "identity.binding_put",
            Self::BindingDeleted => "identity.binding_deleted",
        }
    }
}

/// `admin_audit_log.target_resource` of an issuer's rows.
pub fn issuer_target(id: Uuid) -> String {
    format!("workload-identity-issuer:{id}")
}

/// `admin_audit_log.target_resource` of a binding's rows.
pub fn binding_target(id: Uuid) -> String {
    format!("workload-identity-binding:{id}")
}

/// A record before and after one change: `before` is `None` for a new
/// record, `after` is `None` for a deleted one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryChange<T> {
    pub before: Option<T>,
    pub after: Option<T>,
}

/// One `admin_audit_log` row as a registry change writes it.
#[derive(Debug, Clone, PartialEq)]
pub struct IdentityAuditRow {
    pub actor_id: String,
    pub action: IdentityAuditAction,
    pub target_resource: String,
    pub before_state: Option<Value>,
    pub after_state: Option<Value>,
}

impl IdentityAuditRow {
    /// The row of `change` to an issuer.
    pub fn of_issuer(
        actor: &str,
        action: IdentityAuditAction,
        change: &RegistryChange<Issuer>,
    ) -> Self {
        let id = change
            .after
            .as_ref()
            .or(change.before.as_ref())
            .map(|i| i.id)
            .unwrap_or_default();
        Self {
            actor_id: actor.to_string(),
            action,
            target_resource: issuer_target(id),
            before_state: change
                .before
                .as_ref()
                .and_then(|r| serde_json::to_value(r).ok()),
            after_state: change
                .after
                .as_ref()
                .and_then(|r| serde_json::to_value(r).ok()),
        }
    }

    /// The row of `change` to a binding.
    pub fn of_binding(
        actor: &str,
        action: IdentityAuditAction,
        change: &RegistryChange<Binding>,
    ) -> Self {
        let id = change
            .after
            .as_ref()
            .or(change.before.as_ref())
            .map(|b| b.id)
            .unwrap_or_default();
        Self {
            actor_id: actor.to_string(),
            action,
            target_resource: binding_target(id),
            before_state: change
                .before
                .as_ref()
                .and_then(|r| serde_json::to_value(r).ok()),
            after_state: change
                .after
                .as_ref()
                .and_then(|r| serde_json::to_value(r).ok()),
        }
    }
}

/// Where issuers and bindings are kept. Every write changes its record and
/// appends its [`IdentityAuditRow`] in one transaction: neither is written
/// without the other.
#[async_trait]
pub trait WorkloadIdentityRepository: Send + Sync {
    /// The tenant's issuers, by name.
    async fn list_issuers(&self, tenant: &TenantId) -> Result<Vec<Issuer>, RepositoryError>;

    /// The tenant's bindings, by issuer and name.
    async fn list_bindings(&self, tenant: &TenantId) -> Result<Vec<Binding>, RepositoryError>;

    /// The tenant's issuer of the exact `iss`.
    async fn find_issuer(
        &self,
        tenant: &TenantId,
        issuer: &str,
    ) -> Result<Option<Issuer>, RepositoryError>;

    /// The binding `name` under the tenant's issuer `issuer_id`.
    async fn find_binding(
        &self,
        tenant: &TenantId,
        issuer_id: Uuid,
        name: &str,
    ) -> Result<Option<Binding>, RepositoryError>;

    /// The tenant's binding of id `id`, under any of its issuers.
    async fn find_binding_by_id(
        &self,
        tenant: &TenantId,
        id: Uuid,
    ) -> Result<Option<Binding>, RepositoryError>;

    /// Create or replace the tenant's issuer of `spec.issuer`, as `actor`.
    async fn put_issuer(
        &self,
        tenant: &TenantId,
        spec: &IssuerSpec,
        actor: &str,
    ) -> Result<RegistryChange<Issuer>, RepositoryError>;

    /// Delete the tenant's issuer of the exact `iss`, as `actor`; `None`
    /// when there was none. An issuer with bindings is not deleted
    /// ([`RepositoryError::Database`] names why).
    async fn delete_issuer(
        &self,
        tenant: &TenantId,
        issuer: &str,
        actor: &str,
    ) -> Result<Option<RegistryChange<Issuer>>, RepositoryError>;

    /// Create the binding `spec.name` under `issuer_id` at revision 1, or
    /// replace it and move its revision on by one, as `actor`.
    async fn put_binding(
        &self,
        tenant: &TenantId,
        issuer_id: Uuid,
        spec: &BindingSpec,
        actor: &str,
    ) -> Result<RegistryChange<Binding>, RepositoryError>;

    /// Delete the binding `name` under `issuer_id`, as `actor`; `None` when
    /// there was none.
    async fn delete_binding(
        &self,
        tenant: &TenantId,
        issuer_id: Uuid,
        name: &str,
        actor: &str,
    ) -> Result<Option<RegistryChange<Binding>>, RepositoryError>;
}

/// The registry in process: for tests and for a node with no database.
#[derive(Default)]
pub struct InMemoryWorkloadIdentityRepository {
    state: parking_lot::Mutex<InMemoryState>,
}

#[derive(Default)]
struct InMemoryState {
    issuers: Vec<Issuer>,
    bindings: Vec<Binding>,
    audit: Vec<IdentityAuditRow>,
}

impl InMemoryWorkloadIdentityRepository {
    pub fn new() -> Self {
        Self::default()
    }

    /// Every audit row written, oldest first.
    pub fn audit_rows(&self) -> Vec<IdentityAuditRow> {
        self.state.lock().audit.clone()
    }
}

#[async_trait]
impl WorkloadIdentityRepository for InMemoryWorkloadIdentityRepository {
    async fn list_issuers(&self, tenant: &TenantId) -> Result<Vec<Issuer>, RepositoryError> {
        let mut out: Vec<_> = self
            .state
            .lock()
            .issuers
            .iter()
            .filter(|i| &i.tenant_id == tenant)
            .cloned()
            .collect();
        out.sort_by(|a, b| a.spec.name.cmp(&b.spec.name));
        Ok(out)
    }

    async fn list_bindings(&self, tenant: &TenantId) -> Result<Vec<Binding>, RepositoryError> {
        let mut out: Vec<_> = self
            .state
            .lock()
            .bindings
            .iter()
            .filter(|b| &b.tenant_id == tenant)
            .cloned()
            .collect();
        out.sort_by(|a, b| (a.issuer_id, &a.spec.name).cmp(&(b.issuer_id, &b.spec.name)));
        Ok(out)
    }

    async fn find_issuer(
        &self,
        tenant: &TenantId,
        issuer: &str,
    ) -> Result<Option<Issuer>, RepositoryError> {
        Ok(self
            .state
            .lock()
            .issuers
            .iter()
            .find(|i| &i.tenant_id == tenant && i.spec.issuer == issuer)
            .cloned())
    }

    async fn find_binding(
        &self,
        tenant: &TenantId,
        issuer_id: Uuid,
        name: &str,
    ) -> Result<Option<Binding>, RepositoryError> {
        Ok(self
            .state
            .lock()
            .bindings
            .iter()
            .find(|b| &b.tenant_id == tenant && b.issuer_id == issuer_id && b.spec.name == name)
            .cloned())
    }

    async fn find_binding_by_id(
        &self,
        tenant: &TenantId,
        id: Uuid,
    ) -> Result<Option<Binding>, RepositoryError> {
        Ok(self
            .state
            .lock()
            .bindings
            .iter()
            .find(|b| &b.tenant_id == tenant && b.id == id)
            .cloned())
    }

    async fn put_issuer(
        &self,
        tenant: &TenantId,
        spec: &IssuerSpec,
        actor: &str,
    ) -> Result<RegistryChange<Issuer>, RepositoryError> {
        let mut state = self.state.lock();
        let now = Utc::now();
        let at = state
            .issuers
            .iter()
            .position(|i| &i.tenant_id == tenant && i.spec.issuer == spec.issuer);
        let before = at.map(|i| state.issuers[i].clone());
        let after = match &before {
            Some(old) => Issuer {
                spec: spec.clone(),
                updated_at: now,
                ..old.clone()
            },
            None => Issuer {
                id: Uuid::new_v4(),
                tenant_id: tenant.clone(),
                spec: spec.clone(),
                created_by: actor.to_string(),
                created_at: now,
                updated_at: now,
            },
        };
        match at {
            Some(i) => state.issuers[i] = after.clone(),
            None => state.issuers.push(after.clone()),
        }
        let change = RegistryChange {
            before,
            after: Some(after),
        };
        state.audit.push(IdentityAuditRow::of_issuer(
            actor,
            IdentityAuditAction::IssuerPut,
            &change,
        ));
        Ok(change)
    }

    async fn delete_issuer(
        &self,
        tenant: &TenantId,
        issuer: &str,
        actor: &str,
    ) -> Result<Option<RegistryChange<Issuer>>, RepositoryError> {
        let mut state = self.state.lock();
        let Some(at) = state
            .issuers
            .iter()
            .position(|i| &i.tenant_id == tenant && i.spec.issuer == issuer)
        else {
            return Ok(None);
        };
        let id = state.issuers[at].id;
        if state.bindings.iter().any(|b| b.issuer_id == id) {
            return Err(RepositoryError::Database(
                "the issuer still has bindings".to_string(),
            ));
        }
        let before = state.issuers.remove(at);
        let change = RegistryChange {
            before: Some(before),
            after: None,
        };
        state.audit.push(IdentityAuditRow::of_issuer(
            actor,
            IdentityAuditAction::IssuerDeleted,
            &change,
        ));
        Ok(Some(change))
    }

    async fn put_binding(
        &self,
        tenant: &TenantId,
        issuer_id: Uuid,
        spec: &BindingSpec,
        actor: &str,
    ) -> Result<RegistryChange<Binding>, RepositoryError> {
        let mut state = self.state.lock();
        if !state
            .issuers
            .iter()
            .any(|i| i.id == issuer_id && &i.tenant_id == tenant)
        {
            return Err(RepositoryError::NotFound(format!("issuer {issuer_id}")));
        }
        let now = Utc::now();
        let at = state.bindings.iter().position(|b| {
            &b.tenant_id == tenant && b.issuer_id == issuer_id && b.spec.name == spec.name
        });
        let before = at.map(|i| state.bindings[i].clone());
        let after = match &before {
            Some(old) => Binding {
                spec: spec.clone(),
                revision: old.revision + 1,
                updated_at: now,
                ..old.clone()
            },
            None => Binding {
                id: Uuid::new_v4(),
                issuer_id,
                tenant_id: tenant.clone(),
                spec: spec.clone(),
                revision: 1,
                created_by: actor.to_string(),
                created_at: now,
                updated_at: now,
            },
        };
        match at {
            Some(i) => state.bindings[i] = after.clone(),
            None => state.bindings.push(after.clone()),
        }
        let change = RegistryChange {
            before,
            after: Some(after),
        };
        state.audit.push(IdentityAuditRow::of_binding(
            actor,
            IdentityAuditAction::BindingPut,
            &change,
        ));
        Ok(change)
    }

    async fn delete_binding(
        &self,
        tenant: &TenantId,
        issuer_id: Uuid,
        name: &str,
        actor: &str,
    ) -> Result<Option<RegistryChange<Binding>>, RepositoryError> {
        let mut state = self.state.lock();
        let Some(at) = state.bindings.iter().position(|b| {
            &b.tenant_id == tenant && b.issuer_id == issuer_id && b.spec.name == name
        }) else {
            return Ok(None);
        };
        let before = state.bindings.remove(at);
        let change = RegistryChange {
            before: Some(before),
            after: None,
        };
        state.audit.push(IdentityAuditRow::of_binding(
            actor,
            IdentityAuditAction::BindingDeleted,
            &change,
        ));
        Ok(Some(change))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ORIGIN: &str = "https://api.myzaru.com";

    fn tenant() -> TenantId {
        TenantId::new("t-465fa94f-36a6-464b-b82d-88f2bc07b03e").unwrap()
    }

    fn github_issuer() -> IssuerSpec {
        IssuerSpec {
            name: "github-actions".into(),
            issuer: GITHUB_ACTIONS_ISSUER.into(),
            jwks_url: format!("{GITHUB_ACTIONS_ISSUER}/.well-known/jwks"),
            kind: IssuerKind::Github,
            audience: tenant_audience(ORIGIN, &tenant()),
            algorithms: vec!["RS256".into()],
            max_token_lifetime_seconds: 3600,
            run_url_template: Some("https://github.com/{repository}/actions/runs/{run_id}".into()),
            status: RegistryStatus::Active,
        }
    }

    fn binding(claims: Value) -> BindingSpec {
        serde_json::from_value(json!({
            "name": "deploy",
            "claim_matches": claims,
            "profile": Uuid::new_v4(),
            "security_context": "zaru-pro",
            "vault_paths": ["deploy/cloudflare#token"],
        }))
        .unwrap()
    }

    fn github_claims() -> Value {
        json!({
            "repository_id": "812345678",
            "repository_owner_id": 98765432,
            "ref": "refs/heads/main",
        })
    }

    #[test]
    fn a_well_formed_github_issuer_and_binding_are_accepted() {
        validate_issuer(&github_issuer(), &tenant(), ORIGIN).expect("accepted");
        let b = binding(github_claims());
        assert_eq!(b.claim_matches["repository_owner_id"], "98765432");
        assert_eq!(b.token_ttl_seconds, DEFAULT_TOKEN_TTL_SECONDS);
        validate_binding(&b, IssuerKind::Github).expect("accepted");
    }

    #[test]
    fn a_jwks_url_on_another_host_is_refused() {
        for jwks in [
            "https://evil.example.com/.well-known/jwks",
            "https://token.actions.githubusercontent.com.evil.com/jwks",
            "https://token.actions.githubusercontent.com:8443/jwks",
        ] {
            let spec = IssuerSpec {
                jwks_url: jwks.into(),
                ..github_issuer()
            };
            let refused = validate_issuer(&spec, &tenant(), ORIGIN);
            assert!(
                refused.as_ref().is_err_and(|e| e.contains("jwks_url")),
                "{jwks}: {refused:?}"
            );
        }
    }

    #[test]
    fn an_issuer_or_jwks_url_that_is_not_https_is_refused() {
        let spec = IssuerSpec {
            jwks_url: "http://token.actions.githubusercontent.com/jwks".into(),
            ..github_issuer()
        };
        assert!(validate_issuer(&spec, &tenant(), ORIGIN).is_err());
        let spec = IssuerSpec {
            issuer: "http://forge.example.com".into(),
            jwks_url: "http://forge.example.com/jwks".into(),
            kind: IssuerKind::Generic,
            ..github_issuer()
        };
        assert!(validate_issuer(&spec, &tenant(), ORIGIN).is_err());
    }

    #[test]
    fn an_audience_that_does_not_name_the_tenant_is_refused() {
        let other = TenantId::new("t-00000000-0000-0000-0000-000000000000").unwrap();
        for audience in [
            tenant_audience(ORIGIN, &other),
            tenant_audience("https://api.other.example", &tenant()),
            "aegis-secrets-exchange".to_string(),
            format!("{ORIGIN}/tenants/"),
        ] {
            let spec = IssuerSpec {
                audience: audience.clone(),
                ..github_issuer()
            };
            let refused = validate_issuer(&spec, &tenant(), ORIGIN);
            assert!(
                refused.as_ref().is_err_and(|e| e.contains("audience")),
                "{audience}: {refused:?}"
            );
        }
    }

    #[test]
    fn githubs_default_audience_is_refused() {
        let spec = IssuerSpec {
            audience: "https://github.com/100monkeys-ai".into(),
            ..github_issuer()
        };
        let refused = validate_issuer(&spec, &tenant(), ORIGIN);
        assert!(
            refused
                .as_ref()
                .is_err_and(|e| e.contains("GitHub's default")),
            "{refused:?}"
        );
    }

    #[test]
    fn algorithms_are_a_subset_of_rs256_and_es256_and_lifetime_at_most_an_hour() {
        for algorithms in [vec![], vec!["HS256".to_string()], vec!["none".into()]] {
            let spec = IssuerSpec {
                algorithms: algorithms.clone(),
                ..github_issuer()
            };
            assert!(
                validate_issuer(&spec, &tenant(), ORIGIN).is_err(),
                "{algorithms:?}"
            );
        }
        let spec = IssuerSpec {
            algorithms: vec!["ES256".into(), "RS256".into()],
            ..github_issuer()
        };
        validate_issuer(&spec, &tenant(), ORIGIN).expect("both accepted");
        let spec = IssuerSpec {
            max_token_lifetime_seconds: 3601,
            ..github_issuer()
        };
        assert!(validate_issuer(&spec, &tenant(), ORIGIN).is_err());
    }

    #[test]
    fn a_generic_binding_with_no_sub_match_is_refused() {
        let refused = validate_binding(
            &binding(json!({ "repository": "100monkeys-ai/carbon" })),
            IssuerKind::Generic,
        );
        assert!(
            refused.as_ref().is_err_and(|e| e.contains("`sub`")),
            "{refused:?}"
        );
        validate_binding(
            &binding(json!({ "sub": "workspace:x:archive:y" })),
            IssuerKind::Generic,
        )
        .expect("a sub match is accepted");
    }

    /// The registry holds GitHub Actions, GitLab and Carbon Forge together.
    /// GitLab and Carbon Forge are kind `generic` and match `sub` exactly
    /// (W1a). Carbon Forge signs ES256 tokens that live 120 seconds.
    #[test]
    fn github_gitlab_and_carbon_forge_issuers_are_all_accepted() {
        validate_issuer(&github_issuer(), &tenant(), ORIGIN).expect("github");

        let gitlab = IssuerSpec {
            name: "gitlab".into(),
            issuer: GITLAB_ISSUER.into(),
            jwks_url: format!("{GITLAB_ISSUER}/oauth/discovery/keys"),
            kind: IssuerKind::Generic,
            audience: tenant_audience(ORIGIN, &tenant()),
            algorithms: vec!["RS256".into()],
            max_token_lifetime_seconds: 300,
            run_url_template: Some(
                "https://gitlab.com/{project_path}/-/pipelines/{pipeline_id}".into(),
            ),
            status: RegistryStatus::Active,
        };
        validate_issuer(&gitlab, &tenant(), ORIGIN).expect("gitlab");
        validate_binding(
            &binding(json!({
                "sub": "project_path:example/app:ref_type:branch:ref:main"
            })),
            IssuerKind::Generic,
        )
        .expect("gitlab sub");

        let carbon = IssuerSpec {
            name: "carbon-forge".into(),
            issuer: CARBON_FORGE_ISSUER.into(),
            jwks_url: format!("{CARBON_FORGE_ISSUER}/.well-known/jwks.json"),
            kind: IssuerKind::Generic,
            audience: tenant_audience(ORIGIN, &tenant()),
            algorithms: vec!["ES256".into()],
            max_token_lifetime_seconds: 120,
            run_url_template: None,
            status: RegistryStatus::Active,
        };
        validate_issuer(&carbon, &tenant(), ORIGIN).expect("carbon forge");
        let sub = "carbon-forge:instance:11111111-1111-1111-1111-111111111111:\
                    workspace:22222222-2222-2222-2222-222222222222:\
                    tree:33333333-3333-3333-3333-333333333333:lane:trunk:pipeline:docs";
        validate_binding(&binding(json!({ "sub": sub })), IssuerKind::Generic).expect("carbon sub");
    }

    #[test]
    fn a_github_binding_without_the_numeric_ids_is_refused() {
        for claims in [
            json!({ "repository_owner_id": "98765432", "ref": "refs/heads/main" }),
            json!({ "repository_id": "812345678", "ref": "refs/heads/main" }),
            json!({ "repository_id": "acme/app", "repository_owner_id": "1", "ref": "refs/heads/main" }),
            json!({ "sub": "repo:acme/app:ref:refs/heads/main" }),
        ] {
            let refused = validate_binding(&binding(claims.clone()), IssuerKind::Github);
            assert!(refused.is_err(), "{claims}: {refused:?}");
        }
    }

    #[test]
    fn a_github_binding_matching_its_repository_by_name_alone_is_refused() {
        let refused = validate_binding(
            &binding(json!({
                "repository": "acme/app",
                "repository_owner": "acme",
                "ref": "refs/heads/main",
            })),
            IssuerKind::Github,
        );
        assert!(
            refused.as_ref().is_err_and(|e| e.contains("by name alone")),
            "{refused:?}"
        );
    }

    #[test]
    fn a_github_binding_needs_a_ref_or_an_environment() {
        let refused = validate_binding(
            &binding(json!({ "repository_id": "1", "repository_owner_id": "2" })),
            IssuerKind::Github,
        );
        assert!(refused.is_err(), "{refused:?}");
        validate_binding(
            &binding(json!({ "repository_id": "1", "repository_owner_id": "2", "environment": "production" })),
            IssuerKind::Github,
        )
        .expect("an environment alone is enough");
        let pr =
            json!({ "repository_id": "1", "repository_owner_id": "2", "ref": "refs/pull/7/merge" });
        assert!(validate_binding(&binding(pr.clone()), IssuerKind::Github).is_err());
        let mut allowed = binding(pr);
        allowed.allow_pull_request_refs = true;
        validate_binding(&allowed, IssuerKind::Github).expect("allowed explicitly");
    }

    #[test]
    fn an_absolute_climbing_or_out_of_store_vault_path_is_refused() {
        for entry in [
            "/secrets/deploy#token",
            "../other-tenant/deploy#token",
            "deploy/../../x#token",
            "deploy/./x#token",
            "deploy//x#token",
            "deploy\\..\\x#token",
            "%2e%2e/x#token",
            "deploy x#token",
            "deploy/token",
            "deploy#",
            "#token",
            "deploy#to.ken",
        ] {
            let refused = validate_vault_path(entry);
            assert!(refused.is_err(), "{entry}: {refused:?}");
            let mut spec = binding(github_claims());
            spec.vault_paths = vec![entry.to_string()];
            assert!(
                validate_binding(&spec, IssuerKind::Github).is_err(),
                "{entry}"
            );
        }
        validate_vault_path("carbon-forge/archives/gitlab/100monkeys-ai-carbon-scratch#token")
            .expect("a relative path in the store is accepted");
    }

    #[test]
    fn a_token_ttl_outside_60_to_900_is_refused() {
        for ttl in [0, 59, 901, 3600] {
            let mut spec = binding(github_claims());
            spec.token_ttl_seconds = ttl;
            assert!(
                validate_binding(&spec, IssuerKind::Github).is_err(),
                "{ttl}"
            );
        }
        for ttl in [60, 900] {
            let mut spec = binding(github_claims());
            spec.token_ttl_seconds = ttl;
            validate_binding(&spec, IssuerKind::Github).expect("in bounds");
        }
    }

    #[test]
    fn the_api_origin_is_an_https_origin_alone() {
        validate_api_origin("https://api.myzaru.com").expect("an origin");
        for bad in [
            "http://api.myzaru.com",
            "https://api.myzaru.com/v1",
            "api.myzaru.com",
        ] {
            assert!(validate_api_origin(bad).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn a_binding_put_moves_its_revision_and_each_change_is_audited_with_both_states() {
        let repo = InMemoryWorkloadIdentityRepository::new();
        let t = tenant();
        let issuer = repo
            .put_issuer(&t, &github_issuer(), "alice")
            .await
            .unwrap()
            .after
            .unwrap();
        let spec = binding(github_claims());
        let first = repo
            .put_binding(&t, issuer.id, &spec, "alice")
            .await
            .unwrap();
        assert_eq!(first.after.as_ref().unwrap().revision, 1);
        let mut narrower = spec.clone();
        narrower.vault_paths.clear();
        let second = repo
            .put_binding(&t, issuer.id, &narrower, "alice")
            .await
            .unwrap();
        assert_eq!(second.after.as_ref().unwrap().revision, 2);
        let rows = repo.audit_rows();
        assert_eq!(rows.len(), 3);
        let last = &rows[2];
        assert_eq!(last.action.as_str(), "identity.binding_put");
        assert_eq!(last.before_state.as_ref().unwrap()["revision"], 1);
        assert_eq!(
            last.before_state.as_ref().unwrap()["vault_paths"],
            json!(["deploy/cloudflare#token"])
        );
        assert_eq!(last.after_state.as_ref().unwrap()["revision"], 2);
        assert_eq!(last.after_state.as_ref().unwrap()["vault_paths"], json!([]));
    }
}

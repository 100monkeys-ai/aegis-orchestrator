// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Credential Management Application Service (BC-11, ADR-078)
//!
//! Defines [`CredentialManagementService`] — the primary interface for managing
//! user-owned third-party credential bindings, and
//! [`StandardCredentialManagementService`] — the production implementation backed
//! by [`CredentialBindingRepository`] and [`SecretsManager`].
//!
//! ## Responsibilities
//!
//! - Store API-key credentials securely in OpenBao and record the binding in Postgres
//! - Create an SMTP-with-IMAP mailbox binding after a live check of both
//!   servers (AEGIS ADR-125 D1)
//! - Hand out a mailbox's OAuth access token, refreshing it when it is
//!   within 60 seconds of expiry (ADR-125 D3)
//! - Initiate and complete OAuth2 PKCE flows, managing pending state lifecycle
//! - Rotate credential values in OpenBao without changing the binding id
//! - Add / revoke grants that control which agents and workflows may use a credential
//! - Revoke entire credential bindings and purge the secret from OpenBao
//! - Publish [`CredentialEvent`]s for audit, observability, and Cortex learning
//!
//! ## Bounded Context
//!
//! BC-11 Secrets & Identity Management (ADR-078).

use crate::application::person_tier::{tier_of_personal_tenant, PersonTiers};
use crate::domain::agent::AgentId;
use crate::domain::credential::{
    BindingReach, CalendarSettings, CredentialBindingId, CredentialBindingRepository,
    CredentialGrantId, CredentialMetadata, CredentialProvider, CredentialScope, CredentialStatus,
    CredentialType, GrantTarget, MailboxSettings, MoveAnswer, MoveRight, NamedBy,
    OAuthPendingState, ReachKind, UserCredentialBinding,
};
use crate::domain::events::CredentialEvent;
use crate::domain::execution_token::ExecutionToken;
use crate::domain::iam::ZaruTier;
use crate::domain::node_config::{
    resolve_env_value, OAuthProviderEntry, RemoteServer, PRIVATE_REMOTE_SERVER,
};
use crate::domain::secrets::{AccessContext, SecretPath, SensitiveString, SensitiveUrl};
use crate::domain::team::{MembershipRepository, MembershipStatus, TeamId};
use crate::domain::tenant::TenantId;
use crate::domain::vault_audit::{
    append_after_act, BindingAuditState, VaultAction, VaultAuditRow, VaultAuditSink, VaultCaller,
    OUTCOME_ANSWERED, OUTCOME_UNKNOWN,
};
use crate::infrastructure::calendar::{
    grants_calendar_scope, oauth_calendar_settings, CalDavAuth, CalDavProbe, CalendarCheckFailure,
    CalendarProbe,
};
use crate::infrastructure::event_bus::EventBus;
use crate::infrastructure::mail::{
    grants_mail_scope, oauth_mailbox_settings, CheckFailureKind, MailAuth, MailboxCheckFailure,
    MailboxProbe, SessionMailboxProbe,
};
use crate::infrastructure::secrets_manager::SecretsManager;
use anyhow::anyhow;
use async_trait::async_trait;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use chrono::Utc;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use url::Url;

mod app_connections;
pub use app_connections::{AppKey, AppTokenCall, StoreAppConnection};

/// An access token whose `expires_at` is nearer than this is refreshed
/// before it is handed out (ADR-125 D3).
pub const ACCESS_TOKEN_REFRESH_MARGIN_SECS: i64 = 60;

// ============================================================================
// OAuth Provider Configuration
// ============================================================================

/// Per-provider OAuth 2.0 client configuration required to drive an
/// authorization-code + PKCE flow (RFC 6749 §4.1, RFC 7636).
///
/// `client_secret` is optional: public clients (per RFC 6749 §2.1) omit it and
/// rely on PKCE for proof of possession.
///
/// `authorization_url` and `redirect_uri_allowlist` are mandatory and validated
/// at registry construction time via [`validate_oauth_provider_registry`]:
/// placeholder hosts (`oauth.placeholder`, anything containing the literal
/// substring `"placeholder"`) are rejected, and the allowlist must be
/// non-empty. This is the fix for security audit 002 §4.11 and §4.18.
#[derive(Debug, Clone)]
pub struct OAuthProviderConfig {
    /// Provider's authorization endpoint URL (where the user-agent is sent
    /// to begin the flow). MUST be HTTPS and MUST NOT be a placeholder.
    /// A URL can carry a credential, so it prints redacted.
    pub authorization_url: SensitiveUrl,
    /// Provider's token endpoint URL. MUST be HTTPS (localhost exempted for dev).
    /// Prints redacted.
    pub token_url: SensitiveUrl,
    /// OAuth 2.0 `client_id` registered with the provider.
    pub client_id: String,
    /// OAuth 2.0 `client_secret` for confidential clients. `None` for public clients.
    pub client_secret: Option<SensitiveString>,
    /// Exact-match allowlist of `redirect_uri` values the application is
    /// permitted to use. The caller-supplied `redirect_uri` is rejected
    /// unless it appears verbatim in this list.
    pub redirect_uri_allowlist: Vec<String>,
    /// Scopes requested, sent space-separated as `scope` on the
    /// authorization URL; none sends no `scope` (ADR-125 D2).
    pub scopes: Vec<String>,
    /// Further authorization-request parameters, appended in key order
    /// (e.g. `access_type=offline`, `prompt=consent`).
    pub extra_authorization_params: BTreeMap<String, String>,
    /// The name a client shows for the provider; `None` shows the provider
    /// string (AEGIS ADR-125, Update of 2026-10-04, clause 2).
    pub display_name: Option<String>,
}

/// One provider the registry serves, as `GET /v1/credentials/oauth/providers`
/// answers it (AEGIS ADR-125, Update of 2026-10-04, clause 2): its name and
/// its display name, never a client id, a client secret or an endpoint.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OAuthProviderListing {
    pub provider: String,
    pub display_name: String,
}

/// The providers `registry` serves, by provider name.
pub fn oauth_provider_listing(registry: &OAuthProviderRegistry) -> Vec<OAuthProviderListing> {
    let mut listing: Vec<OAuthProviderListing> = registry
        .iter()
        .map(|(provider, cfg)| OAuthProviderListing {
            provider: provider.to_string(),
            display_name: cfg
                .display_name
                .clone()
                .unwrap_or_else(|| provider.to_string()),
        })
        .collect();
    listing.sort_by(|a, b| a.provider.cmp(&b.provider));
    listing
}

/// Registry mapping `CredentialProvider` → `OAuthProviderConfig`.
///
/// Shared across the service; loaded at startup from platform configuration.
/// Validate the registry with [`validate_oauth_provider_registry`] before
/// wrapping it in `Arc` and handing it to the service.
pub type OAuthProviderRegistry = HashMap<CredentialProvider, OAuthProviderConfig>;

/// Errors produced by [`validate_oauth_provider_registry`] at startup.
///
/// Boot MUST fail when any of these are returned — see security audit 002
/// §4.11 (placeholder URLs leak PKCE state) and §4.18 (open redirect via
/// arbitrary `redirect_uri`).
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum OAuthRegistryError {
    #[error("OAuth provider {provider}: authorization_url must not be empty")]
    EmptyAuthorizationUrl { provider: String },
    #[error(
        "OAuth provider {provider}: authorization_url is a placeholder ({url}) — \
         configure a real provider endpoint before booting"
    )]
    PlaceholderAuthorizationUrl { provider: String, url: String },
    #[error("OAuth provider {provider}: authorization_url must be HTTPS: {url}")]
    InsecureAuthorizationUrl { provider: String, url: String },
    #[error("OAuth provider {provider}: authorization_url is unparseable: {detail}")]
    UnparseableAuthorizationUrl { provider: String, detail: String },
    #[error("OAuth provider {provider}: redirect_uri_allowlist must contain at least one entry")]
    EmptyRedirectAllowlist { provider: String },
    #[error("OAuth provider {provider}: redirect_uri_allowlist entry is unparseable: {detail}")]
    UnparseableRedirectUri { provider: String, detail: String },
    #[error("OAuth provider {provider}: {detail}")]
    InvalidEntry { provider: String, detail: String },
    #[error("OAuth provider {provider} is configured more than once")]
    DuplicateProvider { provider: String },
    #[error("OAuth provider {provider}: {field} could not be resolved: {detail}")]
    UnresolvedValue {
        provider: String,
        field: &'static str,
        detail: String,
    },
    #[error("OAuth provider {provider}: client_id must not be empty")]
    EmptyClientId { provider: String },
}

/// Build the registry from the node configuration's `spec.oauth_providers`
/// (AEGIS ADR-125 D2): each entry validated, its `env:` values resolved, and
/// the whole registry validated by [`validate_oauth_provider_registry`].
/// The daemon refuses to boot on any error.
pub fn oauth_provider_registry_from_config(
    entries: &[OAuthProviderEntry],
) -> Result<OAuthProviderRegistry, OAuthRegistryError> {
    let mut registry = OAuthProviderRegistry::new();
    for entry in entries {
        let name = entry.provider.trim().to_string();
        entry
            .validate()
            .map_err(|e| OAuthRegistryError::InvalidEntry {
                provider: name.clone(),
                detail: e.to_string(),
            })?;
        let provider = CredentialProvider::new(name.clone());
        if registry.contains_key(&provider) {
            return Err(OAuthRegistryError::DuplicateProvider { provider: name });
        }
        let client_id = resolve_env_value(entry.client_id.trim()).map_err(|e| {
            OAuthRegistryError::UnresolvedValue {
                provider: name.clone(),
                field: "client_id",
                detail: e.to_string(),
            }
        })?;
        if client_id.trim().is_empty() {
            return Err(OAuthRegistryError::EmptyClientId { provider: name });
        }
        let client_secret = match &entry.client_secret {
            None => None,
            Some(raw) => {
                let value = resolve_env_value(raw.expose().trim()).map_err(|e| {
                    OAuthRegistryError::UnresolvedValue {
                        provider: name.clone(),
                        field: "client_secret",
                        detail: e.to_string(),
                    }
                })?;
                if value.is_empty() {
                    return Err(OAuthRegistryError::InvalidEntry {
                        provider: name,
                        detail: "client_secret resolves to an empty value".to_string(),
                    });
                }
                Some(SensitiveString::new(value))
            }
        };
        registry.insert(
            provider,
            OAuthProviderConfig {
                authorization_url: entry.authorization_url.clone(),
                token_url: entry.token_url.clone(),
                client_id: client_id.trim().to_string(),
                client_secret,
                redirect_uri_allowlist: entry.redirect_uri_allowlist.clone(),
                scopes: entry.scopes.clone(),
                extra_authorization_params: entry.extra_authorization_params.clone(),
                display_name: entry
                    .display_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|n| !n.is_empty())
                    .map(str::to_string),
            },
        );
    }
    validate_oauth_provider_registry(&registry)?;
    Ok(registry)
}

/// Validate every entry in the registry before the service is constructed.
///
/// Refuses to return `Ok` if any provider has a placeholder authorization
/// URL or an empty allowlist. Callers MUST propagate this error and refuse
/// to boot — there is no safe fallback.
pub fn validate_oauth_provider_registry(
    registry: &OAuthProviderRegistry,
) -> Result<(), OAuthRegistryError> {
    for (provider, cfg) in registry.iter() {
        let provider_str = provider.to_string();

        // Read to validate its form; any URL an error carries is redacted.
        let authorization_url = cfg.authorization_url.expose();
        if authorization_url.is_empty() {
            return Err(OAuthRegistryError::EmptyAuthorizationUrl {
                provider: provider_str,
            });
        }
        // Hard refusal of any URL that contains the literal substring
        // "placeholder" anywhere — this catches the legacy
        // `oauth.placeholder` host and any developer copy-paste of the
        // default value.
        if authorization_url.contains("placeholder") {
            return Err(OAuthRegistryError::PlaceholderAuthorizationUrl {
                provider: provider_str,
                url: cfg.authorization_url.redacted(),
            });
        }
        let parsed = Url::parse(authorization_url).map_err(|e| {
            OAuthRegistryError::UnparseableAuthorizationUrl {
                provider: provider_str.clone(),
                detail: e.to_string(),
            }
        })?;
        if parsed.scheme() != "https" {
            return Err(OAuthRegistryError::InsecureAuthorizationUrl {
                provider: provider_str,
                url: cfg.authorization_url.redacted(),
            });
        }

        if cfg.redirect_uri_allowlist.is_empty() {
            return Err(OAuthRegistryError::EmptyRedirectAllowlist {
                provider: provider_str,
            });
        }
        for entry in &cfg.redirect_uri_allowlist {
            Url::parse(entry).map_err(|e| OAuthRegistryError::UnparseableRedirectUri {
                provider: provider_str.clone(),
                detail: format!("{entry}: {e}"),
            })?;
        }
    }
    Ok(())
}

// ============================================================================
// Error types
// ============================================================================

/// Typed errors produced by the credential service during OAuth exchange and
/// related operations. Wrapped in `anyhow::Result` at the trait boundary.
#[derive(Debug, thiserror::Error)]
pub enum CredentialError {
    /// A label that is blank or too long; nothing was stored or changed.
    #[error("{}", crate::domain::credential::LABEL_REFUSAL)]
    LabelRefused,
    /// The provider returned an RFC 6749 §5.2 error response (e.g. `invalid_grant`).
    #[error("OAuth token exchange rejected by provider: {error}{}",
        .description.as_ref().map(|d| format!(" — {d}")).unwrap_or_default())]
    OAuthExchangeFailed {
        error: String,
        description: Option<String>,
    },
    /// The provider's `token_url` is not HTTPS (and not `http://localhost`).
    /// The URL prints redacted.
    #[error("OAuth token_url must use HTTPS (or http://localhost for dev): {0}")]
    InsecureTokenUrl(SensitiveUrl),
    /// The provider's `token_url` cannot be parsed. Carries the parser's
    /// message, which does not repeat the URL.
    #[error("OAuth token_url is unparseable: {0}")]
    UnparseableTokenUrl(String),
    /// No `OAuthProviderConfig` was registered for the provider.
    #[error("No OAuth provider configuration registered for: {0}")]
    ProviderNotConfigured(String),
    /// Transport-level failure reaching the token endpoint.
    #[error("OAuth token endpoint transport error: {0}")]
    HttpError(String),
    /// Provider returned a malformed or unparseable token response.
    #[error("OAuth token response was malformed: {0}")]
    InvalidResponse(String),
    /// Caller-supplied `redirect_uri` was not in the per-provider allowlist
    /// (security audit 002 §4.18 — open-redirect prevention).
    #[error("OAuth redirect_uri not in provider allowlist")]
    RedirectUriNotAllowlisted,
    /// The IMAP or the SMTP session of a mailbox check did not complete;
    /// `reply` is the server's answer, the password redacted (ADR-125 D1).
    #[error("mailbox_unreachable: the {protocol} server answered: {reply}")]
    MailboxUnreachable { protocol: String, reply: String },
    /// The mailbox check's guard refused a host or port before any
    /// connection: only the mail ports and public unicast addresses are
    /// reached (ADR-125 D1, its server-side request forgery rule). `field`
    /// is the setting refused; `reason` the sentence naming it.
    #[error("mailbox_host_not_allowed: {reason}")]
    MailboxHostNotAllowed { field: String, reason: String },
    /// The connect-time check of a calendar account did not pass: its
    /// principal refused the `PROPFIND`, or answered without a
    /// `calendar-home-set` (AEGIS ADR-138 K5). `status` is the server's, if
    /// it answered; `reply` its answer with the token redacted, control
    /// characters removed and at most 512 characters. Nothing was stored.
    #[error("calendar_unreachable: the calendar server answered{}: {reply}", status.map(|s| format!(" {s}")).unwrap_or_default())]
    CalendarUnreachable { status: Option<u16>, reply: String },
    /// A calendar account's server is outside the address rule: its URL is
    /// not `https` on port 443, carries a user name, or resolves to an
    /// address that is not public unicast (AEGIS ADR-138 K10, K10a).
    /// Refused before any connection; `field` is the setting refused
    /// (`url`), `reason` the sentence naming it. Nothing was stored.
    #[error("calendar_host_not_allowed: {reason}")]
    CalendarHostNotAllowed { field: String, reason: String },
    /// Calendar settings no request could use (an empty user name or
    /// password, a URL that does not parse).
    #[error("invalid calendar settings: {0}")]
    InvalidCalendarSettings(String),
    /// Mailbox settings no session could use.
    #[error("invalid mailbox settings: {0}")]
    InvalidMailboxSettings(String),
    /// The binding is not `Active` (expired, revoked or pending), so no
    /// token is handed out for it.
    #[error("credential binding {binding_id} is not active (status: {status})")]
    BindingNotActive { binding_id: String, status: String },
    /// The binding holds no OAuth access token to hand out or refresh.
    #[error("credential binding {binding_id} holds no OAuth access token")]
    NoAccessToken { binding_id: String },
    /// The gateway refused the grounding of a remote server's token with
    /// its R5 `code` and caller-facing `message` (AEGIS ADR-132 (7a) S2):
    /// nothing was stored, or the stored reach was not rewritten.
    #[error("{prefix}: grounding it at the remote server '{server}' was refused ({code}): {message}", prefix = .stage.prefix())]
    ReachRefused {
        stage: ReachStage,
        server: String,
        code: String,
        message: String,
    },
    /// The gateway could not be reached, or the call could not be made, to
    /// ground a remote server's token; the detail is in the operator's log.
    #[error("{prefix}: the remote server '{server}' could not be reached to ground it.", prefix = .stage.prefix())]
    ReachUnreachable {
        stage: ReachStage,
        server: String,
        code: String,
    },
    /// The grounding answered without what its tool's reader reads:
    /// `you.instances` for `cortex.ground`, the top-level `login` for any
    /// other grounding tool (AEGIS ADR-136 G14b). `missing` says which.
    #[error("{prefix}: the grounding '{server}' answered did not say {missing}.", prefix = .stage.prefix(), missing = .missing.sentence())]
    ReachNotReported {
        stage: ReachStage,
        server: String,
        missing: ReachSubject,
    },
    /// The grounding answered an empty `you.instances`.
    #[error("{prefix}: the grounding '{server}' answered says the token reaches no instance.", prefix = .stage.prefix())]
    ReachesNoInstance { stage: ReachStage, server: String },
    /// An introspection of a binding whose provider is not a remote server
    /// of this node.
    #[error("Binding {binding_id} is to '{provider}', which is not a remote server of this node; it has no reach to introspect.")]
    NotARemoteServerBinding {
        binding_id: String,
        provider: String,
    },
    /// An OAuth callback or device poll whose caller is not the person, in
    /// the tenant, that started the flow (ITEM-72; RFC 9700 §4.7). Nothing
    /// was exchanged or stored, and the pending state was deleted.
    #[error("OAuth flow was started by another person or in another tenant")]
    OAuthStateNotOwned,
    /// A new credential or OAuth connection the person's tier does not
    /// allow (ADR-078 SD5): past the tier's count, or, on Free, a connection
    /// to a provider other than GitHub or Google. Nothing was stored or
    /// started.
    #[error("tier_limit: {0}")]
    TierLimit(String),
    /// A credential to be shared with a team its person does not manage
    /// (ADR-158 R14). Nothing was stored.
    #[error("Only an owner or admin of a team may share a credential with it.")]
    ScopeNotHeld,
    /// A general way to store, replace, share or grant a connection that
    /// holds an App's key (ADR-157, Update of 2026-12-30, R12). Nothing was
    /// done.
    #[error("An App's connection is stored and replaced only by its owner, through its own form, and is neither shared nor granted.")]
    AppConnectionOnly,
    /// An App's connection whose ids are no numbers or whose key is no key.
    /// The sentence names the field, never its value; nothing was stored.
    #[error("{0}")]
    InvalidAppConnection(String),
    /// A change of a credential shared with a team by someone who does not
    /// manage that team (ADR-158 R14). Nothing was changed.
    #[error("Only an owner or admin of the team can change what is shared with it.")]
    TeamNotManaged,
    /// The binding was changed or deleted between reading it and storing a
    /// change of it. The row keeps what it holds.
    #[error("{}", crate::domain::own_mcp::CHANGED_MEANWHILE)]
    ChangedMeanwhile,
    /// A move to the person's own workspace of something else than a
    /// connection that is theirs alone and lies in a team's (Zaru ADR-0085
    /// S9). Nothing was changed.
    #[error("Only a connection that you keep for yourself in a team's workspace can be moved to your own.")]
    NotMovable,
    /// A move of a connection that more names than its person was told of.
    /// Nothing was changed.
    #[error("More uses this connection than you were shown. Look at what stops working before you move it.")]
    NamedByMore(NamedBy),
    /// A connection's new App key was written, and the App and the
    /// installation it is for could not be stored with it.
    #[error("The new key is in the vault, but the App and the installation it is for could not be stored with it. Look at the connection, then replace its key again.")]
    KeyWithoutItsApp,
    /// A binding for the platform's private server from a tenant that is not
    /// its own (AEGIS DEC-132 clause 13). Nothing was stored or started.
    #[error("'{server}' is a server of this platform. Only the platform's team can connect it.")]
    TenantMayNotBind { server: String },
}

/// What a person's tier lets them hold (ADR-078 SD5). `None` is unlimited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CredentialTierLimits {
    /// Credentials other than OAuth connections.
    pub credentials: Option<usize>,
    /// OAuth connections.
    pub connections: Option<usize>,
    /// The only providers a connection may be to.
    pub connection_providers: Option<&'static [&'static str]>,
}

/// ADR-078 SD5's table: Free 3 credentials and 1 connection, to GitHub or
/// Google; Pro 25 and 5; Business 100 and 10; Enterprise unlimited. What a
/// team's members share with it is held to the same numbers of the team's
/// own tier, counted apart from any person's own.
pub fn credential_tier_limits(tier: &ZaruTier) -> CredentialTierLimits {
    match tier {
        ZaruTier::Free => CredentialTierLimits {
            credentials: Some(3),
            connections: Some(1),
            connection_providers: Some(&["github", "google"]),
        },
        ZaruTier::Pro => CredentialTierLimits {
            credentials: Some(25),
            connections: Some(5),
            connection_providers: None,
        },
        ZaruTier::Business => CredentialTierLimits {
            credentials: Some(100),
            connections: Some(10),
            connection_providers: None,
        },
        ZaruTier::Enterprise => CredentialTierLimits {
            credentials: None,
            connections: None,
            connection_providers: None,
        },
    }
}

/// Whether `binding` is shared with a team, whose count it takes from.
fn shared_with_a_team(binding: &UserCredentialBinding) -> bool {
    matches!(binding.scope, CredentialScope::Team { .. })
}

/// Whether `binding` takes one of its person's credentials under ADR-078
/// SD5: anything but an OAuth connection, until it is revoked.
fn holds_a_credential(binding: &UserCredentialBinding) -> bool {
    binding.credential_type != CredentialType::OAuth2 && binding.status != CredentialStatus::Revoked
}

/// Whether `binding` takes one of its person's OAuth connections: a
/// completed one, live or expired. A flow started and never completed holds
/// none.
fn holds_a_connection(binding: &UserCredentialBinding) -> bool {
    binding.credential_type == CredentialType::OAuth2
        && matches!(
            binding.status,
            CredentialStatus::Active | CredentialStatus::Expired
        )
}

/// Whether `limits` let a connection be made to `provider`.
fn may_connect(limits: &CredentialTierLimits, provider: &CredentialProvider) -> bool {
    match limits.connection_providers {
        None => true,
        Some(allowed) => allowed
            .iter()
            .any(|p| p.eq_ignore_ascii_case(provider.as_str())),
    }
}

/// A tier refusal as an own server answers it. A tier that cannot be read is
/// the vault being unavailable.
fn own_server_tier_refusal(e: anyhow::Error) -> crate::domain::own_mcp::OwnMcpRefusal {
    use crate::domain::own_mcp::OwnMcpRefusal;
    match e.downcast::<CredentialError>() {
        Ok(CredentialError::TierLimit(sentence)) => OwnMcpRefusal::TierLimit(sentence),
        _ => OwnMcpRefusal::Unavailable,
    }
}

/// The refusal of a new credential or connection past the tier.
fn tier_refusal(message: String) -> anyhow::Result<()> {
    Err(CredentialError::TierLimit(message).into())
}

/// What a grounding answered without (AEGIS ADR-136 G14b).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReachSubject {
    /// `cortex.ground`'s `you.instances`.
    Instances,
    /// Any other grounding tool's `login`.
    Account,
}

impl ReachSubject {
    /// The end of the refusal sentence.
    pub fn sentence(&self) -> &'static str {
        match self {
            Self::Instances => "which instances the token reaches",
            Self::Account => "which account the token belongs to",
        }
    }
}

/// Which act a remote server's grounding of a token serves: a store (or a
/// rotation, by the same rule), or an introspection of a stored binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReachStage {
    /// `store_api_key` or `rotate_credential`: the token is not stored when
    /// its reach is unknown.
    Store,
    /// `introspect_binding`: the stored reach is not rewritten.
    Introspect,
    /// `complete_oauth_connection`: a remote server's OAuth token is not
    /// stored, and its binding stays pending, when its reach is unknown.
    Connect,
}

impl ReachStage {
    /// The opening of every refusal sentence of this stage.
    pub fn prefix(&self) -> &'static str {
        match self {
            Self::Store => "The token was not stored",
            Self::Introspect => "The binding's reach was not rewritten",
            Self::Connect => "The connection was not made",
        }
    }
}

/// Enforce HTTPS on the token URL per RFC 6749 §3.1.2.1, with a development
/// exemption for `http://localhost` / `http://127.0.0.1`.
fn ensure_secure_token_url(token_url: &str) -> Result<(), CredentialError> {
    let parsed =
        Url::parse(token_url).map_err(|e| CredentialError::UnparseableTokenUrl(e.to_string()))?;
    match parsed.scheme() {
        "https" => Ok(()),
        "http" => {
            let host = parsed.host_str().unwrap_or("");
            if host == "localhost" || host == "127.0.0.1" || host == "::1" {
                Ok(())
            } else {
                Err(CredentialError::InsecureTokenUrl(SensitiveUrl::new(
                    token_url,
                )))
            }
        }
        _ => Err(CredentialError::InsecureTokenUrl(SensitiveUrl::new(
            token_url,
        ))),
    }
}

// ============================================================================
// Wire-format types for the token endpoint (RFC 6749 §5.1 / §5.2)
// ============================================================================

/// RFC 6749 §5.1 successful token response. The tokens are held in
/// `SensitiveString`, so the derived `Debug` prints them redacted.
#[derive(Debug, serde::Deserialize)]
struct OAuthTokenResponse {
    access_token: SensitiveString,
    #[allow(dead_code)]
    token_type: String,
    expires_in: Option<u64>,
    refresh_token: Option<SensitiveString>,
    scope: Option<String>,
    /// The OpenID Connect ID token, present when `openid` was requested.
    id_token: Option<SensitiveString>,
}

/// RFC 6749 §5.2 error response.
#[derive(Debug, serde::Deserialize)]
struct OAuthErrorResponse {
    error: String,
    error_description: Option<String>,
}

// ============================================================================
// Command types
// ============================================================================

/// Command object for [`CredentialManagementService::store_api_key`].
///
/// Bundles all parameters to keep the method signature within clippy's
/// `too_many_arguments` limit (max 7).
#[derive(Debug)]
pub struct StoreApiKeyCommand {
    pub owner_user_id: String,
    pub tenant_id: TenantId,
    pub provider: CredentialProvider,
    pub label: String,
    pub scope: CredentialScope,
    pub api_key_value: SensitiveString,
    pub credential_type: CredentialType,
}

/// `POST /v1/credentials/mcp-servers` (AEGIS ADR-137 R1, ADR-158 R14–R15).
pub struct StoreOwnMcpServer {
    pub owner_user_id: String,
    pub tenant_id: TenantId,
    pub name: String,
    pub label: String,
    pub url: String,
    pub scope: CredentialScope,
    /// Set for a personal binding with no template.
    pub token: Option<SensitiveString>,
    pub template: Option<crate::domain::own_mcp::CredentialTemplate>,
    /// The secret JSON object when `template` is set. Not logged.
    pub secret: Option<serde_json::Map<String, serde_json::Value>>,
}

/// The settings an own MCP server is dialled with: its name, label,
/// address and template.
#[derive(Clone, Copy)]
struct OwnServerSettings<'a> {
    /// The name the person gave it.
    name: &'a str,
    /// Its tool family: the name and its scope's short id (ADR-137 Update
    /// 2026-12-05 N1), the server the gateway lists under.
    family: &'a str,
    label: &'a str,
    url: &'a str,
    template: Option<&'a crate::domain::own_mcp::CredentialTemplate>,
}

/// `binding` as an own MCP server's record, with no secret in it.
fn own_server_of(
    binding: &UserCredentialBinding,
) -> crate::domain::provider_read_confirmation::OwnServer {
    crate::domain::provider_read_confirmation::OwnServer {
        binding_id: binding.id.0,
        label: binding.metadata.label.clone(),
        address: binding.metadata.service_url.clone().unwrap_or_default(),
        template: binding.metadata.credential_template.clone(),
        secret_replaced_at: binding.metadata.secret_replaced_at,
    }
}

/// What [`CredentialManagementService::update_own_mcp_server`] changes on
/// an own MCP server (AEGIS ADR-137 R1, R2; ADR-158 R14, R15). A field left
/// `None` keeps its stored value. The token or the secret JSON is not here:
/// it is replaced through `rotate_credential`, and kept as stored.
#[derive(Debug, Default)]
pub struct UpdateOwnMcpServer {
    pub name: Option<String>,
    pub label: Option<String>,
    pub url: Option<String>,
    pub scope: Option<CredentialScope>,
    /// A new template for a templated server; it must place keys the
    /// stored secret JSON holds.
    pub template: Option<crate::domain::own_mcp::CredentialTemplate>,
}

/// Command object for [`CredentialManagementService::create_imap_mailbox`]
/// (AEGIS ADR-125 D1).
#[derive(Debug)]
pub struct CreateImapMailboxCommand {
    pub owner_user_id: String,
    pub tenant_id: TenantId,
    /// Display label; the address when absent.
    pub label: Option<String>,
    pub scope: CredentialScope,
    /// The non-secret settings, stored as the binding's metadata.
    pub settings: MailboxSettings,
    /// The password both servers accept; stored only in OpenBao, under the
    /// field `password`.
    pub password: SensitiveString,
}

/// Command object for [`CredentialManagementService::create_caldav_calendar`]
/// (AEGIS ADR-138 K10).
#[derive(Debug)]
pub struct CreateCalDavCalendarCommand {
    pub owner_user_id: String,
    pub tenant_id: TenantId,
    /// Display label; the account's address when absent (K10a (d)).
    pub label: Option<String>,
    pub scope: CredentialScope,
    /// The CalDAV server's URL, `https` on port 443; stored as given.
    pub url: String,
    /// The user name the server accepts by HTTP Basic; stored only in
    /// OpenBao, under the field `username` (K10a (b)).
    pub username: String,
    /// The password; stored only in OpenBao, under the field `password`.
    pub password: SensitiveString,
}

// ============================================================================
// Return type for OAuth initiation
// ============================================================================

/// Return value of [`CredentialManagementService::initiate_oauth_connection`].
#[derive(Debug)]
pub struct OAuthInitiation {
    /// The provider's authorization URL the client must redirect to.
    /// Prints redacted; serialises as the bare string.
    pub authorization_url: SensitiveUrl,
    /// The opaque CSRF/state token — the client MUST pass this back at callback.
    pub state: String,
}

// ============================================================================
// Who may reach a binding by id
// ============================================================================

/// The caller of a by-id credential operation, as the presentation layer
/// derived it from the authenticated identity.
///
/// A binding is reachable by (a) its owner; (b) where its scope is
/// `team:<uuid>`, an active member of that team to read it, and an active
/// member with a membership-managing role (owner or admin) to rotate it,
/// change its grants or revoke it; (c) an operator — every role reads, only
/// `aegis:admin` and `aegis:operator` write (ADR-073 §3e). Every other
/// caller gets exactly the answer for a binding that does not exist, so an
/// id cannot be probed. Security audit 003, finding F-1; ADR-078.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialActor {
    /// A consumer or tenant-realm user acting as themselves.
    User {
        /// Keycloak `sub` of the caller.
        user_id: String,
        /// The caller's own tenant, as derived from its identity.
        tenant_id: TenantId,
    },
    /// A platform operator. `may_write` is false for `aegis:readonly`.
    Operator { may_write: bool },
}

/// The answer of [`CredentialManagementService::move_to_own_workspace`].
#[derive(Debug)]
pub struct MovedToOwn {
    /// The binding as it is stored now.
    pub binding: UserCredentialBinding,
    /// The team's tenant it was in.
    pub moved_from: TenantId,
}

/// The answer of [`CredentialManagementService::owner_key_value`] (AEGIS
/// ADR-150 V3).
pub enum OwnerKeyValue {
    /// No such binding, or one that is not the caller's own: answered
    /// exactly as for a binding that does not exist, so an id cannot be
    /// probed. A team binding the caller is only a member of is here.
    NotFound,
    /// The caller's own binding, which the vault does not answer: a type
    /// other than `secret`, a team scope, a reach, or a status other than
    /// `active`. The binding is carried for the audit row only.
    NotReadable(Box<UserCredentialBinding>),
    /// The caller's own personal, active `secret` binding with no reach,
    /// and its stored `value`.
    Value {
        binding: Box<UserCredentialBinding>,
        value: SensitiveString,
    },
}

/// Whether the vault answers `binding`'s value to its owner (V3): a
/// personal, active `secret` binding whose metadata names no reach.
pub fn owner_may_read_value(binding: &UserCredentialBinding) -> bool {
    binding.credential_type == CredentialType::Secret
        && binding.scope == CredentialScope::Personal
        && binding.status == CredentialStatus::Active
        && binding.metadata.reach.is_none()
}

/// What a by-id operation does to a binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BindingAccess {
    /// Read the binding's metadata or its grants.
    Read,
    /// Rotate the secret, change the grants, or revoke the binding.
    Manage,
}

// ============================================================================
// Service Trait
// ============================================================================

/// Primary interface for managing user-owned third-party credential bindings
/// (BC-11 Secrets & Identity Management, ADR-078).
///
/// All methods are async and return `anyhow::Result` so that database,
/// validation, and secret-store errors propagate cleanly to callers.
///
/// # See Also
///
/// `StandardCredentialManagementService` — the production implementation.
#[async_trait]
pub trait CredentialManagementService: Send + Sync {
    /// Store an API key in OpenBao and create a new [`UserCredentialBinding`].
    ///
    /// Returns the [`CredentialBindingId`] of the newly created binding.
    async fn store_api_key(&self, cmd: StoreApiKeyCommand) -> anyhow::Result<CredentialBindingId>;

    /// Store a person's, team's, or tenant's own remote MCP server
    /// (AEGIS ADR-137 R1, R2, R7 and ADR-158 R14, R15).
    async fn store_own_mcp_server(
        &self,
        cmd: StoreOwnMcpServer,
    ) -> Result<UserCredentialBinding, crate::domain::own_mcp::OwnMcpRefusal>;

    /// Edit an own MCP server's settings: its name, label, address, scope
    /// and template (AEGIS ADR-137 R1, R2, R7; ADR-158 R14, R15). `actor`
    /// must be able to manage the binding; anyone else is answered
    /// [`OwnMcpRefusal::NotFound`](crate::domain::own_mcp::OwnMcpRefusal),
    /// as for a binding that does not exist. The settings are checked as a
    /// store checks them, with R2's refusals; a widened scope is refused
    /// [`Forbidden`](crate::domain::own_mcp::OwnMcpRefusal) to anyone who
    /// may not store at that scope (R14). A change of what the gateway dials
    /// (the name, the address or the template) lists the server's tools with
    /// the stored credential first (R7), and nothing is saved when the
    /// listing is refused. A scope that belongs to another tenant moves the
    /// server there under its id, with its secret; only the person who added
    /// a team's server, or an operator, makes it personal.
    async fn update_own_mcp_server(
        &self,
        actor: &CredentialActor,
        binding_id: &CredentialBindingId,
        cmd: UpdateOwnMcpServer,
    ) -> Result<UserCredentialBinding, crate::domain::own_mcp::OwnMcpRefusal>;

    /// The tools an own MCP server lists now, through the gateway's
    /// `ListTools` with the binding's stored credential (ADR-137 R6, R7),
    /// named as the platform calls them (`<name>.<tool>`). Nothing is kept.
    /// `actor` must be able to read the binding.
    async fn own_mcp_tools(
        &self,
        actor: &CredentialActor,
        binding_id: &CredentialBindingId,
    ) -> Result<Vec<crate::domain::own_mcp::OwnMcpTool>, crate::domain::own_mcp::OwnMcpRefusal>;

    /// Create an `imap` mailbox binding (AEGIS ADR-125 D1) after an IMAP
    /// session (LOGIN, SELECT INBOX, LOGOUT) and an SMTP session (EHLO,
    /// AUTH, QUIT) both succeed with the supplied settings and password.
    /// Either refusal is [`CredentialError::MailboxUnreachable`] and nothing
    /// is stored. The password is written only to OpenBao, under `password`.
    async fn create_imap_mailbox(
        &self,
        cmd: CreateImapMailboxCommand,
    ) -> anyhow::Result<UserCredentialBinding>;

    /// Create a `calendar` binding of provider `caldav` (AEGIS ADR-138
    /// K10) after the account's server, held to the address rule, answers a
    /// `PROPFIND` authenticated by HTTP Basic naming a calendar home set. A
    /// URL outside the rule is [`CredentialError::CalendarHostNotAllowed`]
    /// and nothing is dialled; a refusal is
    /// [`CredentialError::CalendarUnreachable`]; either way nothing is
    /// stored. The user name and password are written only to OpenBao.
    async fn create_caldav_calendar(
        &self,
        cmd: CreateCalDavCalendarCommand,
    ) -> anyhow::Result<UserCredentialBinding>;

    /// Store a person's own connection that holds an App's key (AEGIS
    /// ADR-157, Update of 2026-12-30, R12). The ids and the key are checked
    /// here; the key is written to OpenBao alone, under `private_key`, and is
    /// sent nowhere. The default stores none.
    async fn store_app_connection(
        &self,
        _cmd: StoreAppConnection,
    ) -> anyhow::Result<UserCredentialBinding> {
        Err(anyhow!("this service keeps no App's connection"))
    }

    /// Replace the key, and the App and installation it is for, of
    /// `owner_user_id`'s own connection. `None` when there is no such
    /// connection of theirs: neither a team's manager nor an operator
    /// replaces another person's. The default has none.
    async fn replace_app_connection(
        &self,
        _owner_user_id: &str,
        _tenant_id: &TenantId,
        _binding_id: &CredentialBindingId,
        _key: AppKey,
    ) -> anyhow::Result<Option<UserCredentialBinding>> {
        Ok(None)
    }

    /// The binding's OAuth access token (ADR-125 D3): the stored one when
    /// its `expires_at` is more than 60 seconds away, otherwise a fresh one
    /// from the provider's token endpoint, written back to the same OpenBao
    /// path. A refresh answered `invalid_grant` (or impossible for want of a
    /// refresh token) sets the binding `Expired` and publishes
    /// [`CredentialEvent::CredentialExpired`].
    async fn access_token_for(
        &self,
        binding_id: &CredentialBindingId,
    ) -> anyhow::Result<SensitiveString>;

    /// Begin an OAuth2 PKCE authorisation flow for `provider`.
    ///
    /// Creates a pending binding row, stores the PKCE verifier, and returns the
    /// constructed authorization URL + opaque state token.
    async fn initiate_oauth_connection(
        &self,
        owner_user_id: &str,
        tenant_id: &TenantId,
        provider: CredentialProvider,
        redirect_uri: String,
    ) -> anyhow::Result<OAuthInitiation>;

    /// Complete an OAuth2 PKCE flow using the `code` and `state` returned by the
    /// provider's callback, for the caller `caller_user_id` in `caller_tenant_id`.
    ///
    /// Looks up the pending state, exchanges the code, stores the token in
    /// OpenBao, and transitions the binding to `Active`. A caller who is not
    /// the binding's owner in the binding's tenant is refused with
    /// [`CredentialError::OAuthStateNotOwned`] before the exchange: nothing
    /// is stored and the pending state is deleted (ITEM-72). A connection
    /// the person's tier no longer allows, because another flow completed
    /// first, is refused the same way with [`CredentialError::TierLimit`]
    /// (ADR-078 SD5).
    async fn complete_oauth_connection(
        &self,
        caller_user_id: &str,
        caller_tenant_id: &TenantId,
        state: &str,
        code: &str,
    ) -> anyhow::Result<CredentialBindingId>;

    /// Rotate the underlying secret value in OpenBao for an existing binding.
    ///
    /// The [`CredentialBindingId`] is stable; only the stored secret value changes.
    /// An own MCP server's new token, or its new secret JSON placed by its
    /// template, lists the server's tools first (AEGIS ADR-137 R7, as a
    /// store); a refusal is an [`OwnMcpRefusal`](crate::domain::own_mcp::OwnMcpRefusal)
    /// and the stored value is kept.
    async fn rotate_credential(
        &self,
        actor: &CredentialActor,
        binding_id: &CredentialBindingId,
        new_value: SensitiveString,
    ) -> anyhow::Result<()>;

    /// Grant `target` access to use the credential.
    ///
    /// Returns the new [`CredentialGrantId`].
    async fn add_grant(
        &self,
        actor: &CredentialActor,
        binding_id: &CredentialBindingId,
        target: GrantTarget,
        granted_by: String,
    ) -> anyhow::Result<CredentialGrantId>;

    /// Revoke a single grant by id.
    async fn revoke_grant(
        &self,
        actor: &CredentialActor,
        binding_id: &CredentialBindingId,
        grant_id: &CredentialGrantId,
    ) -> anyhow::Result<()>;

    /// Revoke the entire binding: clears all grants, deletes the secret from
    /// OpenBao, and marks the binding `Revoked`.
    async fn revoke_binding(
        &self,
        actor: &CredentialActor,
        binding_id: &CredentialBindingId,
    ) -> anyhow::Result<()>;

    /// Rename a binding of any type: `label`, its surrounding space removed,
    /// is what the binding is listed as. A blank or too long label is
    /// [`CredentialError::LabelRefused`] and nothing changes; `actor` must be
    /// able to manage the binding.
    async fn relabel_binding(
        &self,
        actor: &CredentialActor,
        binding_id: &CredentialBindingId,
        label: &str,
    ) -> anyhow::Result<UserCredentialBinding>;

    /// What names the connection `binding_id`, which `actor` keeps for
    /// themselves alone in a team's workspace, and would stop working if
    /// they moved it out. Refused as [`Self::move_to_own_workspace`] is.
    async fn named_by(
        &self,
        actor: &CredentialActor,
        binding_id: &CredentialBindingId,
    ) -> anyhow::Result<NamedBy>;

    /// Move the connection `binding_id`, of any type, which `actor` keeps for
    /// themselves alone in a team's workspace, to their own workspace, under
    /// its id and with its secret (Zaru ADR-0085 S9). Nobody else moves it,
    /// an operator included: they are answered as for an id that does not
    /// exist. `told` are the ids of what the person was told names it; when
    /// more does, that is [`CredentialError::NamedByMore`]. It is held to
    /// the person's own tier first. A refusal changes nothing.
    async fn move_to_own_workspace(
        &self,
        actor: &CredentialActor,
        binding_id: &CredentialBindingId,
        told: &[uuid::Uuid],
    ) -> anyhow::Result<MovedToOwn>;

    /// The OAuth providers this node's registry serves, by name and display
    /// name, never a client id or secret (AEGIS ADR-125, Update of
    /// 2026-10-04, clause 2).
    fn oauth_providers(&self) -> Vec<OAuthProviderListing>;

    /// List all bindings owned by `owner_user_id` within `tenant_id`.
    async fn list_bindings(
        &self,
        tenant_id: &TenantId,
        owner_user_id: &str,
    ) -> anyhow::Result<Vec<UserCredentialBinding>>;

    /// Load a single binding by id, or `None` if it does not exist or
    /// `actor` may not read it (see [`CredentialActor`]).
    async fn get_binding(
        &self,
        actor: &CredentialActor,
        binding_id: &CredentialBindingId,
    ) -> anyhow::Result<Option<UserCredentialBinding>>;

    /// The value of `binding_id` for its owner, the person `owner_user_id`
    /// in `tenant_id`, under AEGIS ADR-150 V3's conditions: answered only
    /// for the caller's own personal, active `secret` binding with no
    /// reach, read through the secrets manager with an access context
    /// naming the caller. Anyone else's binding, a team binding and an id
    /// that does not exist are [`OwnerKeyValue::NotFound`]. An error means
    /// the binding store or the secret store could not be read.
    ///
    /// The default answers none: an implementation that does not keep
    /// values answers every id as one that does not exist.
    async fn owner_key_value(
        &self,
        owner_user_id: &str,
        tenant_id: &TenantId,
        binding_id: &CredentialBindingId,
    ) -> anyhow::Result<OwnerKeyValue> {
        let _ = (owner_user_id, tenant_id, binding_id);
        Ok(OwnerKeyValue::NotFound)
    }

    /// Ground the binding's token at the remote server its provider names
    /// again and rewrite its `reach` (AEGIS ADR-132 (7a) S2, "and on
    /// demand"). `actor` must be able to manage the binding; anyone else is
    /// answered as for a binding that does not exist. A binding whose
    /// provider is not a remote server is
    /// [`CredentialError::NotARemoteServerBinding`]; a grounding that gives
    /// no reach leaves the stored one unchanged.
    async fn introspect_binding(
        &self,
        actor: &CredentialActor,
        binding_id: &CredentialBindingId,
    ) -> anyhow::Result<UserCredentialBinding>;
}

// ============================================================================
// A tool call's credential (AEGIS ADR-132's Update (3), H1)
// ============================================================================

/// Who a tool call acts for, as its credential's grant is checked: the
/// acting user in their tenant, the calling agent, and the workflow the
/// call runs in, if any (AEGIS ADR-132 H4's acting identity).
#[derive(Debug, Clone, Copy)]
pub struct ToolCallActor<'a> {
    pub tenant_id: &'a TenantId,
    /// The person the run acts for: the Keycloak subject that owns bindings.
    pub user_id: &'a str,
    pub agent_id: AgentId,
    pub workflow_id: Option<uuid::Uuid>,
    /// What the execution's dispatch chose for this server (Zaru ADR-0055
    /// D15): a binding, none, or nothing, which reaches no binding (Zaru
    /// ADR-0071 D1 (b)).
    pub context: crate::domain::execution::ContextChoice,
}

/// For whom a binding's value is read inside the orchestrator (AEGIS ADR-150
/// V5, V7).
#[derive(Debug, Clone, Copy)]
enum ValueReader<'a> {
    /// A tool call inside a run: the read names the run's person, the
    /// execution and the calling agent, and writes one `vault.tool_value_used`
    /// row.
    Run {
        execution_id: uuid::Uuid,
        user_id: &'a str,
        agent_id: AgentId,
    },
    /// A read V5 does not cover (a call that belongs to no run, a mail or
    /// calendar tool's account): under the platform's own context, with no
    /// row.
    Platform,
}

impl ValueReader<'_> {
    /// The access context the secret store's read is made under.
    fn access_context(&self) -> AccessContext {
        match self {
            ValueReader::Run {
                execution_id,
                user_id,
                agent_id,
            } => AccessContext::for_execution(
                *user_id,
                crate::domain::execution::ExecutionId(*execution_id),
                *agent_id,
            ),
            ValueReader::Platform => AccessContext::system(CREDENTIAL_SERVICE),
        }
    }
}

/// The name the credential service's own secret-store reads are made under.
const CREDENTIAL_SERVICE: &str = "aegis-credential-service";

/// The credential a remote tool server's call carries (AEGIS ADR-132 H1):
/// resolved by the orchestrator, which owns the bindings and the vault, and
/// checked against the binding's grants where the secret is read.
#[async_trait]
pub trait ToolCredentialSource: Send + Sync {
    /// The acting user's credential for the tool server `server`, as the
    /// execution's choice for the server names it (Zaru ADR-0055 D15, Zaru
    /// ADR-0071 D1 (a), (b)): a chosen binding is the credential when it is
    /// the acting user's own active binding for the server in the tenant,
    /// and `Ok(None)` otherwise; a choice of none, and a choice of nothing,
    /// answer `Ok(None)` whatever is granted, since a grant names no binding
    /// for a run (the grant path of AEGIS ADR-132 S6 is closed). `Ok(None)`
    /// also when the chosen binding's OAuth token can no longer be
    /// refreshed: the call is then refused, and no other credential path is
    /// tried. An `OAuth2` binding answers its access token, refreshed when
    /// it is within 60 seconds of `expires_at` (`access_token_for`); any
    /// other answers its `token` or `value` field.
    async fn tool_server_credential(
        &self,
        actor: &ToolCallActor<'_>,
        server: &str,
    ) -> anyhow::Result<Option<SensitiveString>>;

    /// The credential for `server` of a call made inside the run
    /// `execution_id`, chosen exactly as [`Self::tool_server_credential`]
    /// chooses it, the binding's value read for the run's person and the
    /// execution, and that use recorded as one `vault.tool_value_used` row
    /// naming the execution (AEGIS ADR-150 V5, V7). The default answers as
    /// [`Self::tool_server_credential`] does, for a source that keeps no
    /// vault and so records no use.
    async fn run_tool_server_credential(
        &self,
        actor: &ToolCallActor<'_>,
        server: &str,
        execution_id: uuid::Uuid,
    ) -> anyhow::Result<Option<SensitiveString>> {
        let _ = execution_id;
        self.tool_server_credential(actor, server).await
    }

    /// The credential for `server` with which the run `execution_id` gives
    /// back its execution token at its end (AEGIS ADR-147 Update
    /// `execution-token-2026-10-17` X4): chosen, read and recorded as
    /// [`Self::run_tool_server_credential`] does it, but also when the person
    /// no longer acts in the workspace, since the call only takes a right
    /// away. For that call alone. The default answers as
    /// [`Self::run_tool_server_credential`] does.
    async fn credential_to_revoke_with(
        &self,
        actor: &ToolCallActor<'_>,
        server: &str,
        execution_id: uuid::Uuid,
    ) -> anyhow::Result<Option<SensitiveString>> {
        self.run_tool_server_credential(actor, server, execution_id)
            .await
    }

    /// The acting person's own Active bindings of the provider `server` in
    /// the tenant, each with its context name (AEGIS ADR-132 Update (13)
    /// S11c) and what it reaches: what a run's listing, a call's
    /// `_context` and the start's check read a chosen binding by. The
    /// default answers none, so no chosen binding resolves through a source
    /// that does not override it.
    async fn context_bindings(
        &self,
        _tenant_id: &TenantId,
        _user_id: &str,
        _server: &str,
    ) -> anyhow::Result<Vec<ContextBinding>> {
        Ok(Vec::new())
    }

    /// Whether the connection `id` was deleted, so that a refusal of a
    /// choice of it can say so (Zaru ADR-0085 S10). One that is stored, in
    /// whatever state and whoever's, is not. The default says of none that
    /// it is gone.
    async fn is_gone(&self, _id: &CredentialBindingId) -> anyhow::Result<bool> {
        Ok(false)
    }

    /// The person's own credential for `server` on a call that belongs to no
    /// execution and chose nothing (a remote client acting as the person,
    /// Zaru ADR-0069 D4): the secret of their newest Active binding whose
    /// provider is the server, in the tenant, no grant needed, since no grant
    /// can name the session's own agent. `Ok(None)` when they hold none, or
    /// when its OAuth token can no longer be refreshed. The default answers
    /// none.
    /// The headers and dial URL for a person's, team's, or tenant's own MCP
    /// server, or `Ok(None)` when the caller may not use one. The secret
    /// JSON is not in the headers. The default answers none.
    async fn own_mcp_handover(
        &self,
        _tenant_id: &TenantId,
        _user_id: &str,
        _server: &str,
        _chosen: Option<CredentialBindingId>,
    ) -> anyhow::Result<Option<crate::domain::own_mcp::OwnMcpHandover>> {
        Ok(None)
    }

    /// The binding [`Self::own_mcp_handover`] would use, as it is stored: its
    /// name and address, with no secret read. The default answers none.
    async fn own_mcp_server(
        &self,
        _tenant_id: &TenantId,
        _user_id: &str,
        _server: &str,
        _chosen: Option<CredentialBindingId>,
    ) -> anyhow::Result<Option<crate::domain::provider_read_confirmation::OwnServer>> {
        Ok(None)
    }

    async fn own_server_credential(
        &self,
        _tenant_id: &TenantId,
        _user_id: &str,
        _server: &str,
    ) -> anyhow::Result<Option<SensitiveString>> {
        Ok(None)
    }

    /// The person's own Active connections that hold an App's key, oldest
    /// first: those a plan or an apply may name (AEGIS ADR-157, Update of
    /// 2026-12-30, R12). No other method here answers one. The default has
    /// none.
    async fn app_connections(
        &self,
        _tenant_id: &TenantId,
        _user_id: &str,
    ) -> anyhow::Result<Vec<crate::domain::app_connection::AppConnection>> {
        Ok(Vec::new())
    }

    /// A short-lived token of the App's connection `call` names, with the
    /// rights it asks for and no others; else why there is none, in words
    /// that hold neither key nor token. The default has none.
    async fn app_token(&self, _call: &AppTokenCall<'_>) -> Result<SensitiveString, String> {
        Err("this node keeps no App's connection".to_string())
    }

    /// Keep the execution token minted for the workflow execution
    /// `execution_id` of `user_id` in the secret store, keyed by the
    /// execution id (AEGIS ADR-147 Update `execution-token-2026-10-17`
    /// X3), never in the execution record, an event or a log. The default
    /// keeps none and refuses, so a run on a source that cannot keep it is
    /// refused at its start.
    async fn store_execution_token(
        &self,
        _tenant_id: &TenantId,
        _user_id: &str,
        _execution_id: uuid::Uuid,
        _token: &ExecutionToken,
    ) -> anyhow::Result<()> {
        Err(anyhow!(
            "this node's credential source keeps no execution token"
        ))
    }

    /// The execution token kept for `execution_id` of `user_id` (X3), or
    /// `Ok(None)` when it holds none. The default holds none.
    async fn execution_token(
        &self,
        _tenant_id: &TenantId,
        _user_id: &str,
        _execution_id: uuid::Uuid,
    ) -> anyhow::Result<Option<ExecutionToken>> {
        Ok(None)
    }

    /// Delete the execution token kept for `execution_id` of `user_id`
    /// (X4); a token already gone is no failure. The default holds none.
    async fn delete_execution_token(
        &self,
        _tenant_id: &TenantId,
        _user_id: &str,
        _execution_id: uuid::Uuid,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

/// The binding key a tool's connection family is chosen and connected under
/// (Zaru ADR-0069 D1): `imap` for a `mail.*` tool (a mailbox of either form),
/// `caldav` for a `calendar.*` tool (a calendar account), and the server's
/// name for a tool of a registered remote server (`<server>.<tool>`). `None`
/// for a tool of no connection family (`web.*`, `aegis.*`, the built-ins).
pub fn connection_key<'a>(tool_name: &'a str, remote_servers: &[String]) -> Option<&'a str> {
    let (family, tool) = tool_name.split_once('.')?;
    if tool.is_empty() {
        return None;
    }
    match family {
        "mail" => Some(CredentialProvider::IMAP),
        "calendar" => Some(CALENDAR_CHOICE_KEY),
        server if remote_servers.iter().any(|name| name == server) => Some(family),
        _ => None,
    }
}

/// The sentence a call for a family its person has not connected is refused
/// with (Zaru ADR-0069 D3), naming the family as a person reads it and the
/// page where it is connected. A remote server's `key` is the name a person
/// reads it by: its configured `display_name`, or its name.
pub fn not_connected_sentence(key: &str) -> String {
    let what = match key {
        CredentialProvider::IMAP => "a mailbox",
        CALENDAR_CHOICE_KEY => "a calendar",
        "github" => "GitHub",
        server => server,
    };
    format!(
        "You have not connected {what} to Zaru. Connect it on the Connections page in Zaru Web (ask.myzaru.com/vault/connections), then try again."
    )
}

/// A family as a person reads it after "your" (Zaru ADR-0071 D1 (e)):
/// `imap` is a mailbox, `caldav` a calendar, and a remote server the name
/// a person reads it by, which its caller passes as `key` (its configured
/// `display_name`, or its name).
fn your_family(key: &str) -> &str {
    match key {
        CredentialProvider::IMAP => "mailbox",
        CALENDAR_CHOICE_KEY => "calendar",
        "github" => "GitHub",
        server => server,
    }
}

/// The sentence a run's or a schedule's call is refused with when nothing
/// the run carries names a binding of the family `key` (Zaru ADR-0071 D1
/// (a), (b), (e)): a run reaches a connection only when its profile, or the
/// bindings chosen one by one, name it.
pub fn no_profile_names_sentence(key: &str) -> String {
    format!(
        "This run has no profile that names your {}. Choose a profile that names it, then start the run again.",
        your_family(key)
    )
}

/// The sentence the person's own chat turn is refused with when it chose
/// nothing of the family `key`, which the person has connected (Zaru
/// ADR-0071 D2, in ADR-0070 D2's words for a family connected but not
/// chosen).
pub fn not_chosen_sentence(key: &str) -> String {
    format!(
        "Your {} is connected but not chosen for this conversation.",
        your_family(key)
    )
}

/// The sentence the person's own chat turn on a profile is refused with when
/// the profile names no usable connection of the family `key` (AEGIS ADR-140
/// D6), which the person has connected.
pub fn not_in_profile_sentence(key: &str) -> String {
    format!(
        "The profile chosen for this conversation does not name your {}, or names one that cannot be used in this workspace. Change the profile, or choose another one.",
        your_family(key)
    )
}

/// The sentence a call on an API key is refused with when neither the
/// key's profile nor the request names a binding of the call's family
/// (Zaru ADR-0071 D1 (e), D3).
pub const KEY_REACHES_NONE: &str = "This key reaches none of your connections. Choose a profile for it on the API keys page in Zaru Web, or name one in the request.";

/// What a refusal for a family its person has not connected needs (Zaru
/// ADR-0070 D1 (a) to (c)), from the same binding key as
/// [`not_connected_sentence`]: `imap` is a mailbox, `caldav` a calendar, a
/// server's key its own name; every family is connected on the Connections
/// page.
pub fn connection_needs(key: &str) -> crate::domain::seal_session::RefusalNeeds {
    let family = match key {
        CredentialProvider::IMAP => "mailbox",
        CALENDAR_CHOICE_KEY => "calendar",
        server => server,
    };
    crate::domain::seal_session::RefusalNeeds::connection(family)
}

/// A mail tool's mailbox (AEGIS ADR-125 D4 and its Update of 2026-10-07
/// clauses 7, 8 and 10): a mailbox binding of the acting person, its
/// settings and how its sessions authenticate (an `imap` binding's
/// password, or an OAuth binding's access token for XOAUTH2).
pub struct ToolMailbox {
    pub binding_id: CredentialBindingId,
    pub settings: crate::domain::credential::MailboxSettings,
    pub auth: MailAuth,
}

/// Whether `binding` is a mailbox (AEGIS ADR-125's Update of 2026-10-07
/// clause 10, 8b): it carries mailbox settings, and it is either an `imap`
/// `mailbox` binding (D1) or an OAuth binding whose callback found Google's
/// mail scope granted and gave it Google's settings (8a).
pub fn is_mailbox_binding(binding: &UserCredentialBinding) -> bool {
    binding.metadata.mailbox.is_some()
        && match binding.credential_type {
            CredentialType::Mailbox => binding.provider == CredentialProvider::imap(),
            CredentialType::OAuth2 => true,
            _ => false,
        }
}

/// Whether `binding` is a calendar account (AEGIS ADR-138 K4, K10): it
/// carries calendar settings, and it is either an OAuth binding whose
/// callback found the calendar scope granted (K4) or a `calendar` binding
/// of provider `caldav` connected by password (K10).
pub fn is_calendar_binding(binding: &UserCredentialBinding) -> bool {
    binding.metadata.calendar.is_some()
        && match binding.credential_type {
            CredentialType::OAuth2 => true,
            CredentialType::Calendar => binding.provider == CredentialProvider::caldav(),
            _ => false,
        }
}

/// The key a run's or a conversation's chosen calendar accounts are read
/// under (AEGIS ADR-138 K5a), whatever the binding's provider.
pub const CALENDAR_CHOICE_KEY: &str = "caldav";

/// A calendar tool's account (AEGIS ADR-138 K5a, K6): a calendar binding of
/// the acting person ([`is_calendar_binding`]), its CalDAV settings, how its
/// requests authenticate (the OAuth access token as a bearer, or the user
/// name and password of a binding connected by password by HTTP Basic,
/// K10).
pub struct ToolCalendar {
    pub binding_id: CredentialBindingId,
    pub settings: crate::domain::credential::CalendarSettings,
    pub auth: CalDavAuth,
}

/// Answers the calendar account a calendar tool's `account` argument names
/// (AEGIS ADR-138 K5a), as [`ToolMailboxSource`] answers a mailbox.
#[async_trait]
pub trait ToolCalendarSource: Send + Sync {
    /// `binding_id` when it is the acting person's own Active calendar
    /// account in the tenant, with the access token `access_token_for`
    /// answers (refreshed within 60 seconds of expiry); `Ok(None)` for
    /// anything else, another person's binding and a binding whose token can
    /// no longer be refreshed included. Whether the call may use it (the
    /// run's choice) is the calendar tools' decision.
    async fn tool_calendar(
        &self,
        actor: &ToolCallActor<'_>,
        binding_id: &CredentialBindingId,
    ) -> anyhow::Result<Option<ToolCalendar>>;

    /// The acting person's own Active calendar accounts in the tenant,
    /// oldest first, each with its context name (ADR-132 Update (13) S11c),
    /// so `account` may name a chosen one by name. The default answers none.
    async fn calendar_contexts(
        &self,
        _tenant_id: &TenantId,
        _user_id: &str,
    ) -> anyhow::Result<Vec<ContextBinding>> {
        Ok(Vec::new())
    }
}

/// Answers the mailbox a mail tool's `mailbox` argument names (AEGIS
/// ADR-125 D4, its Update of 2026-10-07 clause 7).
#[async_trait]
pub trait ToolMailboxSource: Send + Sync {
    /// `binding_id` when it is the acting person's own Active mailbox in the
    /// tenant ([`is_mailbox_binding`]: an `imap` binding with its password,
    /// or an OAuth binding with mailbox settings and the access token
    /// `access_token_for` answers, refreshed within 60 seconds of expiry);
    /// `Ok(None)` for anything else, another person's binding and an OAuth
    /// binding whose token can no longer be refreshed included. Whether the
    /// call may use it (the run's choice) is the mail tools' decision.
    async fn tool_mailbox(
        &self,
        actor: &ToolCallActor<'_>,
        binding_id: &CredentialBindingId,
    ) -> anyhow::Result<Option<ToolMailbox>>;

    /// The acting person's own Active mailboxes in the tenant (`imap`
    /// bindings and OAuth mailboxes together, ADR-125's Update of
    /// 2026-10-07 clause 10, 8b), each with its context name (AEGIS ADR-125's Update of 2026-10-07 (2)
    /// clause 2, ADR-132 Update (13) S11c), so a mail tool's `mailbox` may
    /// name a chosen mailbox by name. The default answers none.
    async fn mailbox_contexts(
        &self,
        _tenant_id: &TenantId,
        _user_id: &str,
    ) -> anyhow::Result<Vec<ContextBinding>> {
        Ok(Vec::new())
    }
}

/// One of the acting person's bindings as a context: its id, its name (AEGIS
/// ADR-132 Update (13) S11c) and what its token reaches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextBinding {
    pub id: CredentialBindingId,
    pub name: String,
    pub reach: Option<crate::domain::credential::BindingReach>,
}

impl ContextBinding {
    /// What the binding reaches, as a `_context` description says it
    /// (S11j): the instance's slug, "every instance", the account's login
    /// (AEGIS ADR-136 G14b), or "unknown".
    pub fn reach_text(&self) -> String {
        match &self.reach {
            Some(reach) => match reach.kind {
                crate::domain::credential::ReachKind::Apex => "every instance".to_string(),
                crate::domain::credential::ReachKind::Instance => reach
                    .instance_slug
                    .clone()
                    .unwrap_or_else(|| "unknown".to_string()),
                crate::domain::credential::ReachKind::Account => {
                    reach.login.clone().unwrap_or_else(|| "unknown".to_string())
                }
                crate::domain::credential::ReachKind::Server => {
                    reach.host.clone().unwrap_or_else(|| "unknown".to_string())
                }
            },
            None => "unknown".to_string(),
        }
    }
}

/// The first eight hex digits of a binding's id, by which a binding with no
/// label, two with one label, and a binding that resolves no name are told
/// apart (AEGIS ADR-132 Update (13) S11c, S11f).
pub fn binding_digits(id: &CredentialBindingId) -> String {
    id.0.simple().to_string()[..8].to_string()
}

/// The context names of a person's active bindings of one server, in the
/// order given (AEGIS ADR-132 Update (13) S11c): each label with
/// surrounding space removed; a label equal to another's ignoring case is
/// followed by `" (<first eight hex digits>)"`; an empty label is the eight
/// digits alone.
pub fn context_names(bindings: &[(CredentialBindingId, &str)]) -> Vec<String> {
    let folded: Vec<String> = bindings
        .iter()
        .map(|(_, label)| label.trim().to_lowercase())
        .collect();
    bindings
        .iter()
        .enumerate()
        .map(|(i, (id, label))| {
            let label = label.trim();
            if label.is_empty() {
                return binding_digits(id);
            }
            let shared = folded
                .iter()
                .enumerate()
                .any(|(j, other)| j != i && *other == folded[i]);
            if shared {
                format!("{label} ({})", binding_digits(id))
            } else {
                label.to_string()
            }
        })
        .collect()
}

#[async_trait]
impl ToolCredentialSource for StandardCredentialManagementService {
    async fn tool_server_credential(
        &self,
        actor: &ToolCallActor<'_>,
        server: &str,
    ) -> anyhow::Result<Option<SensitiveString>> {
        match self.chosen_server_binding(actor, server).await? {
            Some(binding) => self.binding_secret(binding, ValueReader::Platform).await,
            None => Ok(None),
        }
    }

    async fn run_tool_server_credential(
        &self,
        actor: &ToolCallActor<'_>,
        server: &str,
        execution_id: uuid::Uuid,
    ) -> anyhow::Result<Option<SensitiveString>> {
        match self.chosen_server_binding(actor, server).await? {
            Some(binding) => {
                self.binding_secret(
                    binding,
                    ValueReader::Run {
                        execution_id,
                        user_id: actor.user_id,
                        agent_id: actor.agent_id,
                    },
                )
                .await
            }
            None => Ok(None),
        }
    }

    async fn credential_to_revoke_with(
        &self,
        actor: &ToolCallActor<'_>,
        server: &str,
        execution_id: uuid::Uuid,
    ) -> anyhow::Result<Option<SensitiveString>> {
        let crate::domain::execution::ContextChoice::Binding(id) = actor.context else {
            return Ok(None);
        };
        match self.own_active_binding(actor, &id, server).await? {
            Some(binding) => {
                self.binding_secret(
                    binding,
                    ValueReader::Run {
                        execution_id,
                        user_id: actor.user_id,
                        agent_id: actor.agent_id,
                    },
                )
                .await
            }
            None => Ok(None),
        }
    }

    async fn context_bindings(
        &self,
        tenant_id: &TenantId,
        user_id: &str,
        server: &str,
    ) -> anyhow::Result<Vec<ContextBinding>> {
        // The key `imap` chooses mailboxes of either form (ADR-125's Update
        // of 2026-10-07 clause 10, 8b): the start check and the run's
        // mailbox names read the same pool as the mail tools.
        if server == CredentialProvider::IMAP {
            return self.active_mailbox_bindings(tenant_id, user_id).await;
        }
        // The key `caldav` chooses calendar accounts whatever their provider
        // (AEGIS ADR-138 K5a): the start check and the run's account names
        // read the same pool as the calendar tools.
        if server == CALENDAR_CHOICE_KEY {
            return self.active_calendar_bindings(tenant_id, user_id).await;
        }
        self.active_context_bindings(tenant_id, user_id, &CredentialProvider::new(server))
            .await
    }

    async fn is_gone(&self, id: &CredentialBindingId) -> anyhow::Result<bool> {
        Ok(self.repo.find_by_id(id).await?.is_none())
    }

    async fn app_connections(
        &self,
        tenant_id: &TenantId,
        user_id: &str,
    ) -> anyhow::Result<Vec<crate::domain::app_connection::AppConnection>> {
        self.apps_of(tenant_id, user_id).await
    }

    async fn app_token(&self, call: &AppTokenCall<'_>) -> Result<SensitiveString, String> {
        self.token_of_app(call).await
    }

    async fn own_mcp_handover(
        &self,
        tenant_id: &TenantId,
        user_id: &str,
        server: &str,
        chosen: Option<CredentialBindingId>,
    ) -> anyhow::Result<Option<crate::domain::own_mcp::OwnMcpHandover>> {
        use crate::domain::own_mcp::{
            bearer_header, check_handed_total, substitute, OwnMcpHandover, OwnMcpRefusal,
        };
        let Some(binding) = self
            .usable_own_server(tenant_id, user_id, server, chosen)
            .await?
        else {
            return Ok(None);
        };
        let stored = own_server_of(&binding);
        let url = stored.address.clone();
        let template = stored.template.clone();
        let binding_id = binding.id;
        let label = stored.label.clone();
        let Some(value) = self.binding_secret(binding, ValueReader::Platform).await? else {
            return Ok(None);
        };
        let named = |r: OwnMcpRefusal| anyhow::Error::new(r.of_stored_server(&label, server));
        let (headers, query) = if let Some(template) = template.as_ref() {
            let parsed: serde_json::Value = serde_json::from_str(value.expose())
                .map_err(|e| anyhow!("own MCP secret is not JSON: {e}"))?;
            let object = parsed
                .as_object()
                .ok_or_else(|| anyhow!("own MCP secret is not a JSON object"))?;
            let mut strings = std::collections::BTreeMap::new();
            for (key, item) in object {
                let Some(text) = item.as_str() else {
                    continue;
                };
                strings.insert(key.clone(), text.to_string());
            }
            substitute(template, &strings).map_err(named)?
        } else {
            (
                vec![bearer_header(value.expose()).map_err(named)?],
                Vec::new(),
            )
        };
        let server_url = if query.is_empty() {
            url
        } else {
            let mut parsed = url::Url::parse(&url).unwrap_or_else(|_| {
                url::Url::parse("https://invalid.invalid").expect("static url")
            });
            {
                let mut pairs = parsed.query_pairs_mut();
                for (name, item) in &query {
                    pairs.append_pair(name, item);
                }
            }
            parsed.to_string()
        };
        check_handed_total(&headers, &server_url).map_err(named)?;
        Ok(Some(OwnMcpHandover {
            binding_id,
            label,
            server_url,
            headers,
            stored,
        }))
    }

    async fn own_mcp_server(
        &self,
        tenant_id: &TenantId,
        user_id: &str,
        server: &str,
        chosen: Option<CredentialBindingId>,
    ) -> anyhow::Result<Option<crate::domain::provider_read_confirmation::OwnServer>> {
        let binding = self
            .usable_own_server(tenant_id, user_id, server, chosen)
            .await?;
        Ok(binding.as_ref().map(own_server_of))
    }

    async fn own_server_credential(
        &self,
        tenant_id: &TenantId,
        user_id: &str,
        server: &str,
    ) -> anyhow::Result<Option<SensitiveString>> {
        if !self.carries_connections_in(tenant_id, user_id).await {
            return Ok(None);
        }
        let provider = CredentialProvider::new(server);
        let mut own: Vec<UserCredentialBinding> = self
            .own_bindings_in(tenant_id, user_id)
            .await?
            .into_iter()
            .filter(|binding| self.serves(binding, &provider, tenant_id))
            .collect();
        own.sort_by_key(|binding| std::cmp::Reverse((binding.created_at, binding.id.0)));
        match own.into_iter().next() {
            Some(binding) => self.binding_secret(binding, ValueReader::Platform).await,
            None => Ok(None),
        }
    }

    async fn store_execution_token(
        &self,
        tenant_id: &TenantId,
        user_id: &str,
        execution_id: uuid::Uuid,
        token: &ExecutionToken,
    ) -> anyhow::Result<()> {
        let path = execution_token_path(tenant_id, user_id, execution_id);
        let mut fields = HashMap::new();
        fields.insert(
            EXECUTION_TOKEN_SECRET_FIELD.to_string(),
            token.secret.clone(),
        );
        fields.insert(
            EXECUTION_TOKEN_ID_FIELD.to_string(),
            SensitiveString::new(token.token_id.clone()),
        );
        fields.insert(
            EXECUTION_TOKEN_USER_FIELD.to_string(),
            SensitiveString::new(token.user_id.clone()),
        );
        self.secrets
            .write_secret(
                &path.effective_mount(),
                path.path(),
                fields,
                &AccessContext::system("aegis-credential-service"),
            )
            .await?;
        Ok(())
    }

    async fn execution_token(
        &self,
        tenant_id: &TenantId,
        user_id: &str,
        execution_id: uuid::Uuid,
    ) -> anyhow::Result<Option<ExecutionToken>> {
        let path = execution_token_path(tenant_id, user_id, execution_id);
        let mut fields = match self
            .secrets
            .read_secret(
                &path.effective_mount(),
                path.path(),
                &AccessContext::system("aegis-credential-service"),
            )
            .await
        {
            Ok(fields) => fields,
            Err(crate::domain::secrets::SecretsError::SecretNotFound { .. }) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let (Some(secret), Some(token_id), Some(user)) = (
            fields.remove(EXECUTION_TOKEN_SECRET_FIELD),
            fields.remove(EXECUTION_TOKEN_ID_FIELD),
            fields.remove(EXECUTION_TOKEN_USER_FIELD),
        ) else {
            return Ok(None);
        };
        Ok(Some(ExecutionToken {
            token_id: token_id.expose_owned(),
            secret,
            user_id: user.expose_owned(),
        }))
    }

    async fn delete_execution_token(
        &self,
        tenant_id: &TenantId,
        user_id: &str,
        execution_id: uuid::Uuid,
    ) -> anyhow::Result<()> {
        let path = execution_token_path(tenant_id, user_id, execution_id);
        match self
            .secrets
            .delete_secret(
                &path.effective_mount(),
                path.path(),
                &AccessContext::system("aegis-credential-service"),
            )
            .await
        {
            Ok(()) | Err(crate::domain::secrets::SecretsError::SecretNotFound { .. }) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

#[async_trait]
impl ToolMailboxSource for StandardCredentialManagementService {
    async fn tool_mailbox(
        &self,
        actor: &ToolCallActor<'_>,
        binding_id: &CredentialBindingId,
    ) -> anyhow::Result<Option<ToolMailbox>> {
        if !self
            .carries_connections_in(actor.tenant_id, actor.user_id)
            .await
        {
            return Ok(None);
        }
        let Some(binding) = self.repo.find_by_id(binding_id).await? else {
            return Ok(None);
        };
        let settings = match &binding.metadata.mailbox {
            Some(settings)
                if Self::is_own_in(&binding, actor.tenant_id, actor.user_id)
                    && is_mailbox_binding(&binding)
                    && binding.status == CredentialStatus::Active =>
            {
                settings.clone()
            }
            _ => return Ok(None),
        };
        if binding.credential_type == CredentialType::OAuth2 {
            // XOAUTH2 with the access token (clause 10, 8b): read from
            // `access_token`, refreshed inside the margin; never `value`. A
            // token that can no longer be refreshed has set the binding
            // Expired, and the mailbox is not an active one.
            let binding_id = binding.id;
            return Ok(self
                .binding_secret(binding, ValueReader::Platform)
                .await?
                .map(|token| ToolMailbox {
                    binding_id,
                    settings,
                    auth: MailAuth::XOAuth2(token),
                }));
        }
        let stored = self
            .secrets
            .read_secret(
                &binding.secret_path.effective_mount(),
                binding.secret_path.path(),
                &AccessContext::system("aegis-credential-service"),
            )
            .await?;
        let password = stored
            .get("password")
            .cloned()
            .ok_or_else(|| anyhow!("mailbox binding {} holds no password field", binding.id))?;
        Ok(Some(ToolMailbox {
            binding_id: binding.id,
            settings,
            auth: MailAuth::Password(password),
        }))
    }

    async fn mailbox_contexts(
        &self,
        tenant_id: &TenantId,
        user_id: &str,
    ) -> anyhow::Result<Vec<ContextBinding>> {
        self.active_mailbox_bindings(tenant_id, user_id).await
    }
}

#[async_trait]
impl ToolCalendarSource for StandardCredentialManagementService {
    async fn tool_calendar(
        &self,
        actor: &ToolCallActor<'_>,
        binding_id: &CredentialBindingId,
    ) -> anyhow::Result<Option<ToolCalendar>> {
        if !self
            .carries_connections_in(actor.tenant_id, actor.user_id)
            .await
        {
            return Ok(None);
        }
        let Some(binding) = self.repo.find_by_id(binding_id).await? else {
            return Ok(None);
        };
        let settings = match &binding.metadata.calendar {
            Some(settings)
                if Self::is_own_in(&binding, actor.tenant_id, actor.user_id)
                    && is_calendar_binding(&binding)
                    && binding.status == CredentialStatus::Active =>
            {
                settings.clone()
            }
            _ => return Ok(None),
        };
        let binding_id = binding.id;
        if binding.credential_type == CredentialType::Calendar {
            // Connected by password (K10): HTTP Basic with the user name and
            // password stored in OpenBao.
            let stored = self
                .secrets
                .read_secret(
                    &binding.secret_path.effective_mount(),
                    binding.secret_path.path(),
                    &AccessContext::system("aegis-credential-service"),
                )
                .await?;
            let field = |name: &str| {
                stored
                    .get(name)
                    .cloned()
                    .ok_or_else(|| anyhow!("calendar binding {binding_id} holds no {name} field"))
            };
            let username = field("username")?.expose().to_string();
            let password = field("password")?;
            return Ok(Some(ToolCalendar {
                binding_id,
                settings,
                auth: CalDavAuth::Basic { username, password },
            }));
        }
        // The access token, read from `access_token` and refreshed inside the
        // margin; a token that can no longer be refreshed has set the binding
        // Expired, and the account is not an active one.
        Ok(self
            .binding_secret(binding, ValueReader::Platform)
            .await?
            .map(|token| ToolCalendar {
                binding_id,
                settings,
                auth: CalDavAuth::Bearer(token),
            }))
    }

    async fn calendar_contexts(
        &self,
        tenant_id: &TenantId,
        user_id: &str,
    ) -> anyhow::Result<Vec<ContextBinding>> {
        self.active_calendar_bindings(tenant_id, user_id).await
    }
}

impl StandardCredentialManagementService {
    /// Whether a call of `user_id` acting in `tenant_id` may carry a
    /// connection at all: in a team's workspace, while the team is active and
    /// they are an active member of it. Asked before any binding of the call
    /// is read, whatever the connection's kind, and read for each call, so a
    /// run under way is held to it too. A workload is no person: its
    /// standing is its binding's (AEGIS ADR-164 W5, W6).
    async fn carries_connections_in(&self, tenant_id: &TenantId, user_id: &str) -> bool {
        if crate::domain::workload_identity_exchange::is_machine_subject(tenant_id, user_id) {
            return true;
        }
        let stores = self.team_members.as_ref();
        let acts = crate::application::active_member::acts_in_workspace_now(
            stores.map(|(teams, _)| &**teams),
            stores.map(|(_, memberships)| &**memberships),
            tenant_id,
            user_id,
        )
        .await;
        match acts {
            Ok(()) => true,
            Err(reason) => {
                tracing::warn!(
                    tenant_id = %tenant_id.as_str(),
                    %reason,
                    "a call in a team's workspace carries no connection"
                );
                false
            }
        }
    }

    /// Whether `binding` is `user_id`'s own for a call acting in
    /// `tenant_id`: theirs, and stored in that tenant. A connection works only
    /// in the workspace it was added in (Zaru ADR-0085 S5): one of the
    /// person's own workspace is not used in a team's, nor the other way
    /// round. Never another person's. The one decision every lookup of a
    /// person's own binding reads, by listing ([`Self::own_bindings_in`]) or
    /// by id. A connection that holds an App's key is never found this way
    /// (AEGIS ADR-157, Update of 2026-12-30, R12): only the plan or apply
    /// that names it reads it.
    fn is_own_in(binding: &UserCredentialBinding, tenant_id: &TenantId, user_id: &str) -> bool {
        binding.credential_type != CredentialType::App
            && Self::belongs_to(binding, tenant_id, user_id)
    }

    /// [`Self::is_own_in`], of a connection of any type.
    fn belongs_to(binding: &UserCredentialBinding, tenant_id: &TenantId, user_id: &str) -> bool {
        binding.owner_user_id == user_id && &binding.tenant_id == tenant_id
    }

    /// `user_id`'s own bindings for a call acting in `tenant_id`, as
    /// [`Self::is_own_in`] decides.
    async fn own_bindings_in(
        &self,
        tenant_id: &TenantId,
        user_id: &str,
    ) -> anyhow::Result<Vec<UserCredentialBinding>> {
        let mut own = self.bindings_of(tenant_id, user_id).await?;
        own.retain(|binding| Self::is_own_in(binding, tenant_id, user_id));
        Ok(own)
    }

    /// [`Self::own_bindings_in`], of connections of any type.
    async fn bindings_of(
        &self,
        tenant_id: &TenantId,
        user_id: &str,
    ) -> anyhow::Result<Vec<UserCredentialBinding>> {
        let mut own = self.repo.find_by_owner(tenant_id, user_id).await?;
        own.retain(|binding| Self::belongs_to(binding, tenant_id, user_id));
        Ok(own)
    }

    /// The binding a call of the own MCP server `server` uses: `chosen`,
    /// else the newest, of those the person may use in the tenant. None for a
    /// person whose connections do not go with them there.
    async fn usable_own_server(
        &self,
        tenant_id: &TenantId,
        user_id: &str,
        server: &str,
        chosen: Option<CredentialBindingId>,
    ) -> anyhow::Result<Option<UserCredentialBinding>> {
        if !self.carries_connections_in(tenant_id, user_id).await {
            return Ok(None);
        }
        let mut bindings = self.own_bindings_in(tenant_id, user_id).await?;
        for extra in self.repo.find_by_tenant(tenant_id).await? {
            if !bindings.iter().any(|have| have.id == extra.id) {
                bindings.push(extra);
            }
        }
        let registered = self
            .remote_grounding
            .get()
            .map(|handle| {
                handle
                    .servers
                    .iter()
                    .map(|server| server.name.clone())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let mut usable = Vec::new();
        for binding in bindings {
            if binding.provider.as_str() != server
                || binding.credential_type != CredentialType::Secret
                || binding.metadata.service_url.is_none()
                || registered.iter().any(|name| name == server)
            {
                continue;
            }
            if self.may_use_on_call(user_id, &binding).await? {
                usable.push(binding);
            }
        }
        usable.sort_by_key(|binding| std::cmp::Reverse((binding.created_at, binding.id.0)));
        Ok(match chosen {
            Some(id) => usable.into_iter().find(|binding| binding.id == id),
            None => usable.into_iter().next(),
        })
    }

    /// The person's own Active calendar accounts in the tenant
    /// ([`is_calendar_binding`]), oldest first, named as contexts in one
    /// pool (AEGIS ADR-138 K5a; ADR-132 Update (13) S11c).
    async fn active_calendar_bindings(
        &self,
        tenant_id: &TenantId,
        user_id: &str,
    ) -> anyhow::Result<Vec<ContextBinding>> {
        let mut active: Vec<UserCredentialBinding> = self
            .own_bindings_in(tenant_id, user_id)
            .await?
            .into_iter()
            .filter(|binding| {
                is_calendar_binding(binding) && binding.status == CredentialStatus::Active
            })
            .collect();
        Ok(Self::named_contexts(&mut active))
    }

    /// The person's own Active mailboxes in the tenant, of either form (the
    /// `imap` bindings and the OAuth bindings with mailbox settings), oldest
    /// first, named as contexts in one pool
    /// (AEGIS ADR-125's Update of 2026-10-07 clause 10, 8b; ADR-132 Update
    /// (13) S11c).
    async fn active_mailbox_bindings(
        &self,
        tenant_id: &TenantId,
        user_id: &str,
    ) -> anyhow::Result<Vec<ContextBinding>> {
        let mut active: Vec<UserCredentialBinding> = self
            .own_bindings_in(tenant_id, user_id)
            .await?
            .into_iter()
            .filter(|binding| {
                // Every `imap` binding, as the key chose before; and every
                // OAuth binding the callback gave mailbox settings.
                (binding.provider == CredentialProvider::imap()
                    || (binding.credential_type == CredentialType::OAuth2
                        && binding.metadata.mailbox.is_some()))
                    && binding.status == CredentialStatus::Active
            })
            .collect();
        Ok(Self::named_contexts(&mut active))
    }

    /// `bindings` oldest first, each with its S11c name.
    fn named_contexts(bindings: &mut [UserCredentialBinding]) -> Vec<ContextBinding> {
        bindings.sort_by_key(|binding| (binding.created_at, binding.id.0));
        let labelled: Vec<(CredentialBindingId, &str)> = bindings
            .iter()
            .map(|binding| (binding.id, binding.metadata.label.as_str()))
            .collect();
        let names = context_names(&labelled);
        bindings
            .iter()
            .zip(names)
            .map(|(binding, name)| ContextBinding {
                id: binding.id,
                name,
                reach: binding.metadata.reach.clone(),
            })
            .collect()
    }

    /// The person's own Active bindings of `provider` in the tenant, oldest
    /// first, named as contexts (AEGIS ADR-132 Update (13) S11c).
    async fn active_context_bindings(
        &self,
        tenant_id: &TenantId,
        user_id: &str,
        provider: &CredentialProvider,
    ) -> anyhow::Result<Vec<ContextBinding>> {
        let mut active: Vec<UserCredentialBinding> = self
            .own_bindings_in(tenant_id, user_id)
            .await?
            .into_iter()
            .filter(|binding| self.serves(binding, provider, tenant_id))
            .collect();
        Ok(Self::named_contexts(&mut active))
    }

    /// The binding's OAuth access token, as
    /// [`CredentialManagementService::access_token_for`] answers it, its
    /// secret read and written back under `ctx`.
    async fn access_token_read(
        &self,
        binding_id: &CredentialBindingId,
        ctx: &AccessContext,
    ) -> anyhow::Result<SensitiveString> {
        let binding = self
            .repo
            .find_by_id(binding_id)
            .await?
            .ok_or_else(|| anyhow!("Credential binding not found: {}", binding_id))?;
        if binding.status != CredentialStatus::Active {
            return Err(CredentialError::BindingNotActive {
                binding_id: binding_id.to_string(),
                status: format!("{:?}", binding.status).to_lowercase(),
            }
            .into());
        }

        let mount = binding.secret_path.effective_mount();
        let mut stored = self
            .secrets
            .read_secret(&mount, binding.secret_path.path(), ctx)
            .await?;
        let access_token =
            stored
                .get("access_token")
                .cloned()
                .ok_or_else(|| CredentialError::NoAccessToken {
                    binding_id: binding_id.to_string(),
                })?;

        // A token stored without `expires_at` was issued without
        // `expires_in` and is used as it is.
        let fresh = match stored.get("expires_at") {
            None => true,
            Some(at) => chrono::DateTime::parse_from_rfc3339(at.expose())
                .map(|at| {
                    at.with_timezone(&Utc)
                        > Utc::now() + chrono::Duration::seconds(ACCESS_TOKEN_REFRESH_MARGIN_SECS)
                })
                .unwrap_or(false),
        };
        if fresh {
            return Ok(access_token);
        }

        let Some(refresh_token) = stored.get("refresh_token").cloned() else {
            // Nothing to refresh with: the user must reconnect.
            self.expire(binding).await?;
            return Err(CredentialError::OAuthExchangeFailed {
                error: "invalid_grant".to_string(),
                description: Some("no refresh token is held for this binding".to_string()),
            }
            .into());
        };

        let refreshed = match self
            .refresh_access_token(&binding.provider, &refresh_token)
            .await
        {
            Ok(token) => token,
            Err(CredentialError::OAuthExchangeFailed { error, description })
                if error == "invalid_grant" =>
            {
                self.expire(binding).await?;
                return Err(CredentialError::OAuthExchangeFailed { error, description }.into());
            }
            Err(other) => return Err(other.into()),
        };

        stored.insert("access_token".to_string(), refreshed.access_token.clone());
        match refreshed.expires_in {
            Some(expires_in) => {
                let expires_at = Utc::now() + crate::domain::time_span::delta(expires_in);
                stored.insert(
                    "expires_at".to_string(),
                    SensitiveString::new(expires_at.to_rfc3339()),
                );
            }
            None => {
                stored.remove("expires_at");
            }
        }
        if let Some(rotated) = refreshed.refresh_token {
            stored.insert("refresh_token".to_string(), rotated);
        }
        if let Some(scope) = refreshed.scope {
            stored.insert("scope".to_string(), SensitiveString::new(scope));
        }
        self.store_refreshed(&binding, stored, ctx).await?;
        tracing::info!(
            binding_id = %binding_id,
            provider = %binding.provider,
            "OAuth access token refreshed and stored"
        );
        Ok(refreshed.access_token)
    }

    /// Write the refreshed tokens `stored` where the row of `read` names its
    /// secret, and change the row's `updated_at` after it. The provider may
    /// have ended the former tokens, so a move that copied those must not
    /// stand: it changes the row only as it read it, and gives up. A move
    /// that stood first is seen here, and the tokens are written again at
    /// the path it gave the binding.
    ///
    /// Only a token that could not be written is an error. A row that could
    /// not be read or changed is logged: the token is good all the same.
    async fn store_refreshed(
        &self,
        read: &UserCredentialBinding,
        stored: HashMap<String, SensitiveString>,
        ctx: &AccessContext,
    ) -> anyhow::Result<()> {
        let mut written = read.clone();
        self.secrets
            .write_secret(
                &written.secret_path.effective_mount(),
                written.secret_path.path(),
                stored.clone(),
                ctx,
            )
            .await?;
        for _ in 0..REFRESHED_ROW_TRIES {
            let mut row = match self.repo.find_by_id(&read.id).await {
                Ok(Some(row)) => row,
                Ok(None) => {
                    // Deleted meanwhile, so nothing names the tokens.
                    self.owe_if_unnamed(&written).await;
                    return Ok(());
                }
                Err(e) => {
                    warn_refresh_unmarked(&read.id, &e);
                    return Ok(());
                }
            };
            let (at, was) = (&row.secret_path, &written.secret_path);
            if at.effective_mount() != was.effective_mount() || at.path() != was.path() {
                self.secrets
                    .write_secret(&at.effective_mount(), at.path(), stored.clone(), ctx)
                    .await?;
                self.owe_if_unnamed(&written).await;
                written = row.clone();
            }
            let as_read = row.updated_at;
            row.updated_at = later_than(as_read);
            match self.repo.update(&row, as_read, &NO_TEAMS).await {
                Ok(MoveAnswer::Moved) => return Ok(()),
                // Changed meanwhile, perhaps by a move: looked at again.
                Ok(MoveAnswer::Changed | MoveAnswer::RightEnded) => {}
                Err(e) => {
                    warn_refresh_unmarked(&read.id, &e);
                    return Ok(());
                }
            }
        }
        warn_refresh_unmarked(&read.id, &CredentialError::ChangedMeanwhile.into());
        Ok(())
    }

    /// The binding `id` when it is the acting person's own active one for
    /// `server` in the workspace. It does not ask whether the person acts
    /// there now: its caller does, or says why not.
    async fn own_active_binding(
        &self,
        actor: &ToolCallActor<'_>,
        id: &CredentialBindingId,
        server: &str,
    ) -> anyhow::Result<Option<UserCredentialBinding>> {
        let provider = CredentialProvider::new(server);
        Ok(self.repo.find_by_id(id).await?.filter(|binding| {
            Self::is_own_in(binding, actor.tenant_id, actor.user_id)
                && self.serves(binding, &provider, actor.tenant_id)
        }))
    }

    /// The binding a remote tool server's call reaches for `server`, as the
    /// execution's choice for the server names it (Zaru ADR-0055 D15, Zaru
    /// ADR-0071 D1 (a), (b)): a chosen binding when it is the acting
    /// person's own active binding for the server in the tenant, and none
    /// otherwise; a choice of none, and a choice of nothing, reach none.
    async fn chosen_server_binding(
        &self,
        actor: &ToolCallActor<'_>,
        server: &str,
    ) -> anyhow::Result<Option<UserCredentialBinding>> {
        let provider = CredentialProvider::new(server);
        Ok(match actor.context {
            // Zaru ADR-0055 D2: `null` chose no credential for the server,
            // whatever is granted.
            crate::domain::execution::ContextChoice::None => None,
            // D15: the chosen binding, no grant needed, when it is the acting
            // person's own active binding for this server in this tenant;
            // nothing otherwise, another person's binding included.
            crate::domain::execution::ContextChoice::Binding(id) => {
                if !self
                    .carries_connections_in(actor.tenant_id, actor.user_id)
                    .await
                {
                    return Ok(None);
                }
                match self.repo.find_by_id(&id).await? {
                    Some(binding)
                        if Self::is_own_in(&binding, actor.tenant_id, actor.user_id)
                            && self.serves(&binding, &provider, actor.tenant_id) =>
                    {
                        Some(binding)
                    }
                    _ => None,
                }
            }
            // Zaru ADR-0071 D1 (b): a run that named nothing for the server
            // reaches none of its person's bindings, whatever is granted.
            crate::domain::execution::ContextChoice::NotGiven => None,
        })
    }

    /// The secret a remote tool server's call carries from `binding`: an
    /// OAuth access token, refreshed as needed, or the stored token or value,
    /// read for `reader`. A read for a run writes one `vault.tool_value_used`
    /// row once the value is in hand (AEGIS ADR-150 V5, V7); a row that
    /// cannot be written is logged at error and the read stands.
    async fn binding_secret(
        &self,
        binding: UserCredentialBinding,
        reader: ValueReader<'_>,
    ) -> anyhow::Result<Option<SensitiveString>> {
        let used = self.binding_value(&binding, &reader).await?;
        if let (
            Some(_),
            ValueReader::Run {
                execution_id,
                user_id,
                ..
            },
        ) = (&used, reader)
        {
            self.record_act(
                VaultAction::ToolValueUsed,
                &binding,
                Some(execution_id),
                user_id,
            )
            .await;
        }
        Ok(used)
    }

    /// The row of `action` on `binding`'s value by a run, or by its person
    /// outside of any run: actor the person, the binding as target, the
    /// execution's id, and no value (AEGIS ADR-150 V7).
    async fn record_act(
        &self,
        action: VaultAction,
        binding: &UserCredentialBinding,
        execution_id: Option<uuid::Uuid>,
        user_id: &str,
    ) {
        self.record_outcome(action, binding, execution_id, user_id, OUTCOME_ANSWERED)
            .await;
    }

    /// [`Self::record_act`] with another `outcome` than that it was done.
    async fn record_outcome(
        &self,
        action: VaultAction,
        binding: &UserCredentialBinding,
        execution_id: Option<uuid::Uuid>,
        user_id: &str,
        outcome: &str,
    ) {
        let row = VaultAuditRow::binding(
            user_id,
            action,
            binding.id,
            &BindingAuditState {
                caller: match execution_id {
                    Some(_) => VaultCaller::Execution,
                    None => VaultCaller::Session,
                },
                tenant_id: Some(binding.tenant_id.as_str().to_string()),
                provider: Some(binding.provider.to_string()),
                binding_type: serde_json::to_value(&binding.credential_type)
                    .ok()
                    .and_then(|t| t.as_str().map(str::to_string)),
                purpose: None,
                outcome: outcome.to_string(),
                execution_id: execution_id.map(|id| id.to_string()),
            },
        );
        match &self.vault_audit {
            Some(sink) => append_after_act(sink.as_ref(), row).await,
            None => tracing::error!(
                action = %row.action,
                target = %row.target_resource,
                "the vault audit row was not written: this credential service has no audit sink"
            ),
        }
    }

    /// `binding`'s value as a tool call carries it, read for `reader`.
    async fn binding_value(
        &self,
        binding: &UserCredentialBinding,
        reader: &ValueReader<'_>,
    ) -> anyhow::Result<Option<SensitiveString>> {
        if binding.credential_type == CredentialType::OAuth2 {
            return match self
                .access_token_read(&binding.id, &reader.access_context())
                .await
            {
                Ok(token) => Ok(Some(token)),
                // The token can no longer be refreshed; the binding is now
                // `Expired` and its user must connect it again.
                Err(e)
                    if matches!(
                        e.downcast_ref::<CredentialError>(),
                        Some(CredentialError::OAuthExchangeFailed { error, .. })
                            if error == "invalid_grant"
                    ) =>
                {
                    tracing::info!(
                        binding_id = %binding.id,
                        provider = %binding.provider,
                        "a tool server's OAuth binding can no longer be refreshed; the call carries none"
                    );
                    Ok(None)
                }
                Err(e) => Err(e),
            };
        }

        let stored = self
            .secrets
            .read_secret(
                &binding.secret_path.effective_mount(),
                binding.secret_path.path(),
                &reader.access_context(),
            )
            .await?;
        stored
            .get("token")
            .or_else(|| stored.get("value"))
            .cloned()
            .map(Some)
            .ok_or_else(|| {
                anyhow!(
                    "credential binding {} holds no token or value field",
                    binding.id
                )
            })
    }
}

// ============================================================================
// A remote server's grounding of a token (AEGIS ADR-132 (7a) S2)
// ============================================================================

/// Why a remote server's grounding of a token answered no payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroundingRefusal {
    /// The SEAL gateway refused the call: its R5 `code` and caller-facing
    /// `message`.
    Refused { code: String, message: String },
    /// The gateway could not be reached or the call could not be made;
    /// `detail` goes to the operator's log only.
    Unreachable { code: String, detail: String },
}

/// Grounds a token at a remote tool server: the server's grounding tool
/// (`cortex.ground`, `get_me`, as `seal_gateway.remote_servers` names it)
/// through the SEAL gateway's `InvokeTool`, the token as the call's
/// credential and the binding's owner as the acting identity (AEGIS ADR-132
/// (7a) S2, ADR-136 G14; H2: the orchestrator makes no connection of its
/// own to a remote server).
#[async_trait]
pub trait RemoteServerGrounding: Send + Sync {
    /// The grounding payload `server`'s tool `tool` answers for `token`,
    /// acting for `user_id` in `tenant_id`.
    async fn ground_token(
        &self,
        tenant_id: &TenantId,
        user_id: &str,
        server: &str,
        tool: &str,
        token: &SensitiveString,
    ) -> Result<serde_json::Value, GroundingRefusal>;
}

/// Why a grounding payload gives no reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReachReading {
    /// No `you.instances` list of instances with a slug and an id.
    NotReported,
    /// `you.instances` is empty.
    NoInstance,
    /// No top-level `login` that is a non-empty string.
    NoLogin,
}

/// The grounding tool whose payload reports instances (AEGIS ADR-132 (7a)
/// S2); every other grounding tool reports an account (ADR-136 G14b).
pub const INSTANCE_GROUNDING_TOOL: &str = "cortex.ground";

/// The grounding tool whose payload is a profile (Cloudflare's MCP server):
/// `{id, email?, name?}`, with no `login`.
pub const PROFILE_GROUNDING_TOOL: &str = "whoami";

/// The reach a grounding payload of the tool `tool` reports, the reader
/// chosen by the tool, never by the server (AEGIS ADR-136 G14b):
/// `cortex.ground`'s by [`reach_from_grounding`]; `whoami`'s by
/// [`profile_reach_from_grounding`]; any other tool's by
/// [`account_reach_from_grounding`].
pub fn reach_from_tool(
    tool: &str,
    payload: &serde_json::Value,
    grounded_at: chrono::DateTime<Utc>,
) -> Result<BindingReach, ReachReading> {
    match tool {
        INSTANCE_GROUNDING_TOOL => reach_from_grounding(payload, grounded_at),
        PROFILE_GROUNDING_TOOL => profile_reach_from_grounding(payload, grounded_at),
        _ => account_reach_from_grounding(payload, grounded_at),
    }
}

/// The account reach a `whoami` profile reports: a user token's `email`,
/// an account token's `name`, else the profile's `id` (`user:<id>` or
/// `account:<id>`), as the account's `login`. A profile with no `id` that
/// is a non-empty string reports none.
pub fn profile_reach_from_grounding(
    payload: &serde_json::Value,
    grounded_at: chrono::DateTime<Utc>,
) -> Result<BindingReach, ReachReading> {
    let text = |key: &str| {
        payload
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let id = text("id").ok_or(ReachReading::NoLogin)?;
    let login = text("email").or_else(|| text("name")).unwrap_or(id);
    account_reach_from_grounding(&serde_json::json!({ "login": login }), grounded_at)
}

/// The account reach a grounding payload reports (AEGIS ADR-136 G14b): its
/// top-level `login`, a non-empty string, as `{kind: account, login,
/// grounded_at}`.
pub fn account_reach_from_grounding(
    payload: &serde_json::Value,
    grounded_at: chrono::DateTime<Utc>,
) -> Result<BindingReach, ReachReading> {
    let login = payload
        .get("login")
        .and_then(serde_json::Value::as_str)
        .filter(|login| !login.is_empty())
        .ok_or(ReachReading::NoLogin)?;
    Ok(BindingReach {
        kind: ReachKind::Account,
        instance_slug: None,
        instance_id: None,
        workspace_id: None,
        login: Some(login.to_string()),
        grounded_at,
        host: None,
        tool_count: None,
    })
}

/// The reach a grounding payload reports (AEGIS ADR-132 (7a) S2, the
/// coordinator's B2): read from `you.instances` alone. Exactly one entry is
/// `instance`, with that entry's slug and id; more than one is `apex`.
/// An apex token whose holder reaches one instance reads `instance` until
/// it is introspected again. `workspace_id` is never written: the payload
/// does not say whether a token is narrowed to workspaces.
pub fn reach_from_grounding(
    payload: &serde_json::Value,
    grounded_at: chrono::DateTime<Utc>,
) -> Result<BindingReach, ReachReading> {
    let instances = payload
        .get("you")
        .and_then(|you| you.get("instances"))
        .and_then(serde_json::Value::as_array)
        .ok_or(ReachReading::NotReported)?;
    let mut named = Vec::with_capacity(instances.len());
    for instance in instances {
        let id = instance.get("id").and_then(serde_json::Value::as_str);
        let slug = instance.get("slug").and_then(serde_json::Value::as_str);
        match (id, slug) {
            (Some(id), Some(slug)) if !id.is_empty() && !slug.is_empty() => {
                named.push((id.to_string(), slug.to_string()))
            }
            _ => return Err(ReachReading::NotReported),
        }
    }
    match named.as_slice() {
        [] => Err(ReachReading::NoInstance),
        [(id, slug)] => Ok(BindingReach {
            kind: ReachKind::Instance,
            instance_slug: Some(slug.clone()),
            instance_id: Some(id.clone()),
            workspace_id: None,
            login: None,
            grounded_at,
            host: None,
            tool_count: None,
        }),
        _ => Ok(BindingReach {
            kind: ReachKind::Apex,
            instance_slug: None,
            instance_id: None,
            workspace_id: None,
            login: None,
            grounded_at,
            host: None,
            tool_count: None,
        }),
    }
}

/// The grounding handle and the remote servers it grounds for, handed to
/// the service after the tool invocation service that implements it is
/// built (the two are built in that order and each refers to the other).
struct RemoteGroundingHandle {
    grounding: std::sync::Weak<dyn RemoteServerGrounding>,
    servers: Vec<RemoteServer>,
}

// ============================================================================
// Helper — build the OpenBao secret path for a user credential
// ============================================================================

fn user_credential_path(
    tenant_id: &TenantId,
    owner_user_id: &str,
    binding_id: &CredentialBindingId,
) -> SecretPath {
    SecretPath::for_tenant(
        tenant_id.clone(),
        "kv",
        format!(
            "users/{}/{}/credentials/{}",
            tenant_id.as_str(),
            owner_user_id,
            binding_id.0
        ),
    )
}

/// How long after it is prepared a new secret, or a move's copy of one, is
/// deleted when no row took it: far longer than the write of the secret and
/// the save of its row take. One that took longer all the same is not stored.
const UNUSED_SECRET_KEPT_MINUTES: i64 = 10;

/// When the delete of a secret that is prepared now falls due.
fn unused_secret_due() -> chrono::DateTime<Utc> {
    Utc::now() + chrono::Duration::minutes(UNUSED_SECRET_KEPT_MINUTES)
}

/// How often a refresh looks again at a row that is changed under it.
const REFRESHED_ROW_TRIES: usize = 5;

/// A refreshed token was written and its row could not be changed after it.
fn warn_refresh_unmarked(id: &CredentialBindingId, error: &anyhow::Error) {
    tracing::warn!(
        binding_id = %id,
        error = %error,
        "an OAuth token was refreshed and its binding's row could not be marked; a move under way may keep the former token"
    );
}

/// The time of a change to a row last changed at `last`: now, and always
/// later than that.
fn later_than(last: chrono::DateTime<Utc>) -> chrono::DateTime<Utc> {
    Utc::now().max(last + chrono::Duration::milliseconds(1))
}

/// The right of a change that rests on no team's rows.
const NO_TEAMS: MoveRight = MoveRight {
    manager: None,
    teams: Vec::new(),
    name: None,
};

/// The tenant a binding of `owner_user_id` is stored in at `scope`, when it
/// is stored in `current` now (Zaru ADR-0085 S1): a team's binding in that
/// team's tenant, and a personal one that lies in a team's tenant in its
/// owner's own. Any other stays where it is.
fn tenant_of_scope(
    scope: &CredentialScope,
    owner_user_id: &str,
    current: &TenantId,
) -> anyhow::Result<TenantId> {
    Ok(match scope {
        CredentialScope::Team { .. } => TenantId::new(crate::domain::own_mcp::scope_owner_id(
            scope,
            owner_user_id,
            current,
        ))?,
        CredentialScope::Personal if current.is_team() => {
            TenantId::for_consumer_user(owner_user_id)?
        }
        CredentialScope::Personal | CredentialScope::Tenant => current.clone(),
    })
}

/// Whether `from`, given `scope` in the tenant `to`, leaves who has it now:
/// a team's leaves the team at any scope but its tenant's, wherever its row
/// lies; any other leaves when it changes tenant.
fn leaves_its_holders(
    from: &UserCredentialBinding,
    scope: &CredentialScope,
    to: &TenantId,
) -> bool {
    match from.scope {
        CredentialScope::Team { .. } => *scope != CredentialScope::Tenant,
        CredentialScope::Personal | CredentialScope::Tenant => *to != from.tenant_id,
    }
}

/// The teams `from` leaves and enters when it is given `scope` in the tenant
/// `to`, each once.
fn teams_of_change(
    from: &UserCredentialBinding,
    scope: &CredentialScope,
    to: &TenantId,
) -> Vec<uuid::Uuid> {
    let mut teams = Vec::new();
    if let CredentialScope::Team { team_id } = &from.scope {
        if leaves_its_holders(from, scope, to) {
            teams.push(*team_id);
        }
    }
    if let CredentialScope::Team { team_id } = scope {
        if !teams.contains(team_id) {
            teams.push(*team_id);
        }
    }
    teams
}

/// The fields an execution token is kept under (AEGIS ADR-147 Update
/// `execution-token-2026-10-17` X3).
const EXECUTION_TOKEN_SECRET_FIELD: &str = "token";
const EXECUTION_TOKEN_ID_FIELD: &str = "token_id";
const EXECUTION_TOKEN_USER_FIELD: &str = "user_id";

/// Where the execution token of the workflow execution `execution_id` of
/// `owner_user_id` is kept: keyed by the execution id, under its person's
/// own path (X3).
pub(crate) fn execution_token_path(
    tenant_id: &TenantId,
    owner_user_id: &str,
    execution_id: uuid::Uuid,
) -> SecretPath {
    SecretPath::for_tenant(
        tenant_id.clone(),
        "kv",
        format!(
            "users/{}/{}/executions/{}",
            tenant_id.as_str(),
            owner_user_id,
            execution_id
        ),
    )
}

// ============================================================================
// Concrete Service Implementation
// ============================================================================

/// Production implementation of [`CredentialManagementService`].
///
/// Wires together:
/// - [`CredentialBindingRepository`] — Postgres persistence
/// - [`SecretsManager`] — OpenBao read/write
/// - [`EventBus`] — domain event publication
pub struct StandardCredentialManagementService {
    repo: Arc<dyn CredentialBindingRepository>,
    secrets: Arc<SecretsManager>,
    event_bus: Arc<EventBus>,
    http: reqwest::Client,
    oauth_providers: Arc<OAuthProviderRegistry>,
    /// Answers "is this caller an active member (or manager) of the team a
    /// `team:<uuid>` binding is scoped to". `None` denies every team-scope
    /// reach, leaving owner and operator access.
    membership_repo: Option<Arc<dyn MembershipRepository>>,
    /// The live IMAP and SMTP check run before a mailbox is stored: an
    /// `imap` mailbox, or an OAuth binding granted Google's mail scope.
    mailbox_probe: Arc<dyn MailboxProbe>,
    /// The CalDAV check run before an OAuth binding granted the calendar
    /// scope is stored (AEGIS ADR-138 K5).
    calendar_probe: Arc<dyn CalendarProbe>,
    /// Where an OAuth mailbox's address is read when its token response
    /// carries no id_token naming one ([`MAIL_USERINFO_URL`]).
    mail_userinfo_url: String,
    /// Grounds a remote server's token (AEGIS ADR-132 (7a) S2); set once,
    /// late, by [`Self::set_remote_grounding`]. Unset: no provider is a
    /// remote server and nothing is grounded.
    remote_grounding: std::sync::OnceLock<RemoteGroundingHandle>,
    /// Where a run's use of a binding's value is recorded (AEGIS ADR-150 V5,
    /// V7), set by [`Self::with_vault_audit`]. Unset, a use is logged at
    /// error as a row not written.
    vault_audit: Option<Arc<dyn VaultAuditSink>>,
    /// The team aggregate, so a tenant binding can be stored only by an
    /// administrator of the team anchored at the caller's tenant. There is
    /// no tenant-administrator role distinct from that membership.
    team_repo: Option<Arc<dyn crate::domain::team::TeamRepository>>,
    /// The stores of teams and their members, read for each call made in a
    /// team's workspace; set by [`Self::with_team_members`]. Unset, such a
    /// call carries no connection.
    team_members: Option<(
        Arc<dyn crate::domain::team::TeamRepository>,
        Arc<dyn MembershipRepository>,
    )>,
    /// Lists an own MCP server's tools through the gateway before the
    /// binding is stored (AEGIS ADR-137 R7). Unset: the store is refused
    /// and nothing is written.
    own_mcp_listing:
        std::sync::OnceLock<std::sync::Weak<dyn crate::domain::own_mcp::OwnMcpListing>>,
    /// The standing choices of the approval gate, which a renamed own server
    /// carries to its new tool names (AEGIS ADR-137 R10). Unset: a rename
    /// leaves them, and says so in the operator's log.
    approval_policies:
        std::sync::OnceLock<Arc<dyn crate::domain::tool_approval::ToolApprovalRepository>>,
    /// The person's tier, read when a credential or an OAuth connection is
    /// created and held to ADR-078 SD5's limits; set by
    /// [`Self::with_person_tiers`]. Unset (a node with no database), no
    /// tier limit is applied.
    person_tiers: Option<Arc<dyn PersonTiers>>,
    /// The short-lived tokens of App connections, and where they are fetched
    /// ([`Self::with_app_token_address`]).
    app_tokens: app_connections::AppTokens,
}

impl StandardCredentialManagementService {
    /// Production constructor.
    ///
    /// Builds a default `reqwest::Client` and accepts the `OAuthProviderRegistry`
    /// loaded from platform configuration.
    pub fn new(
        repo: Arc<dyn CredentialBindingRepository>,
        secrets: Arc<SecretsManager>,
        event_bus: Arc<EventBus>,
        oauth_providers: Arc<OAuthProviderRegistry>,
    ) -> Self {
        Self {
            repo,
            secrets,
            event_bus,
            // Audit 002 §4.37.9 — explicit timeout. A naked
            // `reqwest::Client::new()` inherits no implicit total/connect
            // timeout, so a frozen OAuth provider hangs the credential
            // service indefinitely.
            http: reqwest::Client::builder()
                .connect_timeout(std::time::Duration::from_secs(10))
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .expect("default reqwest client must build"),
            oauth_providers,
            membership_repo: None,
            mailbox_probe: Arc::new(SessionMailboxProbe::tls()),
            calendar_probe: Arc::new(CalDavProbe::https()),
            mail_userinfo_url: MAIL_USERINFO_URL.to_string(),
            remote_grounding: std::sync::OnceLock::new(),
            vault_audit: None,
            team_repo: None,
            team_members: None,
            own_mcp_listing: std::sync::OnceLock::new(),
            approval_policies: std::sync::OnceLock::new(),
            person_tiers: None,
            app_tokens: Default::default(),
        }
    }

    /// Test / advanced constructor that takes an explicit `reqwest::Client`.
    ///
    /// Used to point the service at a mockito server for integration tests.
    pub fn with_http_client(
        repo: Arc<dyn CredentialBindingRepository>,
        secrets: Arc<SecretsManager>,
        event_bus: Arc<EventBus>,
        oauth_providers: Arc<OAuthProviderRegistry>,
        http: reqwest::Client,
    ) -> Self {
        Self {
            repo,
            secrets,
            event_bus,
            http,
            oauth_providers,
            membership_repo: None,
            mailbox_probe: Arc::new(SessionMailboxProbe::tls()),
            calendar_probe: Arc::new(CalDavProbe::https()),
            mail_userinfo_url: MAIL_USERINFO_URL.to_string(),
            remote_grounding: std::sync::OnceLock::new(),
            vault_audit: None,
            team_repo: None,
            team_members: None,
            own_mcp_listing: std::sync::OnceLock::new(),
            approval_policies: std::sync::OnceLock::new(),
            person_tiers: None,
            app_tokens: Default::default(),
        }
    }

    /// Replace the mailbox check (tests point it at loopback stand-ins).
    pub fn with_mailbox_probe(mut self, probe: Arc<dyn MailboxProbe>) -> Self {
        self.mailbox_probe = probe;
        self
    }

    /// Replace the calendar check (tests point it at a loopback stand-in).
    pub fn with_calendar_probe(mut self, probe: Arc<dyn CalendarProbe>) -> Self {
        self.calendar_probe = probe;
        self
    }

    /// Read an OAuth mailbox's address from another userinfo endpoint
    /// (tests point it at a loopback stand-in).
    pub fn with_mail_userinfo_url(mut self, url: impl Into<String>) -> Self {
        self.mail_userinfo_url = url.into();
        self
    }

    /// Record each run's use of a binding's value in `sink` (AEGIS ADR-150
    /// V5, V7): `admin_audit_log` in production.
    pub fn with_vault_audit(mut self, sink: Arc<dyn VaultAuditSink>) -> Self {
        self.vault_audit = Some(sink);
        self
    }

    /// Wire the team-membership repository that team-scoped bindings are
    /// authorised against (ADR-111 memberships).
    pub fn with_membership_repo(mut self, repo: Arc<dyn MembershipRepository>) -> Self {
        self.membership_repo = Some(repo);
        self
    }

    /// The team aggregate a tenant-scoped server is authorised against.
    /// A tenant administrator is an owner or admin of the team anchored at
    /// the caller's tenant (`MembershipRole::can_manage_membership`). There
    /// is no separate tenant-administrator role, and no role named team
    /// administrator: owner and admin both manage that team.
    pub fn with_team_repo(mut self, repo: Arc<dyn crate::domain::team::TeamRepository>) -> Self {
        self.team_repo = Some(repo);
        self
    }

    /// The teams and their members, by which a call in a team's workspace
    /// carries a connection only while its person is an active member of that
    /// active team. It gives nobody the right to store or manage a
    /// credential: that is [`Self::with_team_repo`]'s and
    /// [`Self::with_membership_repo`]'s.
    pub fn with_team_members(
        mut self,
        teams: Arc<dyn crate::domain::team::TeamRepository>,
        memberships: Arc<dyn MembershipRepository>,
    ) -> Self {
        self.team_members = Some((teams, memberships));
        self
    }

    /// Hold each new credential and OAuth connection to its person's tier
    /// (ADR-078 SD5), read from `tiers` when it is created.
    pub fn with_person_tiers(mut self, tiers: Arc<dyn PersonTiers>) -> Self {
        self.person_tiers = Some(tiers);
        self
    }

    /// ADR-078 SD5: refuse a new credential (`connection_to` `None`) or a
    /// new OAuth connection to `connection_to` that the person's tier does
    /// not allow, before anything is written. Only a person's own tenant
    /// (`u-{hex}`) is held to a person's tier; any other tenant, and a node
    /// with no tier source, is not limited here. A tier that cannot be read
    /// refuses the request rather than guess one.
    async fn hold_to_tier(
        &self,
        owner_user_id: &str,
        tenant_id: &TenantId,
        connection_to: Option<&CredentialProvider>,
    ) -> anyhow::Result<()> {
        let Some(tiers) = self.person_tiers.as_deref() else {
            return Ok(());
        };
        let Some(tier) = tier_of_personal_tenant(tiers, tenant_id).await? else {
            return Ok(());
        };
        let limits = credential_tier_limits(&tier);
        let held = self.repo.find_by_owner(tenant_id, owner_user_id).await?;
        let Some(provider) = connection_to else {
            let count = held
                .iter()
                .filter(|b| holds_a_credential(b) && !shared_with_a_team(b))
                .count();
            if let Some(limit) = limits.credentials.filter(|limit| count >= *limit) {
                return tier_refusal(format!(
                    "the {tier:?} plan holds at most {limit} credentials; revoke one or upgrade to store another"
                ));
            }
            return Ok(());
        };
        if !may_connect(&limits, provider) {
            let allowed = limits.connection_providers.unwrap_or_default().join(" or ");
            return tier_refusal(format!(
                "the {tier:?} plan connects only {allowed}; '{provider}' is not one of them"
            ));
        }
        let count = held.iter().filter(|b| holds_a_connection(b)).count();
        if let Some(limit) = limits.connections.filter(|limit| count >= *limit) {
            return tier_refusal(format!(
                "the {tier:?} plan holds at most {limit} OAuth connections; disconnect one or upgrade to connect another"
            ));
        }
        Ok(())
    }

    /// Whether the person of `tenant_id` is on Free: they use their own
    /// credentials, and neither grant nor share one (ADR-078, Update of
    /// 2026-12-22, SD5; Q-8).
    async fn is_free_person(&self, tenant_id: &TenantId) -> anyhow::Result<bool> {
        let Some(tiers) = self.person_tiers.as_deref() else {
            return Ok(false);
        };
        Ok(tier_of_personal_tenant(tiers, tenant_id).await? == Some(ZaruTier::Free))
    }

    /// The tier of the team a credential is shared with; `None` on a node
    /// with no tier source, which limits nothing. A team with no tier is an
    /// error, never a guess.
    async fn tier_of_shared(&self, team_id: uuid::Uuid) -> anyhow::Result<Option<ZaruTier>> {
        let Some(tiers) = self.person_tiers.as_deref() else {
            return Ok(None);
        };
        tiers
            .tier_of_team(team_id)
            .await?
            .map(Some)
            .ok_or_else(|| anyhow!("team {team_id} has no tier to hold its credentials to"))
    }

    /// Refuse a Free person any scope but personal.
    async fn refuse_sharing_on_free(
        &self,
        tenant_id: &TenantId,
        scope: &CredentialScope,
    ) -> anyhow::Result<()> {
        if *scope != CredentialScope::Personal && self.is_free_person(tenant_id).await? {
            return tier_refusal(
                "the Free plan shares no credential; keep it personal or upgrade to share it"
                    .to_string(),
            );
        }
        Ok(())
    }

    /// Hold a credential that `owner_user_id` is to keep at `scope` to the
    /// tier it counts against: a person's own to theirs, one shared with a
    /// team to the team's, over every member's tenant (Q-9).
    async fn hold_scope_to_tier(
        &self,
        owner_user_id: &str,
        tenant_id: &TenantId,
        scope: &CredentialScope,
    ) -> anyhow::Result<()> {
        self.refuse_sharing_on_free(tenant_id, scope).await?;
        let CredentialScope::Team { team_id } = scope else {
            return self.hold_to_tier(owner_user_id, tenant_id, None).await;
        };
        let Some(tier) = self.tier_of_shared(*team_id).await? else {
            return Ok(());
        };
        let shared = self.repo.find_by_team_scope(*team_id).await?;
        let count = shared.iter().filter(|b| holds_a_credential(b)).count();
        match credential_tier_limits(&tier).credentials {
            Some(limit) if count >= limit => tier_refusal(format!(
                "a {tier:?} team shares at most {limit} credentials; revoke one to share another"
            )),
            _ => Ok(()),
        }
    }

    /// Hold a new credential to `scope` and to its tier, before anything of
    /// it is written.
    async fn hold_new_credential(
        &self,
        owner_user_id: &str,
        tenant_id: &TenantId,
        scope: &CredentialScope,
    ) -> anyhow::Result<()> {
        let owner = CredentialActor::User {
            user_id: owner_user_id.to_string(),
            tenant_id: tenant_id.clone(),
        };
        // Who manages the team first: anyone else learns nothing of it.
        self.may_hold_scope(&owner, scope, tenant_id)
            .await
            .map_err(|_| CredentialError::ScopeNotHeld)?;
        self.hold_scope_to_tier(owner_user_id, tenant_id, scope)
            .await
    }

    /// Store `moved`, which is `from` changed and with another tenant, in
    /// that tenant: its secret is copied to the new tenant's path, and then
    /// the row changes and the old secret's delete is owed in one
    /// transaction. Until that transaction stands, `from` and its secret are
    /// untouched and work; a copy that is not used is deleted by the drain.
    /// Answers the binding as it is stored, or `None` when `right` had ended
    /// by the time the row was to change.
    ///
    /// It takes a binding of any type. Who may move it, the tier and what
    /// else names the binding are the caller's to check first.
    async fn move_to_tenant(
        &self,
        from: &UserCredentialBinding,
        mut moved: UserCredentialBinding,
        right: &MoveRight,
    ) -> anyhow::Result<Option<UserCredentialBinding>> {
        moved.secret_path = user_credential_path(&moved.tenant_id, &moved.owner_user_id, &moved.id);
        let to = &moved.secret_path;
        let due = unused_secret_due();
        if !self.repo.prepare_move(from, to, due).await? {
            let as_read = self.repo.find_by_id(&from.id).await?.is_some_and(|row| {
                row.tenant_id == from.tenant_id && row.updated_at == from.updated_at
            });
            if !as_read {
                return Err(CredentialError::ChangedMeanwhile.into());
            }
            anyhow::bail!(
                "the last move of credential binding {} is still being cleaned up",
                from.id
            );
        }
        let made = match self.copy_secret(&from.secret_path, to).await {
            Ok(()) => self.repo.move_binding(from, &moved, right).await,
            Err(e) => Err(e),
        };
        let refused = match made {
            Ok(MoveAnswer::Moved) => return Ok(Some(moved)),
            Ok(MoveAnswer::RightEnded) => None,
            Ok(MoveAnswer::Changed) => Some(CredentialError::ChangedMeanwhile.into()),
            Err(e) => Some(e),
        };
        // Never delete the copy here: after a lost answer the move may stand,
        // and then the copy is the secret. What is owed says which it is.
        self.give_up_secret(&from.id, to).await;
        match refused {
            Some(e) => Err(e),
            None => Ok(None),
        }
    }

    /// Copy every field of the secret at `from` to `to`, read from the store
    /// itself: another node may have replaced it since this one cached it.
    async fn copy_secret(&self, from: &SecretPath, to: &SecretPath) -> anyhow::Result<()> {
        let context = AccessContext::system("aegis-credential-service");
        let secret = self
            .secrets
            .read_secret_live(&from.effective_mount(), from.path(), &context)
            .await?;
        self.secrets
            .write_secret(&to.effective_mount(), to.path(), secret, &context)
            .await?;
        Ok(())
    }

    /// Write `fields` as the secret of the new `binding`, and then store its
    /// row, under `name` where it is an own server. The secret's delete is
    /// owed before it is written and taken back in the transaction that
    /// stores the row: whatever fails in between, the database included, no
    /// secret stays without a row.
    async fn store_new(
        &self,
        binding: &UserCredentialBinding,
        fields: HashMap<String, SensitiveString>,
        name: Option<&crate::domain::own_mcp::OwnServerName>,
    ) -> anyhow::Result<()> {
        let at = &binding.secret_path;
        anyhow::ensure!(
            self.repo.prepare_secret(at, unused_secret_due()).await?,
            "a delete is already owed where the secret of the new credential binding {} would lie",
            binding.id
        );
        let written = self
            .secrets
            .write_secret(
                &at.effective_mount(),
                at.path(),
                fields,
                &AccessContext::system(CREDENTIAL_SERVICE),
            )
            .await;
        let stored = match (written, name) {
            (Err(e), _) => Err(e.into()),
            (Ok(_), Some(name)) => self.repo.add_own_server(binding, name).await,
            (Ok(_), None) => self.repo.add(binding).await,
        };
        if stored.is_err() {
            self.give_up_secret(&binding.id, at).await;
        }
        stored
    }

    /// The secret prepared at `at` for the binding `id` is not used, as far
    /// as is known here: after a lost answer its row may stand, and then no
    /// delete is owed and this changes nothing. The caller has its own
    /// refusal to answer, so a failure here is only logged.
    async fn give_up_secret(&self, id: &CredentialBindingId, at: &SecretPath) {
        if let Err(e) = self.repo.give_up_secret(at).await {
            tracing::warn!(
                binding = %id.0,
                error = %e,
                "a prepared secret could not be given up; it is deleted when it falls due"
            );
        }
    }

    /// Store `changed`, a binding that was last changed at `as_read` when it
    /// was read, unless its row was changed or deleted since
    /// ([`CredentialError::ChangedMeanwhile`]).
    async fn save_change(
        &self,
        changed: &UserCredentialBinding,
        as_read: chrono::DateTime<Utc>,
    ) -> anyhow::Result<()> {
        match self.repo.update(changed, as_read, &NO_TEAMS).await? {
            MoveAnswer::Moved => Ok(()),
            MoveAnswer::Changed | MoveAnswer::RightEnded => {
                Err(CredentialError::ChangedMeanwhile.into())
            }
        }
    }

    /// [`Self::save_change`] of `binding`, whose value was just written at its
    /// secret path. When that is refused because the row was moved or deleted
    /// meanwhile, no row names that value any more, so its delete is owed.
    async fn save_replaced(
        &self,
        binding: &UserCredentialBinding,
        as_read: chrono::DateTime<Utc>,
    ) -> anyhow::Result<()> {
        let Err(refused) = self.save_change(binding, as_read).await else {
            return Ok(());
        };
        self.owe_if_unnamed(binding).await;
        Err(refused)
    }

    /// Owe the delete of the value that was just written at `binding`'s secret
    /// path, unless a row names that path. The caller has its own refusal to
    /// answer, so a failure here is only logged.
    async fn owe_if_unnamed(&self, binding: &UserCredentialBinding) {
        match self
            .repo
            .owe_unnamed(&binding.id, &binding.secret_path)
            .await
        {
            Ok(true) => tracing::warn!(
                binding = %binding.id.0,
                "no row names the credential whose value was just written; the value is deleted"
            ),
            Ok(false) => {}
            Err(e) => tracing::error!(
                binding = %binding.id.0,
                error = %e,
                "a credential whose value was just written could not be saved, and whether a row names it is not known"
            ),
        }
    }

    /// AEGIS ADR-137 R10 (own-servers-antifragile (e)): the standing
    /// choices made on `binding`'s tools under its former name `from` now
    /// name its tools under its new name. A failure is the operator's to
    /// see; the rename stands and the choices are asked again.
    async fn carry_standing_choices(&self, binding: &UserCredentialBinding, from: &str) {
        let to = binding.provider.as_str();
        let Some(policies) = self.approval_policies.get() else {
            tracing::error!(
                binding = %binding.id.0,
                from,
                to,
                "an own server was renamed and no approval store is wired; its standing choices still name its former tools"
            );
            return;
        };
        match policies
            .rename_binding_policies(&binding.id.0.to_string(), from, to)
            .await
        {
            Ok(renamed) => tracing::info!(
                binding = %binding.id.0,
                from,
                to,
                renamed,
                "an own server was renamed; its standing choices now name its new tools"
            ),
            Err(e) => tracing::error!(
                binding = %binding.id.0,
                from,
                to,
                error = %e,
                "an own server was renamed and its standing choices could not be carried; each of its tools asks again"
            ),
        }
    }

    /// Hand the service the approval gate's standing choices, which a
    /// renamed own server carries to its new tool names. Set once.
    pub fn set_approval_policies(
        &self,
        policies: Arc<dyn crate::domain::tool_approval::ToolApprovalRepository>,
    ) -> bool {
        self.approval_policies.set(policies).is_ok()
    }

    /// Hand the service the gateway listing used before an own MCP server
    /// is stored. Set once.
    pub fn set_own_mcp_listing(
        &self,
        listing: std::sync::Weak<dyn crate::domain::own_mcp::OwnMcpListing>,
    ) -> bool {
        self.own_mcp_listing.set(listing).is_ok()
    }

    /// Hand the service the grounding of remote servers' tokens and the
    /// remote servers (`seal_gateway.remote_servers`), each with its
    /// grounding tool: a binding whose provider is one with a grounding
    /// tool is grounded with that tool when it is stored, rotated or
    /// introspected (AEGIS ADR-132 (7a) S2, ADR-136 G14); one whose server
    /// has none is never grounded (G14c). Set once; a second call changes
    /// nothing and answers `false`. The handle is weak: the tool invocation
    /// service that implements it holds this service.
    pub fn set_remote_grounding(
        &self,
        grounding: std::sync::Weak<dyn RemoteServerGrounding>,
        servers: Vec<RemoteServer>,
    ) -> bool {
        self.remote_grounding
            .set(RemoteGroundingHandle { grounding, servers })
            .is_ok()
    }

    /// The remote server of this node `provider` names, by its name or a
    /// former name (Carbon Forge ADR-0198, Update of 2026-10-21, R3 step 1).
    fn remote_server(&self, provider: &CredentialProvider) -> Option<&RemoteServer> {
        self.remote_grounding.get().and_then(|handle| {
            handle
                .servers
                .iter()
                .find(|s| s.is_named(provider.as_str()))
        })
    }

    /// Whether `tenant_id`'s people may bind the server `provider` names, and
    /// use a binding to it (AEGIS DEC-132 clause 13). The private platform
    /// server is bound by nobody on a node that does not name it.
    fn may_bind(&self, provider: &CredentialProvider, tenant_id: &TenantId) -> bool {
        match self.remote_server(provider) {
            Some(server) => server.admits_tenant(tenant_id.as_str()),
            None => provider.as_str() != PRIVATE_REMOTE_SERVER,
        }
    }

    fn require_may_bind(
        &self,
        provider: &CredentialProvider,
        tenant_id: &TenantId,
    ) -> Result<(), CredentialError> {
        if self.may_bind(provider, tenant_id) {
            return Ok(());
        }
        Err(CredentialError::TenantMayNotBind {
            server: provider.to_string(),
        })
    }

    /// Whether a call to the server `provider`, acting in `tenant_id`, may
    /// carry `binding`: it is active and to that server, which may be bound
    /// both in that tenant and in the one that holds the binding. Whose it
    /// is, [`Self::is_own_in`] decides.
    fn serves(
        &self,
        binding: &UserCredentialBinding,
        provider: &CredentialProvider,
        tenant_id: &TenantId,
    ) -> bool {
        binding.status == CredentialStatus::Active
            && self.same_server(&binding.provider, provider)
            && self.may_bind(provider, tenant_id)
            && self.may_bind(provider, &binding.tenant_id)
    }

    /// `provider` by its remote server's own name when it names a former
    /// name of one (Carbon Forge ADR-0198, Update of 2026-10-21, R3 step
    /// 1), else as given.
    fn current_provider(&self, provider: CredentialProvider) -> CredentialProvider {
        match self.remote_server(&provider) {
            Some(server) if server.name != provider.as_str() => {
                CredentialProvider::new(server.name.clone())
            }
            _ => provider,
        }
    }

    /// Whether the providers `a` and `b` name one server: equal, or one
    /// remote server by its name and a former name (Carbon Forge ADR-0198,
    /// Update of 2026-10-21, R3 step 1), so a binding stored under a former
    /// name is found for the server.
    fn same_server(&self, a: &CredentialProvider, b: &CredentialProvider) -> bool {
        a == b
            || self
                .remote_server(a)
                .is_some_and(|server| server.is_named(b.as_str()))
    }

    /// Re-lists the tools of a user-owned MCP server and rewrites the
    /// binding's reach with the count (AEGIS ADR-137 R7). It is listed for
    /// the person who asks, whose right to manage the binding was read; an
    /// operator is no member of the workspace and asks for its owner.
    async fn introspect_own_server(
        &self,
        actor: &CredentialActor,
        mut binding: UserCredentialBinding,
    ) -> anyhow::Result<UserCredentialBinding> {
        use crate::domain::own_mcp::{OwnMcpListFailure, OwnMcpListRequest};
        let server = binding.provider.to_string();
        if binding.status != CredentialStatus::Active {
            return Err(CredentialError::BindingNotActive {
                binding_id: binding.id.to_string(),
                status: format!("{:?}", binding.status).to_lowercase(),
            }
            .into());
        }
        let unreachable = |code: &str| CredentialError::ReachUnreachable {
            stage: ReachStage::Introspect,
            server: server.clone(),
            code: code.to_string(),
        };
        let asks = match actor {
            CredentialActor::User { user_id, .. } => user_id,
            CredentialActor::Operator { .. } => &binding.owner_user_id,
        };
        let Some(handover) = self
            .own_mcp_handover(&binding.tenant_id, asks, &server, Some(binding.id))
            .await?
        else {
            return Err(unreachable("SERVICE_UNAVAILABLE").into());
        };
        let listing = self
            .own_mcp_listing
            .get()
            .and_then(|weak| weak.upgrade())
            .ok_or_else(|| unreachable("SERVICE_UNAVAILABLE"))?;
        let tool_count = match listing
            .list_own_server(&OwnMcpListRequest {
                server: server.clone(),
                server_url: handover.server_url,
                headers: handover.headers,
            })
            .await
            .map(|tools| tools.len() as u32)
        {
            Ok(0) => {
                return Err(CredentialError::ReachRefused {
                    stage: ReachStage::Introspect,
                    server: server.clone(),
                    code: "NO_TOOLS".to_string(),
                    message: "the server lists no tools for this token".to_string(),
                }
                .into());
            }
            Ok(count) => count,
            Err(OwnMcpListFailure::Refused { code, text }) => {
                return Err(CredentialError::ReachRefused {
                    stage: ReachStage::Introspect,
                    server: server.clone(),
                    code,
                    message: text,
                }
                .into());
            }
            Err(OwnMcpListFailure::Unreachable) => {
                return Err(unreachable("SERVICE_UNAVAILABLE").into());
            }
        };
        let now = Utc::now();
        let previous = binding.metadata.reach.take();
        let host = previous.and_then(|reach| reach.host).or_else(|| {
            binding
                .metadata
                .service_url
                .as_deref()
                .and_then(|url| Url::parse(url).ok())
                .and_then(|url| url.host_str().map(str::to_string))
        });
        binding.metadata.reach = Some(BindingReach {
            kind: ReachKind::Server,
            instance_slug: None,
            instance_id: None,
            workspace_id: None,
            login: None,
            host,
            tool_count: Some(tool_count),
            grounded_at: now,
        });
        // No change of the server, so `updated_at` stays: an edit that is
        // under way is not refused for it.
        self.save_change(&binding, binding.updated_at).await?;
        Ok(binding)
    }

    /// `name` as a server of `owner_user_id` in `tenant_id` takes it in
    /// `scope`, `except` the binding being edited.
    fn own_server_name(
        &self,
        name: &str,
        scope: &CredentialScope,
        owner_user_id: &str,
        tenant_id: &TenantId,
        except: Option<CredentialBindingId>,
    ) -> crate::domain::own_mcp::OwnServerName {
        crate::domain::own_mcp::OwnServerName {
            name: name.to_string(),
            owner: crate::domain::own_mcp::scope_owner_id(scope, owner_user_id, tenant_id),
            tenant_id: tenant_id.clone(),
            except,
            remote_servers: self
                .remote_grounding
                .get()
                .map(|handle| handle.servers.clone())
                .unwrap_or_default(),
        }
    }

    /// The tool family `wanted` takes (AEGIS ADR-137 Update 2026-12-05 N1),
    /// or the refusal of a name that is not free (N2, N3). It is asked before
    /// the server is dialled, and once more in the transaction that stores
    /// the name: another server may have taken it meanwhile.
    async fn own_family_for(
        &self,
        wanted: &crate::domain::own_mcp::OwnServerName,
    ) -> Result<String, crate::domain::own_mcp::OwnMcpRefusal> {
        let others = self
            .repo
            .find_by_provider_suffix(&wanted.suffix())
            .await
            .map_err(|_| crate::domain::own_mcp::OwnMcpRefusal::Unavailable)?;
        wanted.check(&others)?;
        Ok(wanted.family())
    }

    /// Whether `binding` is a person's, team's or tenant's own MCP server
    /// (AEGIS ADR-137 R1): a `secret` with `metadata.service_url`, whose
    /// provider is no remote server of this node.
    fn is_own_server(&self, binding: &UserCredentialBinding) -> bool {
        binding.credential_type == CredentialType::Secret
            && binding.metadata.service_url.is_some()
            && !self.is_remote_server(&binding.provider)
    }

    /// The names an own server may not take (ADR-137 R2): the builtin tool
    /// families, `imap`, and this node's remote servers.
    fn reserved_own_names(&self) -> Vec<String> {
        let mut reserved = crate::infrastructure::tool_router::builtin_families();
        reserved.push("imap".to_string());
        if let Some(handle) = self.remote_grounding.get() {
            for server in &handle.servers {
                reserved.push(server.name.clone());
            }
        }
        reserved
    }

    /// Whether `actor` may hold a binding at `scope` in `tenant_id`
    /// (ADR-158 R14): anyone at personal; an owner or admin of the team at
    /// team; an owner or admin of the team anchored at the tenant at
    /// tenant. An operator who may write manages any binding (ADR-073).
    async fn may_hold_scope(
        &self,
        actor: &CredentialActor,
        scope: &CredentialScope,
        tenant_id: &TenantId,
    ) -> Result<(), crate::domain::own_mcp::OwnMcpRefusal> {
        use crate::domain::own_mcp::OwnMcpRefusal;
        let user_id = match actor {
            CredentialActor::Operator { may_write } => {
                return if *may_write {
                    Ok(())
                } else {
                    Err(OwnMcpRefusal::Forbidden)
                };
            }
            CredentialActor::User { user_id, .. } => user_id,
        };
        let allowed = match scope {
            CredentialScope::Personal => true,
            CredentialScope::Team { team_id } => self
                .manages_team(user_id, *team_id)
                .await
                .map_err(|_| OwnMcpRefusal::Forbidden)?,
            CredentialScope::Tenant => self
                .manages_tenant(user_id, tenant_id)
                .await
                .map_err(|_| OwnMcpRefusal::Forbidden)?,
        };
        if allowed {
            Ok(())
        } else {
            Err(OwnMcpRefusal::Forbidden)
        }
    }

    /// Whether `actor` may give `from` the scope `scope`, which stores it in
    /// the tenant `to`: they may hold the new scope, and a server that leaves
    /// a team is taken out only by the person who added it, while they may
    /// still hold the scope it has. Otherwise another administrator, or one
    /// who was removed, leaves with a credential the team may have replaced.
    /// Nobody moves a server into or out of a suspended team.
    async fn may_change_scope(
        &self,
        actor: &CredentialActor,
        from: &UserCredentialBinding,
        scope: &CredentialScope,
        to: &TenantId,
    ) -> Result<(), crate::domain::own_mcp::OwnMcpRefusal> {
        use crate::domain::own_mcp::{OwnMcpRefusal, ONLY_ITS_OWNER_MOVES_IT_OUT, TEAM_SUSPENDED};
        self.may_hold_scope(actor, scope, &from.tenant_id).await?;
        if leaves_its_holders(from, scope, to) {
            let added_it = match actor {
                CredentialActor::Operator { .. } => true,
                CredentialActor::User { user_id, .. } => *user_id == from.owner_user_id,
            };
            if !added_it
                || self
                    .may_hold_scope(actor, &from.scope, &from.tenant_id)
                    .await
                    .is_err()
            {
                return Err(OwnMcpRefusal::Unprocessable(
                    ONLY_ITS_OWNER_MOVES_IT_OUT.to_string(),
                ));
            }
        }
        let teams = teams_of_change(from, scope, to);
        if !teams.is_empty()
            && self
                .repo
                .any_team_suspended(&teams)
                .await
                .map_err(|_| OwnMcpRefusal::Unavailable)?
        {
            return Err(OwnMcpRefusal::Unprocessable(TEAM_SUSPENDED.to_string()));
        }
        Ok(())
    }

    /// Whether `actor` may change how `binding` is used and with what: for
    /// one shared with a team, who may hold that scope (ADR-158 R14), whoever
    /// stored it. Any other binding is decided by [`Self::load_for`] alone.
    async fn may_change_shared(
        &self,
        actor: &CredentialActor,
        binding: &UserCredentialBinding,
    ) -> Result<(), CredentialError> {
        if !matches!(binding.scope, CredentialScope::Team { .. }) {
            return Ok(());
        }
        self.may_hold_scope(actor, &binding.scope, &binding.tenant_id)
            .await
            .map_err(|_| CredentialError::TeamNotManaged)
    }

    /// List an own server's tools through the gateway (ADR-137 R6, R7):
    /// a refusal, an empty listing and an unreachable gateway are each
    /// `stage`'s refusal, with the sentence naming `host`.
    async fn list_own_tools(
        &self,
        stage: crate::domain::own_mcp::OwnMcpStage,
        server: &str,
        dial_url: String,
        headers: Vec<(String, String)>,
        host: &str,
    ) -> Result<Vec<crate::domain::own_mcp::OwnMcpTool>, crate::domain::own_mcp::OwnMcpRefusal>
    {
        use crate::domain::own_mcp::{
            listing_empty, listing_refused, OwnMcpListFailure, OwnMcpListRequest, OwnMcpRefusal,
        };
        let listing = self
            .own_mcp_listing
            .get()
            .and_then(|weak| weak.upgrade())
            .ok_or(OwnMcpRefusal::GatewayUnreachable(stage))?;
        match listing
            .list_own_server(&OwnMcpListRequest {
                server: server.to_string(),
                server_url: dial_url,
                headers,
            })
            .await
        {
            Ok(tools) if tools.is_empty() => {
                Err(OwnMcpRefusal::Unprocessable(listing_empty(stage, host)))
            }
            Ok(tools) => Ok(tools),
            Err(OwnMcpListFailure::Refused { code, text }) => Err(OwnMcpRefusal::ListingRefused {
                sentence: listing_refused(stage, host, &code, &text),
                code,
            }),
            Err(OwnMcpListFailure::Unreachable) => Err(OwnMcpRefusal::GatewayUnreachable(stage)),
        }
    }

    /// The reach a listing of `tool_count` tools at `host` records
    /// (ADR-137 R7).
    fn server_reach(host: String, tool_count: u32) -> BindingReach {
        BindingReach {
            kind: ReachKind::Server,
            instance_slug: None,
            instance_id: None,
            workspace_id: None,
            login: None,
            host: Some(host),
            tool_count: Some(tool_count),
            grounded_at: Utc::now(),
        }
    }

    /// `binding`'s stored OpenBao field `value`: the token, or the secret
    /// JSON of a templated server.
    async fn stored_own_value(
        &self,
        binding: &UserCredentialBinding,
    ) -> Result<SensitiveString, crate::domain::own_mcp::OwnMcpRefusal> {
        use crate::domain::own_mcp::OwnMcpRefusal;
        let stored = self
            .secrets
            .read_secret(
                &binding.secret_path.effective_mount(),
                binding.secret_path.path(),
                &AccessContext::system("aegis-credential-service"),
            )
            .await
            .map_err(|_| OwnMcpRefusal::Unavailable)?;
        stored
            .get("value")
            .cloned()
            .ok_or(OwnMcpRefusal::Unavailable)
    }

    /// Check `value` as `binding`'s new token, or new secret JSON when it
    /// has a template, as a store checks it (ADR-137 R2, ADR-158 R15), and
    /// list the server's tools with it (R7): the tools it lists, else the
    /// refusal of `stage`.
    async fn check_own_credential(
        &self,
        stage: crate::domain::own_mcp::OwnMcpStage,
        server: OwnServerSettings<'_>,
        value: &SensitiveString,
        reserved: &[String],
    ) -> Result<
        (
            crate::domain::own_mcp::PreparedOwnMcp,
            Vec<crate::domain::own_mcp::OwnMcpTool>,
        ),
        crate::domain::own_mcp::OwnMcpRefusal,
    > {
        use crate::domain::own_mcp::{prepare_own_mcp, OwnMcpRefusal, TEMPLATE_NEEDS_SECRET};
        let OwnServerSettings {
            name,
            family,
            label,
            url,
            template,
        } = server;
        let secret = match template {
            None => None,
            Some(_) => {
                let parsed: serde_json::Value = serde_json::from_str(value.expose())
                    .map_err(|_| OwnMcpRefusal::Unprocessable(TEMPLATE_NEEDS_SECRET.to_string()))?;
                match parsed {
                    serde_json::Value::Object(map) => Some(map),
                    _ => {
                        return Err(OwnMcpRefusal::Unprocessable(
                            TEMPLATE_NEEDS_SECRET.to_string(),
                        ))
                    }
                }
            }
        };
        let token = template.is_none().then(|| value.expose());
        let prepared =
            prepare_own_mcp(name, label, url, token, template, secret.as_ref(), reserved)?;
        let tools = self
            .list_own_tools(
                stage,
                family,
                prepared.dial_url(),
                prepared.headers.clone(),
                &prepared.host,
            )
            .await?;
        Ok((prepared, tools))
    }

    /// Whether `provider` names a remote server of this node.
    fn is_remote_server(&self, provider: &CredentialProvider) -> bool {
        self.remote_server(provider).is_some()
    }

    /// Whether `provider` names a remote server of this node that has a
    /// grounding tool (AEGIS ADR-136 G14).
    fn has_grounding_tool(&self, provider: &CredentialProvider) -> bool {
        self.remote_server(provider)
            .is_some_and(|server| server.grounding_tool.is_some())
    }

    /// What `token` reaches on the remote server `provider` names, or
    /// `None` when `provider` is no remote server of this node or one with
    /// no grounding tool, which is then never called (AEGIS ADR-132 (7a)
    /// S2, ADR-136 G14c). A grounding that gives no reach is the refusal of
    /// `stage`, and nothing is grounded twice.
    async fn ground_reach(
        &self,
        stage: ReachStage,
        tenant_id: &TenantId,
        owner_user_id: &str,
        provider: &CredentialProvider,
        token: &SensitiveString,
    ) -> anyhow::Result<Option<BindingReach>> {
        let Some(handle) = self.remote_grounding.get() else {
            return Ok(None);
        };
        // Carbon Forge ADR-0198, Update of 2026-10-21, R3 step 1: a former
        // name grounds with its server, called by the server's own name.
        let Some(entry) = handle
            .servers
            .iter()
            .find(|s| s.is_named(provider.as_str()))
        else {
            return Ok(None);
        };
        let server = entry.name.as_str();
        let Some(tool) = entry.grounding_tool.as_deref() else {
            return Ok(None);
        };
        let Some(grounding) = handle.grounding.upgrade() else {
            tracing::error!(
                server,
                "the remote server grounding is gone; nothing was grounded"
            );
            return Err(CredentialError::ReachUnreachable {
                stage,
                server: server.to_string(),
                code: "SERVICE_UNAVAILABLE".to_string(),
            }
            .into());
        };
        let payload = match grounding
            .ground_token(tenant_id, owner_user_id, server, tool, token)
            .await
        {
            Ok(payload) => payload,
            Err(GroundingRefusal::Refused { code, message }) => {
                return Err(CredentialError::ReachRefused {
                    stage,
                    server: server.to_string(),
                    code,
                    message,
                }
                .into());
            }
            Err(GroundingRefusal::Unreachable { code, detail }) => {
                tracing::warn!(server, code = %code, detail = %detail, "a remote server's token could not be grounded");
                return Err(CredentialError::ReachUnreachable {
                    stage,
                    server: server.to_string(),
                    code,
                }
                .into());
            }
        };
        match reach_from_tool(tool, &payload, Utc::now()) {
            Ok(reach) => Ok(Some(reach)),
            Err(ReachReading::NotReported) => Err(CredentialError::ReachNotReported {
                stage,
                server: server.to_string(),
                missing: ReachSubject::Instances,
            }
            .into()),
            Err(ReachReading::NoLogin) => Err(CredentialError::ReachNotReported {
                stage,
                server: server.to_string(),
                missing: ReachSubject::Account,
            }
            .into()),
            Err(ReachReading::NoInstance) => Err(CredentialError::ReachesNoInstance {
                stage,
                server: server.to_string(),
            }
            .into()),
        }
    }

    /// Whether `user_id` is an owner or admin of `team_id`. There is no
    /// membership role named team administrator; owner and admin both manage.
    async fn manages_team(&self, user_id: &str, team_id: uuid::Uuid) -> anyhow::Result<bool> {
        let Some(memberships) = self.membership_repo.as_ref() else {
            return Ok(false);
        };
        let member = memberships
            .find_by_team(&TeamId(team_id))
            .await
            .map_err(|e| anyhow!("team membership lookup failed: {e}"))?
            .into_iter()
            .find(|m| m.user_id == user_id && m.status == MembershipStatus::Active);
        Ok(member.is_some_and(|m| m.role.can_manage_membership()))
    }

    /// Whether `user_id` administers the team anchored at `tenant_id`. That
    /// is the tenant administrator this codebase has: the same owner or
    /// admin membership, not a distinct role.
    async fn manages_tenant(&self, user_id: &str, tenant_id: &TenantId) -> anyhow::Result<bool> {
        let Some(teams) = self.team_repo.as_ref() else {
            return Ok(false);
        };
        let Some(team) = teams
            .find_by_tenant_id(tenant_id)
            .await
            .map_err(|e| anyhow!("team lookup failed: {e}"))?
        else {
            return Ok(false);
        };
        self.manages_team(user_id, team.id.0).await
    }

    /// Whether `user_id` may use `binding` on a call: their own personal
    /// binding, a team binding of a team they belong to, or a tenant binding
    /// of their tenant.
    async fn may_use_on_call(
        &self,
        user_id: &str,
        binding: &UserCredentialBinding,
    ) -> anyhow::Result<bool> {
        if binding.status != CredentialStatus::Active {
            return Ok(false);
        }
        match binding.scope {
            CredentialScope::Personal => Ok(binding.owner_user_id == user_id),
            CredentialScope::Tenant => Ok(true),
            CredentialScope::Team { team_id } => {
                let Some(memberships) = self.membership_repo.as_ref() else {
                    return Ok(false);
                };
                memberships
                    .is_active_member(user_id, &TeamId(team_id))
                    .await
                    .map_err(|e| anyhow!("team membership lookup failed: {e}"))
            }
        }
    }

    /// Whether `actor` may perform `access` on `binding`. A binding is reached
    /// in the workspace it belongs to: a person's own and a tenant's in the
    /// tenant it is stored in, a team's in that team's workspace (Zaru
    /// ADR-0085 S5).
    async fn may_access(
        &self,
        actor: &CredentialActor,
        binding: &UserCredentialBinding,
        access: BindingAccess,
    ) -> anyhow::Result<bool> {
        let (user_id, tenant_id) = match actor {
            CredentialActor::Operator { may_write } => {
                return Ok(access == BindingAccess::Read || *may_write)
            }
            CredentialActor::User { user_id, tenant_id } => (user_id, tenant_id),
        };
        if &binding.owner_user_id == user_id && &binding.tenant_id == tenant_id {
            return Ok(true);
        }
        if binding.scope == CredentialScope::Tenant {
            if &binding.tenant_id != tenant_id {
                return Ok(false);
            }
            if access == BindingAccess::Read {
                return Ok(true);
            }
            return self.manages_tenant(user_id, tenant_id).await;
        }
        let CredentialScope::Team { team_id } = binding.scope else {
            return Ok(false);
        };
        // A team's binding is the team's in the team's workspace and in no
        // other: a member who acts in their own workspace, or in another
        // team's, is answered as for an id that does not exist.
        let teams_workspace =
            crate::domain::own_mcp::scope_owner_id(&binding.scope, user_id, tenant_id);
        if tenant_id.as_str() != teams_workspace {
            return Ok(false);
        }
        let Some(memberships) = self.membership_repo.as_ref() else {
            return Ok(false);
        };
        let member = memberships
            .find_by_team(&TeamId(team_id))
            .await
            .map_err(|e| anyhow!("team membership lookup failed: {e}"))?
            .into_iter()
            .find(|m| &m.user_id == user_id && m.status == MembershipStatus::Active);
        Ok(match (member, access) {
            (Some(_), BindingAccess::Read) => true,
            (Some(m), BindingAccess::Manage) => m.role.can_manage_membership(),
            (None, _) => false,
        })
    }

    /// Load `binding_id` for `actor`. A binding that does not exist and one
    /// the actor may not reach produce the same error, word for word.
    async fn load_for(
        &self,
        actor: &CredentialActor,
        binding_id: &CredentialBindingId,
        access: BindingAccess,
    ) -> anyhow::Result<UserCredentialBinding> {
        let not_found = || anyhow!("Credential binding not found: {}", binding_id);
        let binding = self
            .repo
            .find_by_id(binding_id)
            .await?
            .ok_or_else(not_found)?;
        if self.may_access(actor, &binding, access).await? {
            Ok(binding)
        } else {
            Err(not_found())
        }
    }

    /// The binding `binding_id` when it is `actor`'s alone and lies in a
    /// team's workspace, where they act: the one a person may move to their
    /// own (Zaru ADR-0085 S9). An operator is answered as for an id that
    /// does not exist.
    async fn own_in_a_team(
        &self,
        actor: &CredentialActor,
        binding_id: &CredentialBindingId,
    ) -> anyhow::Result<UserCredentialBinding> {
        let CredentialActor::User { user_id, .. } = actor else {
            return Err(anyhow!("Credential binding not found: {}", binding_id));
        };
        let binding = self
            .load_for(actor, binding_id, BindingAccess::Manage)
            .await?;
        // A sign-in that was begun and not completed holds no secret yet.
        let connected = matches!(
            binding.status,
            CredentialStatus::Active | CredentialStatus::Expired
        );
        if &binding.owner_user_id != user_id
            || binding.scope != CredentialScope::Personal
            || !binding.tenant_id.is_team()
            || !connected
        {
            return Err(CredentialError::NotMovable.into());
        }
        Ok(binding)
    }

    /// RFC 6749 §4.1.3 + RFC 7636 authorization-code-for-token exchange.
    ///
    /// Posts to `provider.token_url` and returns the parsed token response.
    /// Never logs the `code`, `code_verifier`, `client_secret`, or any returned
    /// token material.
    async fn exchange_authorization_code(
        &self,
        provider: &CredentialProvider,
        code: &str,
        pending: &OAuthPendingState,
    ) -> Result<OAuthTokenResponse, CredentialError> {
        self.post_token_request(
            provider,
            "authorization-code exchange",
            &[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", &pending.redirect_uri),
                ("code_verifier", &pending.pkce_verifier),
            ],
        )
        .await
    }

    /// RFC 6749 §6 refresh-token grant (ADR-125 D3).
    async fn refresh_access_token(
        &self,
        provider: &CredentialProvider,
        refresh_token: &SensitiveString,
    ) -> Result<OAuthTokenResponse, CredentialError> {
        self.post_token_request(
            provider,
            "refresh-token grant",
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token.expose()),
            ],
        )
        .await
    }

    /// Post `grant` to the provider's token endpoint with the client's
    /// credentials, as `application/x-www-form-urlencoded`. `client_secret`
    /// is included only for confidential clients. Logs the provider, the
    /// redacted URL and the outcome; never a code, verifier, secret or token.
    async fn post_token_request(
        &self,
        provider: &CredentialProvider,
        purpose: &'static str,
        grant: &[(&str, &str)],
    ) -> Result<OAuthTokenResponse, CredentialError> {
        let cfg = self
            .oauth_providers
            .get(provider)
            .ok_or_else(|| CredentialError::ProviderNotConfigured(provider.to_string()))?;

        // Read to check its scheme before any request is sent.
        ensure_secure_token_url(cfg.token_url.expose())?;

        let mut form: Vec<(&str, &str)> = grant.to_vec();
        form.push(("client_id", &cfg.client_id));
        let secret_holder;
        if let Some(s) = &cfg.client_secret {
            secret_holder = s.expose().to_string();
            form.push(("client_secret", &secret_holder));
        }

        tracing::info!(
            provider = %provider,
            token_url = %cfg.token_url.redacted(),
            "Posting OAuth {purpose} to provider token endpoint"
        );

        let resp = self
            .http
            // Read to send the request to the token endpoint.
            .post(cfg.token_url.expose())
            .header("Accept", "application/json")
            .form(&form)
            .send()
            .await
            .map_err(|e| CredentialError::HttpError(e.to_string()))?;

        let status = resp.status();

        if status.is_success() {
            let body = resp
                .text()
                .await
                .map_err(|e| CredentialError::HttpError(e.to_string()))?;
            let token: OAuthTokenResponse = serde_json::from_str(&body).map_err(|e| {
                // Do NOT include the raw body in the error — it contains the token.
                CredentialError::InvalidResponse(format!("deserialisation failed: {e}"))
            })?;
            tracing::info!(
                provider = %provider,
                scope = ?token.scope,
                expires_in = ?token.expires_in,
                has_refresh_token = token.refresh_token.is_some(),
                "OAuth {purpose} succeeded"
            );
            Ok(token)
        } else if status.is_client_error() {
            // RFC 6749 §5.2: expect a JSON error object with `error` + optional
            // `error_description`. Fall back to a generic variant if the
            // provider returns something non-conforming.
            let body = resp.text().await.unwrap_or_default();
            match serde_json::from_str::<OAuthErrorResponse>(&body) {
                Ok(err) => {
                    tracing::warn!(
                        provider = %provider,
                        error = %err.error,
                        "Provider rejected OAuth {purpose}"
                    );
                    Err(CredentialError::OAuthExchangeFailed {
                        error: err.error,
                        description: err.error_description,
                    })
                }
                Err(_) => Err(CredentialError::OAuthExchangeFailed {
                    error: format!("http_{}", status.as_u16()),
                    description: None,
                }),
            }
        } else {
            Err(CredentialError::HttpError(format!(
                "unexpected status {} from token endpoint",
                status
            )))
        }
    }

    /// The verified email address the provider's userinfo answers for
    /// `access_token` (OpenID Connect Core §5.3), for an OAuth mailbox whose
    /// token response named none. Logs the outcome, never the token.
    async fn userinfo_email(
        &self,
        access_token: &SensitiveString,
    ) -> Result<String, CredentialError> {
        ensure_secure_token_url(&self.mail_userinfo_url)?;
        let resp = self
            .http
            .get(&self.mail_userinfo_url)
            .bearer_auth(access_token.expose())
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|e| CredentialError::HttpError(e.to_string()))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(CredentialError::InvalidResponse(format!(
                "the provider's userinfo answered {status}"
            )));
        }
        let claims: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| CredentialError::InvalidResponse(format!("userinfo: {e}")))?;
        if claims.get("email_verified") == Some(&serde_json::Value::Bool(false)) {
            return Err(CredentialError::InvalidResponse(
                "the userinfo's email is not verified".to_string(),
            ));
        }
        claims
            .get("email")
            .and_then(|e| e.as_str())
            .filter(|e| e.contains('@'))
            .map(str::to_string)
            .ok_or_else(|| {
                CredentialError::InvalidResponse("the userinfo carries no email".to_string())
            })
    }

    /// Mark `binding` `Expired` and publish [`CredentialEvent::CredentialExpired`].
    /// One that was changed or deleted since it was read is left as it is.
    async fn expire(&self, mut binding: UserCredentialBinding) -> anyhow::Result<()> {
        let as_read = binding.updated_at;
        binding.status = CredentialStatus::Expired;
        binding.updated_at = Utc::now();
        if let Err(e) = self.save_change(&binding, as_read).await {
            if matches!(e.downcast_ref(), Some(CredentialError::ChangedMeanwhile)) {
                tracing::info!(
                    binding_id = %binding.id,
                    "a binding was changed while its token was refreshed; it is not set Expired"
                );
                return Ok(());
            }
            return Err(e);
        }
        tracing::warn!(
            binding_id = %binding.id,
            provider = %binding.provider,
            "OAuth token can no longer be refreshed; binding set Expired"
        );
        self.event_bus
            .publish_credential_event(CredentialEvent::CredentialExpired {
                binding_id: binding.id,
                tenant_id: binding.tenant_id,
            });
        Ok(())
    }
}

/// Google's OpenID Connect userinfo endpoint, where an OAuth mailbox's
/// address is read when its token response carries no id_token naming one
/// (AEGIS ADR-125's Update of 2026-10-07 clauses 8 and 10, 8a). Like
/// [`crate::infrastructure::mail::XOAUTH2_MAIL_SCOPE`]'s hosts it belongs to the scope that made the
/// binding a mailbox, not to a provider name.
pub const MAIL_USERINFO_URL: &str = "https://openidconnect.googleapis.com/v1/userinfo";

/// The error a mailbox check's refusal answers: `mailbox_host_not_allowed`
/// for an endpoint the guard refused, else `mailbox_unreachable` with the
/// server's reply (ADR-125 D1; its Update of 2026-10-07 clause 10, 8a).
fn mailbox_check_refusal(failure: MailboxCheckFailure, address: &str) -> CredentialError {
    if let CheckFailureKind::HostNotAllowed { field } = failure.kind {
        tracing::warn!(
            address = %address,
            field,
            reason = %failure.reply,
            "Mailbox check refused an endpoint outside the rule; no connection made"
        );
        return CredentialError::MailboxHostNotAllowed {
            field: field.to_string(),
            reason: failure.reply,
        };
    }
    tracing::info!(
        address = %address,
        protocol = %failure.protocol,
        reply = %failure.reply,
        "Mailbox check failed; no binding stored"
    );
    CredentialError::MailboxUnreachable {
        protocol: failure.protocol.to_string(),
        reply: failure.reply,
    }
}

/// The error a calendar check's refusal answers: `calendar_unreachable` with
/// the server's status and reply (AEGIS ADR-138 K5). The reply arrives with
/// the token already redacted.
fn calendar_check_refusal(failure: CalendarCheckFailure, address: &str) -> CredentialError {
    tracing::info!(
        address = %address,
        status = ?failure.status,
        reply = %failure.reply,
        "Calendar check failed; no binding stored"
    );
    CredentialError::CalendarUnreachable {
        status: failure.status,
        reply: failure.reply,
    }
}

/// The URL of a calendar account connected by password, refused unless it
/// is an absolute `https` URL with a host, on port 443, carrying no user
/// name or password (AEGIS ADR-138 K10). Nothing is resolved or dialled
/// here; the transport's address rule judges the addresses.
fn calendar_url_refusal(url: &str) -> Result<(), CredentialError> {
    let not_allowed = |reason: String| CredentialError::CalendarHostNotAllowed {
        field: "url".to_string(),
        reason,
    };
    let parsed = url::Url::parse(url.trim()).map_err(|e| {
        CredentialError::InvalidCalendarSettings(format!("url is not an absolute URL: {e}"))
    })?;
    if parsed.scheme() != "https" {
        return Err(not_allowed(format!(
            "url must be an https URL; the calendar check does not connect over {}",
            parsed.scheme()
        )));
    }
    if parsed.host().is_none() {
        return Err(not_allowed("url must name a host".to_string()));
    }
    let port = parsed
        .port_or_known_default()
        .unwrap_or(crate::infrastructure::calendar::CALDAV_PORT);
    if port != crate::infrastructure::calendar::CALDAV_PORT {
        return Err(not_allowed(format!(
            "url must be on port 443; the calendar check does not connect to port {port}"
        )));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(not_allowed(
            "url must not carry a user name or password; give them as username and password"
                .to_string(),
        ));
    }
    Ok(())
}

/// The email address in an OpenID Connect ID token's claims. The token came
/// straight from the token endpoint over TLS, which OpenID Connect Core
/// §3.1.3.7 accepts in place of validating its signature; an address the
/// provider marks unverified is refused.
fn email_from_id_token(id_token: &SensitiveString) -> Result<String, CredentialError> {
    let claims = id_token
        .expose()
        .split('.')
        .nth(1)
        .ok_or_else(|| CredentialError::InvalidResponse("id_token is not a JWT".to_string()))?;
    let bytes = URL_SAFE_NO_PAD
        .decode(claims.trim_end_matches('='))
        .map_err(|e| CredentialError::InvalidResponse(format!("id_token claims: {e}")))?;
    let claims: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|e| CredentialError::InvalidResponse(format!("id_token claims: {e}")))?;
    if claims.get("email_verified") == Some(&serde_json::Value::Bool(false)) {
        return Err(CredentialError::InvalidResponse(
            "the id_token's email is not verified".to_string(),
        ));
    }
    claims
        .get("email")
        .and_then(|e| e.as_str())
        .filter(|e| e.contains('@'))
        .map(str::to_string)
        .ok_or_else(|| {
            CredentialError::InvalidResponse("the id_token carries no email claim".to_string())
        })
}

#[async_trait]
impl CredentialManagementService for StandardCredentialManagementService {
    // -----------------------------------------------------------------------
    // store_api_key
    // -----------------------------------------------------------------------

    async fn store_api_key(&self, cmd: StoreApiKeyCommand) -> anyhow::Result<CredentialBindingId> {
        let StoreApiKeyCommand {
            owner_user_id,
            tenant_id,
            provider,
            label,
            scope,
            api_key_value,
            credential_type,
        } = cmd;
        let label = crate::domain::credential::checked_label(&label)
            .ok_or(CredentialError::LabelRefused)?;
        // Carbon Forge ADR-0198, Update of 2026-10-21, R3 step 1: a binding
        // stored for a former name is stored for its server.
        let provider = self.current_provider(provider);
        self.require_may_bind(&provider, &tenant_id)?;
        // Before anything is grounded: an App's key goes to no server.
        if credential_type == CredentialType::App
            || provider.as_str() == crate::domain::provider_api::APP_CONNECTION
        {
            return Err(CredentialError::AppConnectionOnly.into());
        }
        // ADR-078 SD5: the person's tier caps how many credentials they hold.
        self.hold_new_credential(&owner_user_id, &tenant_id, &scope)
            .await?;
        // A remote server's token is grounded before anything is written:
        // a token whose reach is unknown is never stored (ADR-132 (7a) S2).
        let reach = self
            .ground_reach(
                ReachStage::Store,
                &tenant_id,
                &owner_user_id,
                &provider,
                &api_key_value,
            )
            .await?;
        let binding_id = CredentialBindingId::new();
        let secret_path = user_credential_path(&tenant_id, &owner_user_id, &binding_id);

        let now = Utc::now();
        let binding = UserCredentialBinding {
            id: binding_id,
            owner_user_id: owner_user_id.to_string(),
            tenant_id: tenant_id.clone(),
            credential_type: credential_type.clone(),
            provider: provider.clone(),
            secret_path,
            scope,
            status: CredentialStatus::Active,
            metadata: CredentialMetadata {
                label,
                tags: None,
                service_url: None,
                external_account_id: None,
                oauth_scopes: None,
                mailbox: None,
                reach,
                calendar: None,
                credential_template: None,
                secret_replaced_at: None,
                app: None,
            },
            grants: Vec::new(),
            created_at: now,
            updated_at: now,
        };

        // The raw API key goes to OpenBao under the binding's path.
        let secret_data = HashMap::from([("value".to_string(), api_key_value)]);
        self.store_new(&binding, secret_data, None).await?;

        self.event_bus
            .publish_credential_event(CredentialEvent::CredentialCreated {
                binding_id,
                owner_user_id: owner_user_id.to_string(),
                tenant_id: tenant_id.clone(),
                provider,
                credential_type,
            });

        Ok(binding_id)
    }

    async fn store_own_mcp_server(
        &self,
        cmd: StoreOwnMcpServer,
    ) -> Result<UserCredentialBinding, crate::domain::own_mcp::OwnMcpRefusal> {
        use crate::domain::own_mcp::{prepare_own_mcp, OwnMcpRefusal, OwnMcpStage};
        let StoreOwnMcpServer {
            owner_user_id,
            tenant_id,
            name,
            label,
            url,
            scope,
            token,
            template,
            secret,
        } = cmd;

        self.may_hold_scope(
            &CredentialActor::User {
                user_id: owner_user_id.clone(),
                tenant_id: tenant_id.clone(),
            },
            &scope,
            &tenant_id,
        )
        .await?;

        // ADR-078 SD5: an own server is one of its person's credentials,
        // held to their tier before it is checked, dialled or stored. A tier
        // that cannot be read is the vault being unavailable.
        self.hold_scope_to_tier(&owner_user_id, &tenant_id, &scope)
            .await
            .map_err(own_server_tier_refusal)?;

        let reserved = self.reserved_own_names();
        let prepared = prepare_own_mcp(
            &name,
            &label,
            &url,
            token.as_ref().map(SensitiveString::expose),
            template.as_ref(),
            secret.as_ref(),
            &reserved,
        )?;

        // N1 to N3: the family it takes in its scope, or the refusal.
        let wanted = self.own_server_name(&prepared.name, &scope, &owner_user_id, &tenant_id, None);
        let family = self.own_family_for(&wanted).await?;

        let tool_count = self
            .list_own_tools(
                OwnMcpStage::Store,
                &family,
                prepared.dial_url(),
                prepared.headers.clone(),
                &prepared.host,
            )
            .await?
            .len() as u32;

        let binding_id = CredentialBindingId::new();
        let secret_path = user_credential_path(&tenant_id, &owner_user_id, &binding_id);
        let secret_data = HashMap::from([("value".to_string(), prepared.secret_value)]);
        let now = Utc::now();
        let provider = CredentialProvider::new(family);
        let binding = UserCredentialBinding {
            id: binding_id,
            owner_user_id: owner_user_id.clone(),
            tenant_id: tenant_id.clone(),
            credential_type: CredentialType::Secret,
            provider: provider.clone(),
            secret_path,
            scope,
            status: CredentialStatus::Active,
            metadata: CredentialMetadata {
                label: prepared.label,
                tags: None,
                service_url: Some(prepared.url),
                external_account_id: None,
                oauth_scopes: None,
                mailbox: None,
                reach: Some(BindingReach {
                    kind: ReachKind::Server,
                    instance_slug: None,
                    instance_id: None,
                    workspace_id: None,
                    login: None,
                    host: Some(prepared.host),
                    tool_count: Some(tool_count),
                    grounded_at: now,
                }),
                calendar: None,
                credential_template: prepared.template,
                secret_replaced_at: None,
                app: None,
            },
            grants: Vec::new(),
            created_at: now,
            updated_at: now,
        };
        // Another server may have taken the name while this one was dialled;
        // that refusal says so.
        self.store_new(&binding, secret_data, Some(&wanted))
            .await
            .map_err(|e| {
                e.downcast::<OwnMcpRefusal>()
                    .unwrap_or(OwnMcpRefusal::GatewayUnreachable(OwnMcpStage::Store))
            })?;
        self.event_bus
            .publish_credential_event(CredentialEvent::CredentialCreated {
                binding_id,
                owner_user_id,
                tenant_id,
                provider,
                credential_type: CredentialType::Secret,
            });
        Ok(binding)
    }

    async fn update_own_mcp_server(
        &self,
        actor: &CredentialActor,
        binding_id: &CredentialBindingId,
        cmd: UpdateOwnMcpServer,
    ) -> Result<UserCredentialBinding, crate::domain::own_mcp::OwnMcpRefusal> {
        use crate::domain::own_mcp::{
            prepare_own_mcp, OwnMcpRefusal, OwnMcpStage, NOT_AN_OWN_SERVER,
        };
        let mut binding = self
            .load_for(actor, binding_id, BindingAccess::Manage)
            .await
            .map_err(|_| OwnMcpRefusal::NotFound)?;
        if !self.is_own_server(&binding) {
            return Err(OwnMcpRefusal::Unprocessable(NOT_AN_OWN_SERVER.to_string()));
        }
        let from = binding.clone();
        let stored_url = binding.metadata.service_url.clone().unwrap_or_default();
        let name = cmd
            .name
            .unwrap_or_else(|| crate::domain::own_mcp::binding_own_name(&binding));
        let label = cmd.label.unwrap_or_else(|| binding.metadata.label.clone());
        let url = cmd.url.unwrap_or_else(|| stored_url.clone());
        let scope = cmd.scope.unwrap_or_else(|| binding.scope.clone());
        let template = cmd
            .template
            .or_else(|| binding.metadata.credential_template.clone());

        // The scope decides the tenant (Zaru ADR-0085 S1). Only a change of
        // scope moves a server; any other edit leaves it where it is.
        let mut tenant = binding.tenant_id.clone();
        if scope != binding.scope {
            tenant = tenant_of_scope(&scope, &binding.owner_user_id, &binding.tenant_id)
                .map_err(|_| OwnMcpRefusal::Unavailable)?;
            self.may_change_scope(actor, &binding, &scope, &tenant)
                .await?;
            let moves = tenant != binding.tenant_id;
            // A Free person shares nothing out of their own tenant.
            self.refuse_sharing_on_free(&binding.tenant_id, &scope)
                .await
                .map_err(own_server_tier_refusal)?;
            // Into a team, out of one, or into another tenant, the binding is
            // counted anew, where it is going. Between personal and tenant in
            // one tenant its person's count already holds it.
            if moves
                || shared_with_a_team(&binding)
                || matches!(scope, CredentialScope::Team { .. })
            {
                self.hold_scope_to_tier(&binding.owner_user_id, &tenant, &scope)
                    .await
                    .map_err(own_server_tier_refusal)?;
            }
        }

        // The name, the label, the address and the template of a team's server
        // are the team's; asked before the server is dialled with its
        // credential.
        let edits_settings = name != crate::domain::own_mcp::binding_own_name(&binding)
            || label != binding.metadata.label
            || url != stored_url
            || template != binding.metadata.credential_template;
        if edits_settings {
            self.may_change_shared(actor, &from)
                .await
                .map_err(|e| OwnMcpRefusal::Unprocessable(e.to_string()))?;
        }

        let reserved = self.reserved_own_names();
        // N1 to N3: a new name or scope is a new family, checked as a store
        // checks it. A label alone changes no family and dials nothing (N5).
        let owner = crate::domain::own_mcp::scope_owner_id(&scope, &binding.owner_user_id, &tenant);
        let mut family =
            crate::domain::own_mcp::own_family(&name, &crate::domain::own_mcp::short_id(&owner));
        let mut new_name = None;
        if family != binding.provider.as_str() {
            prepare_own_mcp(
                &name,
                &label,
                &url,
                Some("unchanged"),
                None,
                None,
                &reserved,
            )?;
            let wanted = self.own_server_name(
                &name,
                &scope,
                &binding.owner_user_id,
                &tenant,
                Some(binding.id),
            );
            family = self.own_family_for(&wanted).await?;
            new_name = Some(wanted);
        }
        let dials_anew = family != binding.provider.as_str()
            || url != stored_url
            || template != binding.metadata.credential_template;
        let (prepared, reach) = if dials_anew {
            let value = self.stored_own_value(&binding).await?;
            let (prepared, tools) = self
                .check_own_credential(
                    OwnMcpStage::Edit,
                    OwnServerSettings {
                        name: &name,
                        family: &family,
                        label: &label,
                        url: &url,
                        template: template.as_ref(),
                    },
                    &value,
                    &reserved,
                )
                .await?;
            let reach = Self::server_reach(prepared.host.clone(), tools.len() as u32);
            (prepared, Some(reach))
        } else {
            // Nothing the gateway dials changed: R2's checks of the name,
            // the label and the address, and no dial. The stand-in token
            // only satisfies the token rule; nothing is stored from it.
            let prepared = prepare_own_mcp(
                &name,
                &label,
                &url,
                Some("unchanged"),
                None,
                None,
                &reserved,
            )?;
            (prepared, binding.metadata.reach.clone())
        };

        let renamed_from =
            (family != binding.provider.as_str()).then(|| binding.provider.as_str().to_string());
        binding.provider = CredentialProvider::new(family);
        binding.metadata.label = prepared.label;
        binding.metadata.service_url = Some(prepared.url);
        binding.metadata.credential_template = template;
        binding.metadata.reach = reach;
        binding.scope = scope;
        binding.updated_at = Utc::now();
        // Listing the tools took as long as the server did; the right may
        // have ended meanwhile.
        if binding.scope != from.scope {
            self.may_change_scope(actor, &from, &binding.scope, &tenant)
                .await?;
        }
        if edits_settings {
            self.may_change_shared(actor, &from)
                .await
                .map_err(|e| OwnMcpRefusal::Unprocessable(e.to_string()))?;
        }
        // A change of scope reads its right once more with the row's change,
        // whether or not it changes the tenant. So is a new name.
        let scope = binding.scope.clone();
        let right = if scope == from.scope {
            MoveRight {
                name: new_name,
                ..NO_TEAMS
            }
        } else {
            MoveRight {
                manager: match actor {
                    CredentialActor::Operator { .. } => None,
                    CredentialActor::User { user_id, .. } => Some(user_id.clone()),
                },
                teams: teams_of_change(&from, &scope, &tenant),
                name: new_name,
            }
        };
        let stored = if tenant == binding.tenant_id {
            let answer = self.repo.update(&binding, from.updated_at, &right).await;
            match answer {
                Ok(MoveAnswer::Moved) => Ok(Some(binding)),
                Ok(MoveAnswer::RightEnded) => Ok(None),
                Ok(MoveAnswer::Changed) => Err(CredentialError::ChangedMeanwhile.into()),
                Err(e) => Err(e),
            }
        } else {
            binding.tenant_id = tenant.clone();
            self.move_to_tenant(&from, binding, &right).await
        };
        let stored = stored.map_err(|e| {
            // The new name was taken meanwhile.
            let e = match e.downcast::<OwnMcpRefusal>() {
                Ok(taken) => return taken,
                Err(e) => e,
            };
            if matches!(e.downcast_ref(), Some(CredentialError::ChangedMeanwhile)) {
                return OwnMcpRefusal::ChangedMeanwhile;
            }
            tracing::warn!(
                binding = %from.id.0,
                error = %e,
                "a change of an own server could not be stored"
            );
            OwnMcpRefusal::Unavailable
        })?;
        let Some(binding) = stored else {
            // Asked again, for the sentence that says which right ended.
            self.may_change_scope(actor, &from, &scope, &tenant).await?;
            return Err(OwnMcpRefusal::Unavailable);
        };
        if let Some(from) = renamed_from {
            self.carry_standing_choices(&binding, &from).await;
        }
        Ok(binding)
    }

    async fn own_mcp_tools(
        &self,
        actor: &CredentialActor,
        binding_id: &CredentialBindingId,
    ) -> Result<Vec<crate::domain::own_mcp::OwnMcpTool>, crate::domain::own_mcp::OwnMcpRefusal>
    {
        use crate::domain::own_mcp::{OwnMcpRefusal, OwnMcpStage, NOT_AN_OWN_SERVER};
        let binding = self
            .load_for(actor, binding_id, BindingAccess::Read)
            .await
            .map_err(|_| OwnMcpRefusal::NotFound)?;
        if !self.is_own_server(&binding) {
            return Err(OwnMcpRefusal::Unprocessable(NOT_AN_OWN_SERVER.to_string()));
        }
        let value = self.stored_own_value(&binding).await?;
        let (_, tools) = self
            .check_own_credential(
                OwnMcpStage::List,
                OwnServerSettings {
                    name: &crate::domain::own_mcp::binding_own_name(&binding),
                    family: binding.provider.as_str(),
                    label: &binding.metadata.label,
                    url: binding.metadata.service_url.as_deref().unwrap_or_default(),
                    template: binding.metadata.credential_template.as_ref(),
                },
                &value,
                &[],
            )
            .await?;
        Ok(tools)
    }

    // -----------------------------------------------------------------------
    // create_imap_mailbox (ADR-125 D1)
    // -----------------------------------------------------------------------

    async fn create_imap_mailbox(
        &self,
        cmd: CreateImapMailboxCommand,
    ) -> anyhow::Result<UserCredentialBinding> {
        let CreateImapMailboxCommand {
            owner_user_id,
            tenant_id,
            label,
            scope,
            settings,
            password,
        } = cmd;
        // ADR-078 SD5: a mailbox is one of its person's credentials, held to
        // their tier before anything is checked, dialled or stored.
        self.hold_new_credential(&owner_user_id, &tenant_id, &scope)
            .await?;
        settings
            .validate()
            .map_err(CredentialError::InvalidMailboxSettings)?;
        if password.is_empty() {
            return Err(CredentialError::InvalidMailboxSettings(
                "password must not be empty".into(),
            )
            .into());
        }

        // The live check, before anything is stored.
        if let Err(failure) = self.mailbox_probe.check(&settings, &password).await {
            return Err(mailbox_check_refusal(failure, &settings.address).into());
        }

        let binding_id = CredentialBindingId::new();
        let secret_path = user_credential_path(&tenant_id, &owner_user_id, &binding_id);
        let secret_data = HashMap::from([("password".to_string(), password)]);
        let now = Utc::now();
        let binding = UserCredentialBinding {
            id: binding_id,
            owner_user_id: owner_user_id.clone(),
            tenant_id: tenant_id.clone(),
            credential_type: CredentialType::Mailbox,
            provider: CredentialProvider::imap(),
            secret_path,
            scope,
            status: CredentialStatus::Active,
            metadata: CredentialMetadata {
                label: label
                    .as_deref()
                    .and_then(crate::domain::credential::checked_label)
                    .unwrap_or_else(|| settings.address.clone()),
                tags: None,
                service_url: None,
                external_account_id: Some(settings.address.clone()),
                oauth_scopes: None,
                mailbox: Some(settings),
                reach: None,
                calendar: None,
                credential_template: None,
                secret_replaced_at: None,
                app: None,
            },
            grants: Vec::new(),
            created_at: now,
            updated_at: now,
        };
        self.store_new(&binding, secret_data, None).await?;

        tracing::info!(
            binding_id = %binding_id,
            address = ?binding.metadata.external_account_id,
            "Mailbox checks passed; imap binding stored"
        );
        self.event_bus
            .publish_credential_event(CredentialEvent::CredentialCreated {
                binding_id,
                owner_user_id,
                tenant_id,
                provider: CredentialProvider::imap(),
                credential_type: CredentialType::Mailbox,
            });

        Ok(binding)
    }

    // -----------------------------------------------------------------------
    // create_caldav_calendar (ADR-138 K10)
    // -----------------------------------------------------------------------

    async fn create_caldav_calendar(
        &self,
        cmd: CreateCalDavCalendarCommand,
    ) -> anyhow::Result<UserCredentialBinding> {
        let CreateCalDavCalendarCommand {
            owner_user_id,
            tenant_id,
            label,
            scope,
            url,
            username,
            password,
        } = cmd;
        // ADR-078 SD5: a calendar account is one of its person's
        // credentials, held to their tier before anything is checked,
        // dialled or stored.
        self.hold_new_credential(&owner_user_id, &tenant_id, &scope)
            .await?;
        let url = url.trim().to_string();
        let username = username.trim().to_string();
        if username.is_empty() {
            return Err(CredentialError::InvalidCalendarSettings(
                "username must not be empty".into(),
            )
            .into());
        }
        if password.is_empty() {
            return Err(CredentialError::InvalidCalendarSettings(
                "password must not be empty".into(),
            )
            .into());
        }
        calendar_url_refusal(&url)?;

        // The live check, before anything is stored: the address rule, then
        // a PROPFIND with HTTP Basic naming a calendar home set.
        let auth = CalDavAuth::Basic {
            username: username.clone(),
            password: password.clone(),
        };
        let discovery = match self.calendar_probe.discover_account(&url, &auth).await {
            Ok(discovery) => discovery,
            Err(failure) if failure.host_not_allowed => {
                tracing::info!(
                    reason = %failure.reply,
                    "Calendar server outside the address rule; no binding stored"
                );
                return Err(CredentialError::CalendarHostNotAllowed {
                    field: "url".to_string(),
                    reason: failure.reply,
                }
                .into());
            }
            Err(failure) => return Err(calendar_check_refusal(failure, &username).into()),
        };
        let address = discovery.address.unwrap_or_else(|| username.clone());

        let binding_id = CredentialBindingId::new();
        let secret_path = user_credential_path(&tenant_id, &owner_user_id, &binding_id);
        let secret_data = HashMap::from([
            ("username".to_string(), SensitiveString::new(username)),
            ("password".to_string(), password),
        ]);
        let now = Utc::now();
        let binding = UserCredentialBinding {
            id: binding_id,
            owner_user_id: owner_user_id.clone(),
            tenant_id: tenant_id.clone(),
            credential_type: CredentialType::Calendar,
            provider: CredentialProvider::caldav(),
            secret_path,
            scope,
            status: CredentialStatus::Active,
            metadata: CredentialMetadata {
                label: label
                    .map(|l| l.trim().to_string())
                    .filter(|l| !l.is_empty())
                    .unwrap_or_else(|| address.clone()),
                tags: None,
                service_url: None,
                external_account_id: Some(address.clone()),
                oauth_scopes: None,
                mailbox: None,
                reach: None,
                calendar: Some(CalendarSettings {
                    server: url,
                    principal: discovery.principal,
                    address,
                }),
                credential_template: None,
                secret_replaced_at: None,
                app: None,
            },
            grants: Vec::new(),
            created_at: now,
            updated_at: now,
        };
        self.store_new(&binding, secret_data, None).await?;

        tracing::info!(
            binding_id = %binding_id,
            address = ?binding.metadata.external_account_id,
            "Calendar check passed; caldav binding stored"
        );
        self.event_bus
            .publish_credential_event(CredentialEvent::CredentialCreated {
                binding_id,
                owner_user_id,
                tenant_id,
                provider: CredentialProvider::caldav(),
                credential_type: CredentialType::Calendar,
            });

        Ok(binding)
    }

    // -----------------------------------------------------------------------
    // An App's connection (ADR-157, Update of 2026-12-30, R12)
    // -----------------------------------------------------------------------

    async fn store_app_connection(
        &self,
        cmd: StoreAppConnection,
    ) -> anyhow::Result<UserCredentialBinding> {
        self.store_app(cmd).await
    }

    async fn replace_app_connection(
        &self,
        owner_user_id: &str,
        tenant_id: &TenantId,
        binding_id: &CredentialBindingId,
        key: AppKey,
    ) -> anyhow::Result<Option<UserCredentialBinding>> {
        self.replace_app(owner_user_id, tenant_id, binding_id, key)
            .await
    }

    // -----------------------------------------------------------------------
    // access_token_for (ADR-125 D3)
    // -----------------------------------------------------------------------

    async fn access_token_for(
        &self,
        binding_id: &CredentialBindingId,
    ) -> anyhow::Result<SensitiveString> {
        self.access_token_read(binding_id, &AccessContext::system(CREDENTIAL_SERVICE))
            .await
    }

    // -----------------------------------------------------------------------
    // initiate_oauth_connection
    // -----------------------------------------------------------------------

    async fn initiate_oauth_connection(
        &self,
        owner_user_id: &str,
        tenant_id: &TenantId,
        provider: CredentialProvider,
        redirect_uri: String,
    ) -> anyhow::Result<OAuthInitiation> {
        self.require_may_bind(&provider, tenant_id)?;
        // Resolve the provider's configuration up front. Refuse to start the
        // flow if the provider is unconfigured — this is the fix for
        // security audit 002 §4.11 (no more `oauth.placeholder` host).
        let cfg = self
            .oauth_providers
            .get(&provider)
            .ok_or_else(|| CredentialError::ProviderNotConfigured(provider.to_string()))?;

        // §4.18: the caller-supplied `redirect_uri` MUST be an exact match
        // against one of the provider's allowlisted entries. Anything else
        // is a potential open-redirect / token-leak vector.
        if !cfg
            .redirect_uri_allowlist
            .iter()
            .any(|allowed| allowed == &redirect_uri)
        {
            return Err(CredentialError::RedirectUriNotAllowlisted.into());
        }

        // ADR-078 SD5: the person's tier caps their connections, and Free's
        // providers, before a pending binding is written.
        self.hold_to_tier(owner_user_id, tenant_id, Some(&provider))
            .await?;

        // Generate a cryptographically random state token using two UUIDs concatenated.
        let state = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );

        // PKCE: generate a random 128-char verifier (only URL-safe chars are needed).
        let code_verifier = format!(
            "{}{}{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple(),
        );

        // Compute S256 code challenge: BASE64URL(SHA256(code_verifier))
        let digest = Sha256::digest(code_verifier.as_bytes());
        let code_challenge = URL_SAFE_NO_PAD.encode(digest);

        let binding_id = CredentialBindingId::new();
        let now = Utc::now();
        // Every OAuth binding is of type `oauth2`, whatever its provider's
        // name (ADR-125, Update of 2026-10-04, clause 1).
        let credential_type = CredentialType::OAuth2;

        let binding = UserCredentialBinding {
            id: binding_id,
            owner_user_id: owner_user_id.to_string(),
            tenant_id: tenant_id.clone(),
            credential_type,
            provider: provider.clone(),
            // Placeholder path — updated to real path once the flow completes.
            secret_path: SecretPath::new("PENDING_OAUTH", "PENDING_OAUTH", "PENDING_OAUTH"),
            scope: CredentialScope::Personal,
            status: CredentialStatus::PendingOAuth,
            metadata: CredentialMetadata {
                label: format!("{} OAuth connection", provider),
                tags: None,
                service_url: None,
                external_account_id: None,
                oauth_scopes: None,
                mailbox: None,
                reach: None,
                calendar: None,
                credential_template: None,
                secret_replaced_at: None,
                app: None,
            },
            grants: Vec::new(),
            created_at: now,
            updated_at: now,
        };

        self.repo.save(&binding).await?;
        self.repo
            .save_oauth_state(&state, &binding_id, &code_verifier, &redirect_uri)
            .await?;

        // Build the authorization URL by parsing the validated provider
        // base and appending properly-encoded query parameters via
        // `Url::query_pairs_mut` — never via `format!` (security audit 002
        // §4.11: caller-supplied `redirect_uri` must be percent-encoded).
        // Read to build the redirect the client follows.
        let mut auth_url = Url::parse(cfg.authorization_url.expose()).map_err(|e| {
            anyhow!(
                "configured authorization_url for {} is unparseable: {}",
                provider,
                e
            )
        })?;
        auth_url
            .query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &cfg.client_id)
            .append_pair("state", &state)
            .append_pair("code_challenge", &code_challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("redirect_uri", &redirect_uri);
        // ADR-125 D2: the configured scopes, space-separated, and every
        // extra parameter (e.g. Google's `access_type` and `prompt`).
        {
            let mut query = auth_url.query_pairs_mut();
            if !cfg.scopes.is_empty() {
                query.append_pair("scope", &cfg.scopes.join(" "));
            }
            for (key, value) in &cfg.extra_authorization_params {
                query.append_pair(key, value);
            }
        }

        Ok(OAuthInitiation {
            authorization_url: SensitiveUrl::new(auth_url.to_string()),
            state,
        })
    }

    // -----------------------------------------------------------------------
    // complete_oauth_connection
    // -----------------------------------------------------------------------

    async fn complete_oauth_connection(
        &self,
        caller_user_id: &str,
        caller_tenant_id: &TenantId,
        state: &str,
        code: &str,
    ) -> anyhow::Result<CredentialBindingId> {
        let pending: OAuthPendingState = self
            .repo
            .find_oauth_state(state)
            .await?
            .ok_or_else(|| anyhow!("OAuth state invalid or expired"))?;

        // Reject states older than 10 minutes.
        let age = Utc::now().signed_duration_since(pending.created_at);
        if age.num_minutes() > 10 {
            self.repo.delete_oauth_state(state).await?;
            return Err(anyhow!("OAuth state invalid or expired"));
        }

        let mut binding = self
            .repo
            .find_by_id(&pending.binding_id)
            .await?
            .ok_or_else(|| anyhow!("Credential binding not found for pending OAuth state"))?;

        // ITEM-72: the state completes only the flow its own caller started.
        // The pending binding records who started it and in which tenant;
        // anyone else presenting the state (a person the authorization URL
        // was sent to, RFC 9700 §4.7) is refused before the code is
        // exchanged, so their token is never stored in the owner's binding.
        // The state is deleted so it cannot be replayed.
        if binding.owner_user_id != caller_user_id || &binding.tenant_id != caller_tenant_id {
            self.repo.delete_oauth_state(state).await?;
            return Err(CredentialError::OAuthStateNotOwned.into());
        }

        // §4.18 (defence in depth): re-validate the persisted redirect_uri
        // against the current allowlist. If the operator has tightened the
        // allowlist since the flow started, reject the callback rather than
        // proceeding with a now-disallowed URI.
        if let Some(cfg) = self.oauth_providers.get(&binding.provider) {
            if !cfg
                .redirect_uri_allowlist
                .iter()
                .any(|allowed| allowed == &pending.redirect_uri)
            {
                self.repo.delete_oauth_state(state).await?;
                return Err(CredentialError::RedirectUriNotAllowlisted.into());
            }
        }

        // ADR-078 SD5 (ITEM-103): the person's tier is held again at
        // completion, before the code is exchanged. A connection is counted
        // once it is completed, so flows started together would otherwise
        // all complete past the cap. A refusal exchanges and stores nothing,
        // deletes the state, and leaves the binding pending, holding no
        // connection.
        if binding.credential_type == CredentialType::OAuth2 {
            if let Err(refusal) = self
                .hold_to_tier(
                    &binding.owner_user_id,
                    &binding.tenant_id,
                    Some(&binding.provider),
                )
                .await
            {
                self.repo.delete_oauth_state(state).await?;
                return Err(refusal);
            }
        }

        // RFC 6749 §4.1.3 + RFC 7636: exchange the authorization code + PKCE
        // verifier for an access token at the provider's token endpoint. A
        // single attempt only — authorization codes are single-use, so retries
        // are unsafe.
        let token_response = self
            .exchange_authorization_code(&binding.provider, code, &pending)
            .await?;

        let secret_path =
            user_credential_path(&binding.tenant_id, &binding.owner_user_id, &binding.id);

        // A `mailbox` binding in its OAuth form, pending since before ADR-125's
        // Update of 2026-10-04, records its address and the scopes granted
        // (ADR-125 D1); without the address it cannot be used, so the
        // callback fails before anything is stored. Any other OAuth binding
        // records the scopes granted (its scopes are its registry entry's,
        // the Update's clause 1) and, where the token response carries an
        // id_token naming an email, that account; no provider is named.
        if binding.credential_type != CredentialType::Mailbox {
            binding.metadata.oauth_scopes = Some(match &token_response.scope {
                Some(scope) => scope.split_whitespace().map(str::to_string).collect(),
                None => self
                    .oauth_providers
                    .get(&binding.provider)
                    .map(|c| c.scopes.clone())
                    .unwrap_or_default(),
            });
            if let Some(address) = token_response
                .id_token
                .as_ref()
                .and_then(|t| email_from_id_token(t).ok())
            {
                binding.metadata.external_account_id = Some(address);
            }

            // ADR-125's Update of 2026-10-07 clause 10, 8a: a binding granted
            // Google's mail scope is a mailbox. Its address is the id_token's
            // email, else the userinfo's; it takes Google's settings and its
            // address as label; and IMAP and SMTP must accept its token by
            // XOAUTH2 before anything is stored. A refusal stores nothing and
            // leaves the binding pending.
            let granted = binding.metadata.oauth_scopes.clone().unwrap_or_default();
            if grants_mail_scope(&granted) {
                let address = match binding.metadata.external_account_id.clone() {
                    Some(address) => address,
                    None => match self.userinfo_email(&token_response.access_token).await {
                        Ok(address) => address,
                        Err(e) => {
                            self.repo.delete_oauth_state(state).await?;
                            return Err(CredentialError::InvalidResponse(format!(
                                "the mailbox's address could not be read: the token response names no email and the provider's userinfo did not either ({e})"
                            ))
                            .into());
                        }
                    },
                };
                let settings =
                    oauth_mailbox_settings(&granted, &address).expect("the mail scope was granted");
                if let Err(failure) = self
                    .mailbox_probe
                    .check_xoauth2(&settings, &token_response.access_token)
                    .await
                {
                    self.repo.delete_oauth_state(state).await?;
                    return Err(mailbox_check_refusal(failure, &address).into());
                }
                binding.metadata.label = address.clone();
                binding.metadata.external_account_id = Some(address);
                binding.metadata.mailbox = Some(settings);
            }

            // AEGIS ADR-138 K4 and K5: a binding granted the calendar scope
            // is a calendar account. Its address is the id_token's email,
            // else the userinfo's; it takes the CalDAV settings of that
            // scope and its address as label; and its principal must answer
            // a PROPFIND with its token, naming a calendar home set, before
            // anything is stored. A refusal stores nothing and leaves the
            // binding pending.
            if grants_calendar_scope(&granted) {
                let address = match binding.metadata.external_account_id.clone() {
                    Some(address) => address,
                    None => match self.userinfo_email(&token_response.access_token).await {
                        Ok(address) => address,
                        Err(e) => {
                            self.repo.delete_oauth_state(state).await?;
                            return Err(CredentialError::InvalidResponse(format!(
                                "the calendar account's address could not be read: the token response names no email and the provider's userinfo did not either ({e})"
                            ))
                            .into());
                        }
                    },
                };
                let settings = oauth_calendar_settings(&granted, &address)
                    .expect("the calendar scope was granted");
                let auth = CalDavAuth::Bearer(token_response.access_token.clone());
                if let Err(failure) = self.calendar_probe.check(&settings, &auth).await {
                    self.repo.delete_oauth_state(state).await?;
                    return Err(calendar_check_refusal(failure, &address).into());
                }
                binding.metadata.label = address.clone();
                binding.metadata.external_account_id = Some(address);
                binding.metadata.calendar = Some(settings);
            }
        }
        if binding.credential_type == CredentialType::Mailbox {
            let id_token = token_response.id_token.as_ref().ok_or_else(|| {
                CredentialError::InvalidResponse(
                    "the token response carries no id_token; request the openid and email scopes"
                        .to_string(),
                )
            })?;
            let address = email_from_id_token(id_token)?;
            // RFC 6749 §5.1: an absent `scope` means the scopes requested.
            let granted: Vec<String> = match &token_response.scope {
                Some(scope) => scope.split_whitespace().map(str::to_string).collect(),
                None => self
                    .oauth_providers
                    .get(&binding.provider)
                    .map(|c| c.scopes.clone())
                    .unwrap_or_default(),
            };
            binding.metadata.label = address.clone();
            binding.metadata.external_account_id = Some(address);
            binding.metadata.oauth_scopes = Some(granted);
        }

        // AEGIS ADR-132 (7a) S2: a remote server's token is grounded before
        // it is stored, as a stored or rotated token is. The binding records
        // what it reaches and is labelled by the account; a grounding that
        // gives no reach stores nothing and leaves the binding pending.
        if self.has_grounding_tool(&binding.provider) {
            let reach = match self
                .ground_reach(
                    ReachStage::Connect,
                    &binding.tenant_id,
                    &binding.owner_user_id,
                    &binding.provider,
                    &token_response.access_token,
                )
                .await
            {
                Ok(reach) => reach,
                Err(e) => {
                    self.repo.delete_oauth_state(state).await?;
                    return Err(e);
                }
            };
            if let Some(login) = reach.as_ref().and_then(|r| r.login.clone()) {
                binding.metadata.label = login;
            }
            binding.metadata.reach = reach;
        }

        // Persist the tokens returned by the provider. Compute an absolute
        // `expires_at` so the refresh path doesn't need clock math on read.
        let mut secret_data = HashMap::new();
        secret_data.insert("access_token".to_string(), token_response.access_token);
        if let Some(refresh_token) = token_response.refresh_token {
            secret_data.insert("refresh_token".to_string(), refresh_token);
        }
        if let Some(expires_in) = token_response.expires_in {
            let expires_at = Utc::now() + crate::domain::time_span::delta(expires_in);
            secret_data.insert(
                "expires_at".to_string(),
                SensitiveString::new(expires_at.to_rfc3339()),
            );
        }
        if let Some(scope) = token_response.scope {
            secret_data.insert("scope".to_string(), SensitiveString::new(scope));
        }

        // As for any new credential (`store_new`), the tokens' delete is owed
        // until the row names them. Only one completion of a pending binding
        // gets past here.
        if !self
            .repo
            .prepare_connection(&binding, &secret_path, unused_secret_due())
            .await?
        {
            return Err(CredentialError::ChangedMeanwhile.into());
        }
        let written = self
            .secrets
            .write_secret(
                &secret_path.effective_mount(),
                secret_path.path(),
                secret_data,
                &AccessContext::system(CREDENTIAL_SERVICE),
            )
            .await;

        let as_read = binding.updated_at;
        binding.secret_path = secret_path;
        binding.status = CredentialStatus::Active;
        binding.updated_at = Utc::now();

        let connected = match written {
            Ok(_) => self.repo.connect(&binding, as_read).await,
            Err(e) => Err(e.into()),
        };
        let refused = match connected {
            Ok(MoveAnswer::Moved) => None,
            Ok(MoveAnswer::Changed | MoveAnswer::RightEnded) => {
                Some(CredentialError::ChangedMeanwhile.into())
            }
            Err(e) => Some(e),
        };
        if let Some(refused) = refused {
            self.give_up_secret(&binding.id, &binding.secret_path).await;
            return Err(refused);
        }
        self.repo.delete_oauth_state(state).await?;

        self.event_bus
            .publish_credential_event(CredentialEvent::CredentialCreated {
                binding_id: binding.id,
                owner_user_id: binding.owner_user_id.clone(),
                tenant_id: binding.tenant_id.clone(),
                provider: binding.provider.clone(),
                credential_type: binding.credential_type.clone(),
            });

        Ok(binding.id)
    }

    // -----------------------------------------------------------------------
    // rotate_credential
    // -----------------------------------------------------------------------

    async fn rotate_credential(
        &self,
        actor: &CredentialActor,
        binding_id: &CredentialBindingId,
        new_value: SensitiveString,
    ) -> anyhow::Result<()> {
        let mut binding = self
            .load_for(actor, binding_id, BindingAccess::Manage)
            .await?;
        if binding.credential_type == CredentialType::App {
            return Err(CredentialError::AppConnectionOnly.into());
        }

        self.may_change_shared(actor, &binding).await?;

        // An own MCP server's new token, or new secret JSON, lists the
        // server's tools before it is written, by the same rule as a store
        // (ADR-137 R7, ADR-158 R15); the stored value is kept on a refusal.
        if self.is_own_server(&binding) {
            let (prepared, tools) = self
                .check_own_credential(
                    crate::domain::own_mcp::OwnMcpStage::Replace,
                    OwnServerSettings {
                        name: &crate::domain::own_mcp::binding_own_name(&binding),
                        family: binding.provider.as_str(),
                        label: &binding.metadata.label,
                        url: binding.metadata.service_url.as_deref().unwrap_or_default(),
                        template: binding.metadata.credential_template.as_ref(),
                    },
                    &new_value,
                    &[],
                )
                .await?;
            // Listing the tools took as long as the server did; the right may
            // have ended meanwhile.
            self.may_change_shared(actor, &binding).await?;
            let reach = Self::server_reach(prepared.host, tools.len() as u32);
            // Stored before the secret is, and always later than the last
            // one: a yes to the server's read tools ends with the secret it
            // was given for (AEGIS DEC-137 c10).
            let as_read = binding.updated_at;
            let now = Utc::now();
            binding.metadata.secret_replaced_at =
                Some(binding.metadata.secret_replaced_at.map_or(now, |last| {
                    now.max(last + chrono::Duration::milliseconds(1))
                }));
            binding.updated_at = now;
            self.save_change(&binding, as_read).await?;
            let mut secret_data = HashMap::new();
            secret_data.insert("value".to_string(), new_value);
            self.secrets
                .write_secret(
                    &binding.secret_path.effective_mount(),
                    binding.secret_path.path(),
                    secret_data,
                    &AccessContext::system("aegis-credential-service"),
                )
                .await?;
            let as_read = binding.updated_at;
            binding.metadata.reach = Some(reach);
            binding.updated_at = Utc::now();
            self.save_replaced(&binding, as_read).await?;
            self.event_bus
                .publish_credential_event(CredentialEvent::CredentialRotated {
                    binding_id: *binding_id,
                    tenant_id: binding.tenant_id,
                });
            return Ok(());
        }

        // A rotated remote server's token is grounded before its secret is
        // written, by the same rule as a store (ADR-132 (7a) S2; B4).
        let reach = self
            .ground_reach(
                ReachStage::Store,
                &binding.tenant_id,
                &binding.owner_user_id,
                &binding.provider,
                &new_value,
            )
            .await?;
        // Asked again: grounding the token took as long as the server did.
        self.may_change_shared(actor, &binding).await?;

        let mut secret_data = HashMap::new();
        secret_data.insert("value".to_string(), new_value);
        self.secrets
            .write_secret(
                &binding.secret_path.effective_mount(),
                binding.secret_path.path(),
                secret_data,
                &AccessContext::system("aegis-credential-service"),
            )
            .await?;
        if reach.is_some() {
            let as_read = binding.updated_at;
            binding.metadata.reach = reach;
            binding.updated_at = Utc::now();
            self.save_replaced(&binding, as_read).await?;
        }

        self.event_bus
            .publish_credential_event(CredentialEvent::CredentialRotated {
                binding_id: *binding_id,
                tenant_id: binding.tenant_id,
            });

        Ok(())
    }

    // -----------------------------------------------------------------------
    // add_grant
    // -----------------------------------------------------------------------

    async fn add_grant(
        &self,
        actor: &CredentialActor,
        binding_id: &CredentialBindingId,
        target: GrantTarget,
        granted_by: String,
    ) -> anyhow::Result<CredentialGrantId> {
        let mut binding = self
            .load_for(actor, binding_id, BindingAccess::Manage)
            .await?;
        if binding.credential_type == CredentialType::App {
            return Err(CredentialError::AppConnectionOnly.into());
        }

        self.may_change_shared(actor, &binding).await?;

        if let CredentialScope::Team { team_id } = &binding.scope {
            // Shared with a team: the team's tier, whoever stored it.
            if self.tier_of_shared(*team_id).await? == Some(ZaruTier::Free) {
                tier_refusal(
                    "a Free team grants its shared credentials to no agent or workflow; upgrade the team to grant one"
                        .to_string(),
                )?;
            }
        } else if self.is_free_person(&binding.tenant_id).await? {
            tier_refusal(
                "the Free plan uses your credentials for you and grants them to no agent or workflow; upgrade to grant one"
                    .to_string(),
            )?;
        }

        let as_read = binding.updated_at;
        let grant_id = binding.add_grant(target.clone(), granted_by.clone());
        self.save_change(&binding, as_read).await?;

        self.event_bus
            .publish_credential_event(CredentialEvent::CredentialGranted {
                binding_id: *binding_id,
                grant_id,
                target,
                granted_by,
            });

        Ok(grant_id)
    }

    // -----------------------------------------------------------------------
    // revoke_grant
    // -----------------------------------------------------------------------

    async fn revoke_grant(
        &self,
        actor: &CredentialActor,
        binding_id: &CredentialBindingId,
        grant_id: &CredentialGrantId,
    ) -> anyhow::Result<()> {
        let mut binding = self
            .load_for(actor, binding_id, BindingAccess::Manage)
            .await?;

        self.may_change_shared(actor, &binding).await?;

        let as_read = binding.updated_at;
        if !binding.revoke_grant(grant_id) {
            return Err(anyhow!("Grant not found: {}", grant_id));
        }

        self.save_change(&binding, as_read).await?;

        self.event_bus
            .publish_credential_event(CredentialEvent::CredentialGrantRevoked {
                binding_id: *binding_id,
                grant_id: *grant_id,
            });

        Ok(())
    }

    // -----------------------------------------------------------------------
    // revoke_binding
    // -----------------------------------------------------------------------

    async fn relabel_binding(
        &self,
        actor: &CredentialActor,
        binding_id: &CredentialBindingId,
        label: &str,
    ) -> anyhow::Result<UserCredentialBinding> {
        let label =
            crate::domain::credential::checked_label(label).ok_or(CredentialError::LabelRefused)?;
        let mut binding = self
            .load_for(actor, binding_id, BindingAccess::Manage)
            .await?;
        self.may_change_shared(actor, &binding).await?;
        let as_read = binding.updated_at;
        binding.metadata.label = label;
        binding.updated_at = Utc::now();
        self.save_change(&binding, as_read).await?;
        Ok(binding)
    }

    async fn named_by(
        &self,
        actor: &CredentialActor,
        binding_id: &CredentialBindingId,
    ) -> anyhow::Result<NamedBy> {
        let binding = self.own_in_a_team(actor, binding_id).await?;
        self.repo.named_by(&binding).await
    }

    async fn move_to_own_workspace(
        &self,
        actor: &CredentialActor,
        binding_id: &CredentialBindingId,
        told: &[uuid::Uuid],
    ) -> anyhow::Result<MovedToOwn> {
        let from = self.own_in_a_team(actor, binding_id).await?;
        let owner = &from.owner_user_id;
        let own = tenant_of_scope(&from.scope, owner, &from.tenant_id)?;
        // What a new connection there is held to.
        self.require_may_bind(&from.provider, &own)?;
        let connection_to =
            (from.credential_type == CredentialType::OAuth2).then_some(&from.provider);
        self.hold_to_tier(owner, &own, connection_to).await?;
        let name = if self.is_own_server(&from) {
            let wanted = self.own_server_name(
                &crate::domain::own_mcp::binding_own_name(&from),
                &from.scope,
                owner,
                &own,
                Some(from.id),
            );
            self.own_family_for(&wanted).await?;
            Some(wanted)
        } else {
            None
        };
        let named = self.repo.named_by(&from).await?;
        if named.holds_more_than(told) {
            return Err(CredentialError::NamedByMore(named).into());
        }

        let mut moved = from.clone();
        moved.tenant_id = own;
        moved.updated_at = later_than(from.updated_at);
        let right = MoveRight { name, ..NO_TEAMS };
        let binding = self
            .move_to_tenant(&from, moved, &right)
            .await?
            .ok_or(CredentialError::ChangedMeanwhile)?;
        Ok(MovedToOwn {
            binding,
            moved_from: from.tenant_id,
        })
    }

    async fn revoke_binding(
        &self,
        actor: &CredentialActor,
        binding_id: &CredentialBindingId,
    ) -> anyhow::Result<()> {
        let mut binding = self
            .load_for(actor, binding_id, BindingAccess::Manage)
            .await?;

        let tenant_id = binding.tenant_id.clone();

        let as_read = binding.updated_at;
        binding.revoke();
        // A change made meanwhile does not keep the binding: the delete below
        // takes the row whatever it holds, while it is still the actor's.
        if self.repo.update(&binding, as_read, &NO_TEAMS).await? != MoveAnswer::Moved {
            self.load_for(actor, binding_id, BindingAccess::Manage)
                .await?;
        }

        // Deleting the binding owes its secret's delete in the same
        // transaction (ADR-164, Update of 2026-12-10); a drain on any node
        // does it until the vault confirms. The delete here is only the
        // fast path: whatever it does not finish, the drain does.
        self.repo.delete(binding_id).await?;
        let _ = self
            .secrets
            .delete_secret(
                &binding.secret_path.effective_mount(),
                binding.secret_path.path(),
                &AccessContext::system("aegis-credential-service"),
            )
            .await;

        self.event_bus
            .publish_credential_event(CredentialEvent::CredentialRevoked {
                binding_id: *binding_id,
                tenant_id,
            });

        Ok(())
    }

    // -----------------------------------------------------------------------
    // list_bindings
    // -----------------------------------------------------------------------

    fn oauth_providers(&self) -> Vec<OAuthProviderListing> {
        oauth_provider_listing(&self.oauth_providers)
    }

    async fn list_bindings(
        &self,
        tenant_id: &TenantId,
        owner_user_id: &str,
    ) -> anyhow::Result<Vec<UserCredentialBinding>> {
        let mut bindings = self.repo.find_by_owner(tenant_id, owner_user_id).await?;
        let actor = CredentialActor::User {
            user_id: owner_user_id.to_string(),
            tenant_id: tenant_id.clone(),
        };
        for binding in self.repo.find_by_tenant(tenant_id).await? {
            if bindings.iter().any(|have| have.id == binding.id) {
                continue;
            }
            if self
                .may_access(&actor, &binding, BindingAccess::Read)
                .await?
            {
                bindings.push(binding);
            }
        }
        Ok(bindings)
    }

    // -----------------------------------------------------------------------
    // get_binding
    // -----------------------------------------------------------------------

    async fn get_binding(
        &self,
        actor: &CredentialActor,
        binding_id: &CredentialBindingId,
    ) -> anyhow::Result<Option<UserCredentialBinding>> {
        let Some(binding) = self.repo.find_by_id(binding_id).await? else {
            return Ok(None);
        };
        if self
            .may_access(actor, &binding, BindingAccess::Read)
            .await?
        {
            Ok(Some(binding))
        } else {
            Ok(None)
        }
    }

    // -----------------------------------------------------------------------
    // introspect_binding (ADR-132 (7a) S2)
    // -----------------------------------------------------------------------

    async fn owner_key_value(
        &self,
        owner_user_id: &str,
        tenant_id: &TenantId,
        binding_id: &CredentialBindingId,
    ) -> anyhow::Result<OwnerKeyValue> {
        let Some(binding) = self.repo.find_by_id(binding_id).await? else {
            return Ok(OwnerKeyValue::NotFound);
        };
        // Only the owner, in the owner's own tenant: a team member, an
        // operator and another person are answered as for no binding.
        if binding.owner_user_id != owner_user_id || &binding.tenant_id != tenant_id {
            return Ok(OwnerKeyValue::NotFound);
        }
        if !owner_may_read_value(&binding) {
            return Ok(OwnerKeyValue::NotReadable(Box::new(binding)));
        }
        let mut stored = self
            .secrets
            .read_secret(
                &binding.secret_path.effective_mount(),
                binding.secret_path.path(),
                &AccessContext::system(owner_user_id),
            )
            .await?;
        let value = stored
            .remove("value")
            .ok_or_else(|| anyhow!("credential binding {} holds no value field", binding.id))?;
        Ok(OwnerKeyValue::Value {
            binding: Box::new(binding),
            value,
        })
    }

    async fn introspect_binding(
        &self,
        actor: &CredentialActor,
        binding_id: &CredentialBindingId,
    ) -> anyhow::Result<UserCredentialBinding> {
        let mut binding = self
            .load_for(actor, binding_id, BindingAccess::Manage)
            .await?;
        if !self.is_remote_server(&binding.provider) {
            if binding.credential_type == CredentialType::Secret
                && binding.metadata.service_url.is_some()
            {
                return self.introspect_own_server(actor, binding).await;
            }
            return Err(CredentialError::NotARemoteServerBinding {
                binding_id: binding_id.to_string(),
                provider: binding.provider.to_string(),
            }
            .into());
        }
        // A server with no grounding tool is never called: the binding is
        // answered as it is (AEGIS ADR-136 G14c).
        if !self.has_grounding_tool(&binding.provider) {
            return Ok(binding);
        }
        if binding.status != CredentialStatus::Active {
            return Err(CredentialError::BindingNotActive {
                binding_id: binding_id.to_string(),
                status: format!("{:?}", binding.status).to_lowercase(),
            }
            .into());
        }
        let token = if binding.credential_type == CredentialType::OAuth2 {
            let token = self.access_token_for(binding_id).await?;
            // A refreshed token changed the row.
            binding = self
                .load_for(actor, binding_id, BindingAccess::Manage)
                .await?;
            token
        } else {
            let stored = self
                .secrets
                .read_secret(
                    &binding.secret_path.effective_mount(),
                    binding.secret_path.path(),
                    &AccessContext::system("aegis-credential-service"),
                )
                .await?;
            stored
                .get("token")
                .or_else(|| stored.get("value"))
                .cloned()
                .ok_or_else(|| {
                    anyhow!(
                        "credential binding {} holds no token or value field",
                        binding.id
                    )
                })?
        };
        let reach = self
            .ground_reach(
                ReachStage::Introspect,
                &binding.tenant_id,
                &binding.owner_user_id,
                &binding.provider,
                &token,
            )
            .await?;
        binding.metadata.reach = reach;
        // No change of the binding, so `updated_at` stays.
        self.save_change(&binding, binding.updated_at).await?;
        Ok(binding)
    }
}

#[cfg(test)]
mod debug_tests {
    use super::*;

    #[test]
    fn oauth_provider_config_debug_does_not_print_a_credential_in_its_urls() {
        let cfg = OAuthProviderConfig {
            authorization_url: "https://user:Mk7-authorization-url-marker@idp.example/authorize"
                .into(),
            token_url: "https://user:Mk7-oauth-token-url-marker@idp.example/token".into(),
            client_id: "client".to_string(),
            client_secret: Some(SensitiveString::new("Mk7-oauth-client-secret-marker")),
            redirect_uri_allowlist: vec!["https://app.example/cb".to_string()],
            scopes: Vec::new(),
            extra_authorization_params: BTreeMap::new(),
            display_name: None,
        };
        let printed = format!("{cfg:?}");
        for marker in [
            "Mk7-authorization-url-marker",
            "Mk7-oauth-token-url-marker",
            "Mk7-oauth-client-secret-marker",
        ] {
            assert!(
                !printed.contains(marker),
                "OAuthProviderConfig's Debug printed a credential: {printed}"
            );
        }
        assert!(
            printed.contains("idp.example"),
            "Debug lost the host: {printed}"
        );
    }

    #[test]
    fn oauth_token_response_debug_does_not_print_the_tokens() {
        let response: OAuthTokenResponse = serde_json::from_str(
            r#"{"access_token":"Mk7-oauth-access-token-marker","token_type":"bearer","expires_in":3600,"refresh_token":"Mk7-oauth-refresh-token-marker","scope":"repo"}"#,
        )
        .unwrap();
        let printed = format!("{response:?}");
        for marker in [
            "Mk7-oauth-access-token-marker",
            "Mk7-oauth-refresh-token-marker",
        ] {
            assert!(
                !printed.contains(marker),
                "OAuthTokenResponse's Debug printed a token: {printed}"
            );
        }
        assert!(printed.contains("repo"), "Debug lost the scope: {printed}");
    }

    #[test]
    fn oauth_initiation_debug_does_not_print_a_credential_in_the_url() {
        let initiation = OAuthInitiation {
            authorization_url: "https://user:Mk7-initiation-url-marker@idp.example/authorize?x=1"
                .into(),
            state: "state-1".to_string(),
        };
        let printed = format!("{initiation:?}");
        assert!(
            !printed.contains("Mk7-initiation-url-marker"),
            "OAuthInitiation's Debug printed a credential: {printed}"
        );
    }

    #[test]
    fn insecure_token_url_error_does_not_print_the_url_credential() {
        let err =
            ensure_secure_token_url("http://user:Mk7-insecure-token-url-marker@evil.example/token")
                .expect_err("an http token URL off localhost is refused");
        let printed = format!("{err} {err:?}");
        assert!(
            !printed.contains("Mk7-insecure-token-url-marker"),
            "the insecure token URL error printed the URL's credential: {printed}"
        );
        assert!(
            printed.contains("evil.example"),
            "the error lost the host it refused: {printed}"
        );
    }
}

#[cfg(test)]
mod context_name_tests {
    use super::*;

    /// AEGIS ADR-132 Update (13) S11c: a label with surrounding space
    /// removed; two labels equal, or equal ignoring case, each followed by
    /// its first eight hex digits; an empty label the digits alone.
    #[test]
    fn context_names_tell_equal_labels_and_an_empty_label_apart() {
        let id = |s: &str| CredentialBindingId(uuid::Uuid::parse_str(s).unwrap());
        let a = id("aaaaaaaa-0000-4000-8000-000000000001");
        let b = id("bbbbbbbb-0000-4000-8000-000000000002");
        let c = id("cccccccc-0000-4000-8000-000000000003");
        let d = id("dddddddd-0000-4000-8000-000000000004");
        let e = id("eeeeeeee-0000-4000-8000-000000000005");
        let f = id("ffffffff-0000-4000-8000-000000000006");
        let names = context_names(&[
            (a, " Play2 "),
            (b, "Play2"),
            (c, "Work notes"),
            (d, "work NOTES"),
            (e, "   "),
            (f, "Solo"),
        ]);
        assert_eq!(
            names,
            vec![
                "Play2 (aaaaaaaa)",
                "Play2 (bbbbbbbb)",
                "Work notes (cccccccc)",
                "work NOTES (dddddddd)",
                "eeeeeeee",
                "Solo",
            ]
        );
    }
}

#[cfg(test)]
mod execution_token_tests {
    use super::*;
    use crate::domain::credential::{CredentialGrant, GrantTarget, OAuthPendingState};
    use crate::domain::secrets::{DomainDynamicSecret, SecretStore, SecretsError};
    use std::time::Duration;

    /// No binding: an execution token is kept in the secret store alone.
    struct NoBindings;

    #[async_trait]
    impl CredentialBindingRepository for NoBindings {
        async fn save(&self, _: &UserCredentialBinding) -> anyhow::Result<()> {
            Ok(())
        }
        async fn find_by_id(
            &self,
            _: &CredentialBindingId,
        ) -> anyhow::Result<Option<UserCredentialBinding>> {
            Ok(None)
        }
        async fn find_by_owner(
            &self,
            _: &TenantId,
            _: &str,
        ) -> anyhow::Result<Vec<UserCredentialBinding>> {
            Ok(Vec::new())
        }
        async fn find_active_grants_for_target(
            &self,
            _: &TenantId,
            _: &str,
            _: &CredentialProvider,
            _: &GrantTarget,
        ) -> anyhow::Result<Vec<CredentialGrant>> {
            Ok(Vec::new())
        }
        async fn delete(&self, _: &CredentialBindingId) -> anyhow::Result<()> {
            Ok(())
        }
        async fn save_oauth_state(
            &self,
            _: &str,
            _: &CredentialBindingId,
            _: &str,
            _: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn find_oauth_state(&self, _: &str) -> anyhow::Result<Option<OAuthPendingState>> {
            Ok(None)
        }
        async fn delete_oauth_state(&self, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn delete_expired_oauth_states(
            &self,
            _: chrono::DateTime<Utc>,
        ) -> anyhow::Result<u64> {
            Ok(0)
        }
    }

    /// A KV store that keeps, reads and deletes by `engine/path`.
    #[derive(Default)]
    struct Kv(std::sync::Mutex<HashMap<String, HashMap<String, SensitiveString>>>);

    #[async_trait]
    impl SecretStore for Kv {
        async fn read(
            &self,
            engine: &str,
            path: &str,
        ) -> Result<HashMap<String, SensitiveString>, SecretsError> {
            let key = format!("{engine}/{path}");
            self.0
                .lock()
                .unwrap()
                .get(&key)
                .cloned()
                .ok_or(SecretsError::SecretNotFound { path: key })
        }
        async fn write(
            &self,
            engine: &str,
            path: &str,
            secret: HashMap<String, SensitiveString>,
        ) -> Result<(), SecretsError> {
            self.0
                .lock()
                .unwrap()
                .insert(format!("{engine}/{path}"), secret);
            Ok(())
        }
        async fn delete(&self, engine: &str, path: &str) -> Result<(), SecretsError> {
            self.0.lock().unwrap().remove(&format!("{engine}/{path}"));
            Ok(())
        }
        async fn generate_dynamic(
            &self,
            _: &str,
            _: &str,
        ) -> Result<DomainDynamicSecret, SecretsError> {
            Err(SecretsError::DynamicSecretError("not kept".into()))
        }
        async fn renew_lease(&self, _: &str, _: Duration) -> Result<Duration, SecretsError> {
            Err(SecretsError::DynamicSecretError("not kept".into()))
        }
        async fn revoke_lease(&self, _: &str) -> Result<(), SecretsError> {
            Ok(())
        }
        async fn transit_sign(&self, _: &str, _: &[u8]) -> Result<String, SecretsError> {
            Err(SecretsError::TransitError("not kept".into()))
        }
        async fn transit_verify(&self, _: &str, _: &[u8], _: &str) -> Result<bool, SecretsError> {
            Err(SecretsError::TransitError("not kept".into()))
        }
        async fn transit_encrypt(&self, _: &str, _: &[u8]) -> Result<String, SecretsError> {
            Err(SecretsError::TransitError("not kept".into()))
        }
        async fn transit_decrypt(&self, _: &str, _: &str) -> Result<Vec<u8>, SecretsError> {
            Err(SecretsError::TransitError("not kept".into()))
        }
    }

    /// AEGIS ADR-147 Update `execution-token-2026-10-17` X3, X4: the child's
    /// secret is kept in the secret store under its person's path keyed by
    /// the execution id, read back for that execution and person only, and
    /// gone once deleted.
    #[tokio::test]
    async fn execution_token_is_kept_by_execution_id_read_back_and_deleted() {
        let kv = Arc::new(Kv::default());
        let event_bus = Arc::new(EventBus::new(16));
        let mut events = event_bus.subscribe();
        let secrets = Arc::new(SecretsManager::from_store(kv.clone(), event_bus.clone()));
        let service = StandardCredentialManagementService::new(
            Arc::new(NoBindings),
            secrets,
            event_bus,
            Arc::new(OAuthProviderRegistry::new()),
        );
        let tenant = TenantId::consumer();
        let run = uuid::Uuid::new_v4();
        let token = ExecutionToken {
            token_id: "7d1e0c4a-0000-4000-8000-00000000000a".to_string(),
            secret: SensitiveString::new("child-secret-of-the-run"),
            user_id: "5a5a5a5a-0000-4000-8000-00000000000b".to_string(),
        };
        service
            .store_execution_token(&tenant, "the-person", run, &token)
            .await
            .expect("the child's secret is kept");
        let keys: Vec<String> = kv.0.lock().unwrap().keys().cloned().collect();
        let path = execution_token_path(&tenant, "the-person", run);
        assert_eq!(
            path.path(),
            format!("users/{}/the-person/executions/{run}", tenant.as_str()),
            "the child's secret is not kept keyed by the execution id"
        );
        assert_eq!(
            keys,
            vec![format!("{}/{}", path.effective_mount(), path.path())],
            "the child's secret is not kept at its path"
        );
        let kept = service
            .execution_token(&tenant, "the-person", run)
            .await
            .unwrap()
            .expect("the run's child is read back");
        assert_eq!(kept.secret.expose(), "child-secret-of-the-run");
        assert_eq!(kept.token_id, token.token_id);
        assert_eq!(kept.user_id, token.user_id);
        // The secret store's own events name the path, never the secret.
        let mut seen = 0;
        while let Ok(event) = events.try_recv() {
            seen += 1;
            assert!(
                !format!("{event:?}").contains("child-secret-of-the-run"),
                "an event carries the child's secret: {event:?}"
            );
        }
        assert!(seen > 0, "the secret store published no event");
        assert!(service
            .execution_token(&tenant, "another-person", run)
            .await
            .unwrap()
            .is_none());
        assert!(service
            .execution_token(&tenant, "the-person", uuid::Uuid::new_v4())
            .await
            .unwrap()
            .is_none());
        service
            .delete_execution_token(&tenant, "the-person", run)
            .await
            .unwrap();
        assert!(
            kv.0.lock().unwrap().is_empty(),
            "the child's secret was not deleted"
        );
        assert!(service
            .execution_token(&tenant, "the-person", run)
            .await
            .unwrap()
            .is_none());
        // Deleting a child already gone is no failure.
        service
            .delete_execution_token(&tenant, "the-person", run)
            .await
            .unwrap();
    }
}

#[cfg(test)]
mod tier_limit_tests {
    //! ADR-078 SD5 (DEC-78 clause 5, aegis-architecture ITEM-103): a
    //! person's credentials and OAuth connections are held to their tier
    //! when one is created. Free holds 3 credentials and 1 connection, to
    //! GitHub or Google; Pro 25 and 5.
    use super::*;
    use crate::application::person_tier::{PersonTierError, PersonTiers};
    use crate::domain::credential::{
        CredentialGrant, GrantTarget, MailSecurity, OAuthPendingState,
    };
    use crate::domain::iam::ZaruTier;
    use crate::domain::own_mcp::OwnMcpRefusal;
    use crate::domain::repository::RepositoryError;
    use crate::domain::secrets::{DomainDynamicSecret, SecretStore, SecretsError};
    use crate::domain::team::{Membership, MembershipRole};
    use std::sync::Mutex;
    use std::time::Duration;

    const PERSON: &str = "5a5a5a5a-0000-4000-8000-00000000000c";
    const REDIRECT: &str = "https://myzaru.example.test/oauth/callback";

    /// Every person is of this tier.
    struct Tier(ZaruTier);

    #[async_trait]
    impl PersonTiers for Tier {
        async fn tier_of(&self, _: &str) -> Result<ZaruTier, PersonTierError> {
            Ok(self.0.clone())
        }
        /// Every team is a Business team, whatever its members' tier.
        async fn tier_of_team(&self, _: uuid::Uuid) -> Result<Option<ZaruTier>, PersonTierError> {
            Ok(Some(ZaruTier::Business))
        }
    }

    /// `PERSON` is an admin of the team `TEAM` and of no other.
    const TEAM: uuid::Uuid = uuid::Uuid::from_u128(0x7ea3);

    struct Members;

    #[async_trait]
    impl MembershipRepository for Members {
        async fn save(&self, _: &Membership) -> Result<(), RepositoryError> {
            Ok(())
        }
        async fn find_by_team(&self, team: &TeamId) -> Result<Vec<Membership>, RepositoryError> {
            Ok(if team.0 == TEAM {
                vec![Membership::new_active(
                    *team,
                    PERSON.to_string(),
                    MembershipRole::Admin,
                )]
            } else {
                Vec::new()
            })
        }
        async fn find_by_user(&self, _: &str) -> Result<Vec<Membership>, RepositoryError> {
            Ok(Vec::new())
        }
        async fn find_active_for_user(&self, _: &str) -> Result<Vec<Membership>, RepositoryError> {
            Ok(Vec::new())
        }
        async fn find_active_team_tenants_for_user(
            &self,
            _: &str,
        ) -> Result<Vec<String>, RepositoryError> {
            Ok(Vec::new())
        }
        async fn is_active_member(&self, _: &str, _: &TeamId) -> Result<bool, RepositoryError> {
            Ok(false)
        }
        async fn count_active(&self, _: &TeamId) -> Result<u32, RepositoryError> {
            Ok(0)
        }
        async fn revoke(&self, _: &TeamId, _: &str) -> Result<(), RepositoryError> {
            Ok(())
        }
    }

    /// The bindings, kept in memory and found by owner, and the pending
    /// OAuth states, by state token.
    #[derive(Default)]
    struct Bindings(
        Mutex<Vec<UserCredentialBinding>>,
        Mutex<HashMap<String, OAuthPendingState>>,
    );

    #[async_trait]
    impl CredentialBindingRepository for Bindings {
        async fn save(&self, binding: &UserCredentialBinding) -> anyhow::Result<()> {
            let mut all = self.0.lock().unwrap();
            all.retain(|b| b.id != binding.id);
            all.push(binding.clone());
            Ok(())
        }
        async fn find_by_id(
            &self,
            id: &CredentialBindingId,
        ) -> anyhow::Result<Option<UserCredentialBinding>> {
            Ok(self.0.lock().unwrap().iter().find(|b| &b.id == id).cloned())
        }
        async fn find_by_owner(
            &self,
            tenant_id: &TenantId,
            owner_user_id: &str,
        ) -> anyhow::Result<Vec<UserCredentialBinding>> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .iter()
                .filter(|b| &b.tenant_id == tenant_id && b.owner_user_id == owner_user_id)
                .cloned()
                .collect())
        }
        async fn find_by_team_scope(
            &self,
            team: uuid::Uuid,
        ) -> anyhow::Result<Vec<UserCredentialBinding>> {
            let shared = CredentialScope::Team { team_id: team };
            let all = self.0.lock().unwrap();
            Ok(all.iter().filter(|b| b.scope == shared).cloned().collect())
        }
        async fn find_active_grants_for_target(
            &self,
            _: &TenantId,
            _: &str,
            _: &CredentialProvider,
            _: &GrantTarget,
        ) -> anyhow::Result<Vec<CredentialGrant>> {
            Ok(Vec::new())
        }
        async fn delete(&self, id: &CredentialBindingId) -> anyhow::Result<()> {
            self.0.lock().unwrap().retain(|b| &b.id != id);
            Ok(())
        }
        async fn save_oauth_state(
            &self,
            state: &str,
            binding_id: &CredentialBindingId,
            pkce_verifier: &str,
            redirect_uri: &str,
        ) -> anyhow::Result<()> {
            self.1.lock().unwrap().insert(
                state.to_string(),
                OAuthPendingState {
                    state: state.to_string(),
                    binding_id: *binding_id,
                    pkce_verifier: pkce_verifier.to_string(),
                    redirect_uri: redirect_uri.to_string(),
                    created_at: Utc::now(),
                },
            );
            Ok(())
        }
        async fn find_oauth_state(&self, state: &str) -> anyhow::Result<Option<OAuthPendingState>> {
            Ok(self.1.lock().unwrap().get(state).cloned())
        }
        async fn delete_oauth_state(&self, state: &str) -> anyhow::Result<()> {
            self.1.lock().unwrap().remove(state);
            Ok(())
        }
        async fn delete_expired_oauth_states(
            &self,
            _: chrono::DateTime<Utc>,
        ) -> anyhow::Result<u64> {
            Ok(0)
        }
    }

    /// A KV store that keeps what is written.
    #[derive(Default)]
    struct Kv(Mutex<HashMap<String, HashMap<String, SensitiveString>>>);

    #[async_trait]
    impl SecretStore for Kv {
        async fn read(
            &self,
            engine: &str,
            path: &str,
        ) -> Result<HashMap<String, SensitiveString>, SecretsError> {
            let key = format!("{engine}/{path}");
            self.0
                .lock()
                .unwrap()
                .get(&key)
                .cloned()
                .ok_or(SecretsError::SecretNotFound { path: key })
        }
        async fn write(
            &self,
            engine: &str,
            path: &str,
            secret: HashMap<String, SensitiveString>,
        ) -> Result<(), SecretsError> {
            self.0
                .lock()
                .unwrap()
                .insert(format!("{engine}/{path}"), secret);
            Ok(())
        }
        async fn delete(&self, engine: &str, path: &str) -> Result<(), SecretsError> {
            self.0.lock().unwrap().remove(&format!("{engine}/{path}"));
            Ok(())
        }
        async fn generate_dynamic(
            &self,
            _: &str,
            _: &str,
        ) -> Result<DomainDynamicSecret, SecretsError> {
            Err(SecretsError::DynamicSecretError("not kept".into()))
        }
        async fn renew_lease(&self, _: &str, _: Duration) -> Result<Duration, SecretsError> {
            Err(SecretsError::DynamicSecretError("not kept".into()))
        }
        async fn revoke_lease(&self, _: &str) -> Result<(), SecretsError> {
            Ok(())
        }
        async fn transit_sign(&self, _: &str, _: &[u8]) -> Result<String, SecretsError> {
            Err(SecretsError::TransitError("not kept".into()))
        }
        async fn transit_verify(&self, _: &str, _: &[u8], _: &str) -> Result<bool, SecretsError> {
            Err(SecretsError::TransitError("not kept".into()))
        }
        async fn transit_encrypt(&self, _: &str, _: &[u8]) -> Result<String, SecretsError> {
            Err(SecretsError::TransitError("not kept".into()))
        }
        async fn transit_decrypt(&self, _: &str, _: &str) -> Result<Vec<u8>, SecretsError> {
            Err(SecretsError::TransitError("not kept".into()))
        }
    }

    fn tenant() -> TenantId {
        TenantId::for_consumer_user(PERSON).expect("a person's own tenant")
    }

    /// The service over `bindings`, every person of `tier`, with GitHub,
    /// Google and Slack configured for OAuth.
    fn service(tier: ZaruTier, bindings: Arc<Bindings>) -> StandardCredentialManagementService {
        let event_bus = Arc::new(EventBus::new(16));
        let secrets = Arc::new(SecretsManager::from_store(
            Arc::new(Kv::default()),
            event_bus.clone(),
        ));
        let mut registry = OAuthProviderRegistry::new();
        for name in ["github", "google", "slack"] {
            registry.insert(
                CredentialProvider::new(name),
                OAuthProviderConfig {
                    authorization_url: SensitiveUrl::new(format!(
                        "https://{name}.example.test/authorize"
                    )),
                    token_url: SensitiveUrl::new(format!("https://{name}.example.test/token")),
                    client_id: "the-client".to_string(),
                    client_secret: None,
                    redirect_uri_allowlist: vec![REDIRECT.to_string()],
                    scopes: Vec::new(),
                    extra_authorization_params: BTreeMap::new(),
                    display_name: None,
                },
            );
        }
        StandardCredentialManagementService::new(bindings, secrets, event_bus, Arc::new(registry))
            .with_person_tiers(Arc::new(Tier(tier)))
            .with_membership_repo(Arc::new(Members))
    }

    async fn store(
        service: &StandardCredentialManagementService,
        n: usize,
    ) -> anyhow::Result<CredentialBindingId> {
        store_at(service, n, CredentialScope::Personal).await
    }

    async fn store_at(
        service: &StandardCredentialManagementService,
        n: usize,
        scope: CredentialScope,
    ) -> anyhow::Result<CredentialBindingId> {
        service
            .store_api_key(StoreApiKeyCommand {
                owner_user_id: PERSON.to_string(),
                tenant_id: tenant(),
                provider: CredentialProvider::new("openai"),
                label: format!("key {n}"),
                scope,
                api_key_value: SensitiveString::new(format!("sk-test-{n}")),
                credential_type: CredentialType::Secret,
            })
            .await
    }

    async fn connect(
        service: &StandardCredentialManagementService,
        provider: &str,
    ) -> anyhow::Result<OAuthInitiation> {
        service
            .initiate_oauth_connection(
                PERSON,
                &tenant(),
                CredentialProvider::new(provider),
                REDIRECT.to_string(),
            )
            .await
    }

    /// A completed connection: every pending OAuth binding made active, as
    /// the callback leaves it.
    fn complete_pending(bindings: &Bindings) {
        for b in bindings.0.lock().unwrap().iter_mut() {
            if b.status == CredentialStatus::PendingOAuth {
                b.status = CredentialStatus::Active;
            }
        }
    }

    /// The flow started with `state` completed, as its callback leaves it:
    /// its state spent and its binding active. Every other flow stays
    /// pending.
    fn complete_flow(bindings: &Bindings, state: &str) {
        let id = bindings
            .1
            .lock()
            .unwrap()
            .remove(state)
            .expect("a flow that was started")
            .binding_id;
        for b in bindings.0.lock().unwrap().iter_mut() {
            if b.id == id {
                b.status = CredentialStatus::Active;
            }
        }
    }

    fn is_tier_limit(e: &anyhow::Error) -> bool {
        matches!(
            e.downcast_ref::<CredentialError>(),
            Some(CredentialError::TierLimit(_))
        )
    }

    #[tokio::test]
    async fn a_free_persons_fourth_credential_is_refused_and_nothing_is_stored() {
        let bindings = Arc::new(Bindings::default());
        let service = service(ZaruTier::Free, bindings.clone());
        for n in 1..=3 {
            store(&service, n)
                .await
                .expect("Free holds three credentials");
        }
        let fourth = store(&service, 4)
            .await
            .expect_err("a fourth credential on Free was stored");
        assert!(is_tier_limit(&fourth), "not the tier refusal: {fourth}");
        assert_eq!(bindings.0.lock().unwrap().len(), 3, "the fourth was stored");
    }

    /// A Free person holding their three credentials.
    async fn free_person_at_the_cap(
        bindings: Arc<Bindings>,
    ) -> StandardCredentialManagementService {
        let service = service(ZaruTier::Free, bindings);
        for n in 1..=3 {
            store(&service, n)
                .await
                .expect("Free holds three credentials");
        }
        service
    }

    #[tokio::test]
    async fn a_free_persons_fourth_credential_as_an_own_server_is_refused() {
        let bindings = Arc::new(Bindings::default());
        let service = free_person_at_the_cap(bindings.clone()).await;
        let refused = service
            .store_own_mcp_server(StoreOwnMcpServer {
                owner_user_id: PERSON.to_string(),
                tenant_id: tenant(),
                name: "my-server".to_string(),
                label: "My server".to_string(),
                url: "https://mcp.example.test/mcp".to_string(),
                scope: CredentialScope::Personal,
                token: Some(SensitiveString::new("own-token")),
                template: None,
                secret: None,
            })
            .await
            .expect_err("a fourth credential on Free was stored as an own server");
        assert!(
            matches!(refused, OwnMcpRefusal::TierLimit(_)),
            "not the tier refusal: {refused:?}"
        );
        assert_eq!(bindings.0.lock().unwrap().len(), 3, "the fourth was stored");
    }

    /// A team's server made personal is its person's own from then on, so
    /// it is held to their tier (aegis-architecture ITEM-588).
    #[tokio::test]
    async fn a_team_server_made_personal_counts_as_its_persons_own_credential() {
        let bindings = Arc::new(Bindings::default());
        let service = free_person_at_the_cap(bindings.clone()).await;
        let team_tenant = TenantId::new(format!("t-{TEAM}")).expect("a team's tenant");
        let shared = {
            let mut all = bindings.0.lock().unwrap();
            let mut server = all[0].clone();
            server.id = CredentialBindingId::new();
            server.tenant_id = team_tenant.clone();
            server.scope = CredentialScope::Team { team_id: TEAM };
            server.provider = CredentialProvider::new("my-server-00000000");
            server.metadata.service_url = Some("https://mcp.example.test/mcp".to_string());
            all.push(server.clone());
            server
        };
        let refused = service
            .update_own_mcp_server(
                &CredentialActor::User {
                    user_id: PERSON.to_string(),
                    tenant_id: team_tenant.clone(),
                },
                &shared.id,
                UpdateOwnMcpServer {
                    scope: Some(CredentialScope::Personal),
                    ..Default::default()
                },
            )
            .await
            .expect_err("a fourth credential on Free was made personal");
        assert!(
            matches!(refused, OwnMcpRefusal::TierLimit(_)),
            "not the tier refusal: {refused:?}"
        );
        let kept = bindings.0.lock().unwrap();
        let kept = kept.iter().find(|b| b.id == shared.id).expect("kept");
        assert_eq!(kept.tenant_id, team_tenant);
        assert_eq!(kept.scope, shared.scope);
    }

    /// Moved to its person's own workspace, a credential counts against
    /// their plan; past it nothing is moved (aegis-architecture ITEM-596).
    #[tokio::test]
    async fn a_free_persons_fourth_credential_is_not_moved_in_from_a_team() {
        let bindings = Arc::new(Bindings::default());
        let service = free_person_at_the_cap(bindings.clone()).await;
        let team_tenant = TenantId::new(format!("t-{TEAM}")).expect("a team's tenant");
        let theirs = {
            let mut all = bindings.0.lock().unwrap();
            let mut key = all[0].clone();
            key.id = CredentialBindingId::new();
            key.tenant_id = team_tenant.clone();
            all.push(key.clone());
            key
        };
        let refused = service
            .move_to_own_workspace(
                &CredentialActor::User {
                    user_id: PERSON.to_string(),
                    tenant_id: team_tenant.clone(),
                },
                &theirs.id,
                &[],
            )
            .await
            .expect_err("a fourth credential on Free was moved in");
        assert!(is_tier_limit(&refused), "not the tier refusal: {refused}");
        let kept = bindings.0.lock().unwrap();
        let kept = kept.iter().find(|b| b.id == theirs.id).expect("kept");
        assert_eq!(kept.tenant_id, team_tenant);
    }

    #[tokio::test]
    async fn a_free_persons_fourth_credential_as_an_imap_mailbox_is_refused() {
        let bindings = Arc::new(Bindings::default());
        let service = free_person_at_the_cap(bindings.clone()).await;
        let refused = service
            .create_imap_mailbox(CreateImapMailboxCommand {
                owner_user_id: PERSON.to_string(),
                tenant_id: tenant(),
                label: None,
                scope: CredentialScope::Personal,
                settings: MailboxSettings {
                    address: "person@mail.example.test".to_string(),
                    display_name: None,
                    imap_host: "imap.mail.example.test".to_string(),
                    imap_port: 993,
                    imap_security: MailSecurity::Tls,
                    smtp_host: "smtp.mail.example.test".to_string(),
                    smtp_port: 465,
                    smtp_security: MailSecurity::Tls,
                    username: "person@mail.example.test".to_string(),
                },
                password: SensitiveString::new("mail-password"),
            })
            .await
            .expect_err("a fourth credential on Free was stored as a mailbox");
        assert!(is_tier_limit(&refused), "not the tier refusal: {refused}");
        assert_eq!(bindings.0.lock().unwrap().len(), 3, "the fourth was stored");
    }

    #[tokio::test]
    async fn a_free_persons_fourth_credential_as_a_caldav_calendar_is_refused() {
        let bindings = Arc::new(Bindings::default());
        let service = free_person_at_the_cap(bindings.clone()).await;
        let refused = service
            .create_caldav_calendar(CreateCalDavCalendarCommand {
                owner_user_id: PERSON.to_string(),
                tenant_id: tenant(),
                label: None,
                scope: CredentialScope::Personal,
                url: "https://dav.example.test/".to_string(),
                username: "person".to_string(),
                password: SensitiveString::new("dav-password"),
            })
            .await
            .expect_err("a fourth credential on Free was stored as a calendar");
        assert!(is_tier_limit(&refused), "not the tier refusal: {refused}");
        assert_eq!(bindings.0.lock().unwrap().len(), 3, "the fourth was stored");
    }

    /// On Free a person uses their own credential and grants it to nothing
    /// (Q-8); on Pro they grant it.
    #[tokio::test]
    async fn a_free_person_grants_nothing_and_a_pro_person_does() {
        for (tier, granted) in [(ZaruTier::Free, false), (ZaruTier::Pro, true)] {
            for target in [
                GrantTarget::AllAgents,
                GrantTarget::Agent {
                    agent_id: crate::domain::agent::AgentId::new(),
                },
            ] {
                let bindings = Arc::new(Bindings::default());
                let service = service(tier.clone(), bindings.clone());
                let id = store(&service, 1).await.expect("a first credential");
                let actor = CredentialActor::User {
                    user_id: PERSON.to_string(),
                    tenant_id: tenant(),
                };
                let answer = service
                    .add_grant(&actor, &id, target, PERSON.to_string())
                    .await;
                match answer {
                    Ok(_) => assert!(granted, "a grant on {tier:?} was made"),
                    Err(e) => {
                        assert!(!granted, "{tier:?}: {e}");
                        assert!(is_tier_limit(&e), "not the tier refusal: {e}");
                    }
                }
                let kept = bindings.0.lock().unwrap()[0].grants.len();
                assert_eq!(kept, usize::from(granted), "{tier:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_free_person_shares_no_credential_with_a_team() {
        let bindings = Arc::new(Bindings::default());
        let service = service(ZaruTier::Free, bindings.clone());
        let refused = store_at(&service, 1, CredentialScope::Team { team_id: TEAM })
            .await
            .expect_err("a team credential on Free was stored");
        assert!(is_tier_limit(&refused), "not the tier refusal: {refused}");
        assert!(bindings.0.lock().unwrap().is_empty());
    }

    /// A Business team shares 100 credentials, whoever of its members holds
    /// them and in whichever tenant; its members' personal ones are counted
    /// apart from these (Q-9).
    #[tokio::test]
    async fn a_business_teams_hundred_and_first_shared_credential_is_refused() {
        let bindings = Arc::new(Bindings::default());
        let service = service(ZaruTier::Business, bindings.clone());
        let team = CredentialScope::Team { team_id: TEAM };
        let id = store_at(&service, 1, team.clone())
            .await
            .expect("a team's first shared credential");
        {
            let mut all = bindings.0.lock().unwrap();
            let first = all.iter().find(|b| b.id == id).cloned().unwrap();
            for n in 0..99 {
                let mut other = first.clone();
                other.id = CredentialBindingId::new();
                if n % 2 == 0 {
                    other.owner_user_id = "another-member".to_string();
                    other.tenant_id = TenantId::consumer();
                }
                all.push(other);
            }
        }
        let refused = store_at(&service, 101, team)
            .await
            .expect_err("a team's 101st shared credential was stored");
        assert!(is_tier_limit(&refused), "not the tier refusal: {refused}");
        assert_eq!(bindings.0.lock().unwrap().len(), 100);

        for n in 1..=100 {
            store(&service, n)
                .await
                .expect("a member's own hundred are counted apart from the team's");
        }
        let own = store(&service, 101)
            .await
            .expect_err("a member's 101st personal credential was stored");
        assert!(is_tier_limit(&own), "not the tier refusal: {own}");
    }

    /// Only who manages a team shares a credential with it, so no one else
    /// spends the team's count.
    #[tokio::test]
    async fn a_credential_is_shared_only_with_a_team_the_person_manages() {
        let bindings = Arc::new(Bindings::default());
        let service = service(ZaruTier::Business, bindings.clone());
        let other = CredentialScope::Team {
            team_id: uuid::Uuid::from_u128(0xbeef),
        };
        let refused = store_at(&service, 1, other)
            .await
            .expect_err("a credential was shared with a team the person does not manage");
        assert!(
            matches!(
                refused.downcast_ref::<CredentialError>(),
                Some(CredentialError::ScopeNotHeld)
            ),
            "not the scope refusal: {refused}"
        );
        assert!(bindings.0.lock().unwrap().is_empty());
    }

    /// Who does not manage a team is told only that, never its tier or that
    /// its hundred is full.
    #[tokio::test]
    async fn a_full_team_the_person_does_not_manage_answers_only_who_may_share() {
        let bindings = Arc::new(Bindings::default());
        let service = service(ZaruTier::Business, bindings.clone());
        let id = store(&service, 1).await.expect("a first credential");
        let other = CredentialScope::Team {
            team_id: uuid::Uuid::from_u128(0xbeef),
        };
        {
            let mut all = bindings.0.lock().unwrap();
            let first = all.iter().find(|b| b.id == id).cloned().unwrap();
            for _ in 0..100 {
                let mut shared = first.clone();
                shared.id = CredentialBindingId::new();
                shared.owner_user_id = "another-member".to_string();
                shared.tenant_id = TenantId::consumer();
                shared.scope = other.clone();
                all.push(shared);
            }
        }
        let refused = store_at(&service, 2, other)
            .await
            .expect_err("a credential was shared with a team the person does not manage");
        assert!(
            matches!(
                refused.downcast_ref::<CredentialError>(),
                Some(CredentialError::ScopeNotHeld)
            ),
            "not the scope refusal: {refused}"
        );
        assert_eq!(bindings.0.lock().unwrap().len(), 101);
    }

    /// A credential shared with a team is granted under the team's tier,
    /// whatever the tier of the person who stored it, who may have left.
    #[tokio::test]
    async fn a_teams_admin_grants_a_shared_credential_whose_owner_is_on_free() {
        let bindings = Arc::new(Bindings::default());
        let id = store(&service(ZaruTier::Pro, bindings.clone()), 1)
            .await
            .expect("a first credential");
        {
            let mut all = bindings.0.lock().unwrap();
            all[0].owner_user_id = "5a5a5a5a-0000-4000-8000-00000000000d".to_string();
            all[0].tenant_id =
                TenantId::for_consumer_user(&all[0].owner_user_id).expect("the owner's own tenant");
            all[0].scope = CredentialScope::Team { team_id: TEAM };
        }
        // Every person is on Free here, and the team is a Business team.
        let service = service(ZaruTier::Free, bindings.clone());
        // The team's credential is granted in the team's workspace and in no
        // other (Zaru ADR-0085 S5).
        let elsewhere = CredentialActor::User {
            user_id: PERSON.to_string(),
            tenant_id: tenant(),
        };
        service
            .add_grant(&elsewhere, &id, GrantTarget::AllAgents, PERSON.to_string())
            .await
            .expect_err("the team's credential was granted outside the team's workspace");
        assert!(bindings.0.lock().unwrap()[0].grants.is_empty());
        let admin = CredentialActor::User {
            user_id: PERSON.to_string(),
            tenant_id: TenantId::new(format!("t-{TEAM}")).expect("a team's tenant"),
        };
        service
            .add_grant(&admin, &id, GrantTarget::AllAgents, PERSON.to_string())
            .await
            .expect("the team's admin grants a credential shared with a Business team");
        assert_eq!(bindings.0.lock().unwrap()[0].grants.len(), 1);
    }

    #[tokio::test]
    async fn a_pro_persons_fourth_credential_is_stored() {
        let bindings = Arc::new(Bindings::default());
        let service = service(ZaruTier::Pro, bindings.clone());
        for n in 1..=4 {
            store(&service, n)
                .await
                .expect("Pro holds a fourth credential");
        }
        assert_eq!(bindings.0.lock().unwrap().len(), 4);
    }

    #[tokio::test]
    async fn a_free_persons_second_connection_is_refused() {
        let bindings = Arc::new(Bindings::default());
        let service = service(ZaruTier::Free, bindings.clone());
        connect(&service, "github")
            .await
            .expect("Free connects GitHub");
        complete_pending(&bindings);
        let second = connect(&service, "google")
            .await
            .expect_err("a second connection on Free was started");
        assert!(is_tier_limit(&second), "not the tier refusal: {second}");
        assert_eq!(bindings.0.lock().unwrap().len(), 1, "a second was started");
    }

    #[tokio::test]
    async fn a_free_person_connects_only_github_or_google() {
        let bindings = Arc::new(Bindings::default());
        let service = service(ZaruTier::Free, bindings.clone());
        let slack = connect(&service, "slack")
            .await
            .expect_err("Free connected Slack");
        assert!(is_tier_limit(&slack), "not the tier refusal: {slack}");
        assert!(
            bindings.0.lock().unwrap().is_empty(),
            "a Slack connection was started"
        );
    }

    #[tokio::test]
    async fn a_free_persons_second_of_two_flows_started_together_is_refused_at_completion() {
        let bindings = Arc::new(Bindings::default());
        let service = service(ZaruTier::Free, bindings.clone());
        let first = connect(&service, "github")
            .await
            .expect("Free starts a GitHub connection");
        let second = connect(&service, "google")
            .await
            .expect("with nothing completed yet, Free starts a second flow");
        complete_flow(&bindings, &first.state);
        let refused = service
            .complete_oauth_connection(PERSON, &tenant(), &second.state, "the-code")
            .await
            .expect_err("a second connection on Free was completed");
        assert!(is_tier_limit(&refused), "not the tier refusal: {refused}");
        let connections = bindings
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|b| holds_a_connection(b))
            .count();
        assert_eq!(connections, 1, "a second connection is held");
        assert!(
            !bindings.1.lock().unwrap().contains_key(&second.state),
            "the refused flow can still be completed"
        );
    }

    #[tokio::test]
    async fn a_pro_persons_second_connection_is_started() {
        let bindings = Arc::new(Bindings::default());
        let service = service(ZaruTier::Pro, bindings.clone());
        connect(&service, "github")
            .await
            .expect("Pro connects GitHub");
        complete_pending(&bindings);
        connect(&service, "slack")
            .await
            .expect("Pro connects a second provider");
        assert_eq!(bindings.0.lock().unwrap().len(), 2);
    }

    /// AEGIS DEC-132 clause 13: a binding for the platform's private server,
    /// `openbao`, is taken from its one tenant's people and nobody else, and
    /// one held anywhere else is never read.
    mod private_server {
        use super::*;
        use crate::domain::execution::ContextChoice;

        const SERVER: &str = "openbao";
        // Neither is a team's workspace: there, a call also needs an active
        // member, and a read that found nothing would not show this rule.
        const PLATFORM: &str = "the-platform";
        const OTHER: &str = "another-tenant";

        struct NoGrounding;

        #[async_trait]
        impl RemoteServerGrounding for NoGrounding {
            async fn ground_token(
                &self,
                _: &TenantId,
                _: &str,
                server: &str,
                _: &str,
                _: &SensitiveString,
            ) -> Result<serde_json::Value, GroundingRefusal> {
                panic!("'{server}' has no grounding tool")
            }
        }

        fn named(slug: &str) -> TenantId {
            TenantId::new(slug).expect("a tenant")
        }

        /// The service of a node whose configuration names `servers`.
        fn node(bindings: Arc<Bindings>, servers: &str) -> StandardCredentialManagementService {
            let service = service(ZaruTier::Pro, bindings);
            let gateway: crate::domain::node_config::SealGatewayConfig = serde_yaml::from_str(
                &format!("url: https://aegis-seal-gateway:50055\nremote_servers:\n{servers}"),
            )
            .expect("configuration");
            let grounding: std::sync::Weak<dyn RemoteServerGrounding> =
                std::sync::Weak::<NoGrounding>::new();
            let entries = gateway.remote_server_entries().expect("entries");
            assert!(service.set_remote_grounding(grounding, entries));
            service
        }

        fn platform_node(bindings: Arc<Bindings>) -> StandardCredentialManagementService {
            node(
                bindings,
                &format!("  - name: {SERVER}\n    tenant: {PLATFORM}\n  - notes\n"),
            )
        }

        async fn bind(
            service: &StandardCredentialManagementService,
            tenant_id: &TenantId,
            server: &str,
        ) -> anyhow::Result<CredentialBindingId> {
            service
                .store_api_key(StoreApiKeyCommand {
                    owner_user_id: PERSON.to_string(),
                    tenant_id: tenant_id.clone(),
                    provider: CredentialProvider::new(server),
                    label: "a token".to_string(),
                    scope: CredentialScope::Personal,
                    api_key_value: SensitiveString::new("a-made-up-token"),
                    credential_type: CredentialType::Secret,
                })
                .await
        }

        /// The names offered, and whether a value is given to a call with the
        /// chosen binding, to a revocation with it, and to a call that takes
        /// the person's newest.
        async fn reads(
            service: &StandardCredentialManagementService,
            tenant_id: &TenantId,
            id: CredentialBindingId,
        ) -> (usize, [bool; 3]) {
            let actor = ToolCallActor {
                tenant_id,
                user_id: PERSON,
                agent_id: AgentId::new(),
                workflow_id: None,
                context: ContextChoice::Binding(id),
            };
            let offered = service.context_bindings(tenant_id, PERSON, SERVER).await;
            let chosen = service.tool_server_credential(&actor, SERVER).await;
            let to_revoke = service
                .credential_to_revoke_with(&actor, SERVER, uuid::Uuid::new_v4())
                .await;
            let newest = service
                .own_server_credential(tenant_id, PERSON, SERVER)
                .await;
            (
                offered.expect("read").len(),
                [chosen, to_revoke, newest].map(|value| value.expect("read").is_some()),
            )
        }

        #[tokio::test]
        async fn its_own_tenants_people_bind_and_use_it() {
            let bindings = Arc::new(Bindings::default());
            let service = platform_node(bindings.clone());
            let id = bind(&service, &named(PLATFORM), SERVER)
                .await
                .expect("the platform's own people bind it");
            assert_eq!(reads(&service, &named(PLATFORM), id).await, (1, [true; 3]));
        }

        #[tokio::test]
        async fn a_binding_from_any_other_tenant_is_refused_and_nothing_is_stored() {
            let bindings = Arc::new(Bindings::default());
            let service = platform_node(bindings.clone());
            for other in [tenant(), named(OTHER), TenantId::consumer()] {
                let refused = bind(&service, &other, SERVER).await.expect_err("refused");
                assert!(
                    matches!(
                        refused.downcast_ref::<CredentialError>(),
                        Some(CredentialError::TenantMayNotBind { .. })
                    ),
                    "{other}: {refused}"
                );
            }
            assert!(bindings.0.lock().unwrap().is_empty());
            bind(&service, &named(OTHER), "notes")
                .await
                .expect("any other server is bound as before");
        }

        #[tokio::test]
        async fn a_node_that_does_not_name_it_takes_no_binding_for_it() {
            let bindings = Arc::new(Bindings::default());
            let service = node(bindings.clone(), "  - notes\n");
            assert!(bind(&service, &named(PLATFORM), SERVER).await.is_err());
            assert!(bindings.0.lock().unwrap().is_empty());
        }

        #[tokio::test]
        async fn a_binding_held_in_another_tenant_is_never_read() {
            let bindings = Arc::new(Bindings::default());
            let service = platform_node(bindings.clone());
            let id = bind(&service, &named(PLATFORM), SERVER)
                .await
                .expect("stored");
            // As a binding stored before the rule would be: the person's own.
            bindings.0.lock().unwrap()[0].tenant_id = tenant();
            for acting in [tenant(), named(PLATFORM), named(OTHER)] {
                assert_eq!(
                    reads(&service, &acting, id).await,
                    (0, [false; 3]),
                    "{acting}"
                );
            }
        }
    }
}

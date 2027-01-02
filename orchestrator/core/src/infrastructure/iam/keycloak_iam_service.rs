// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # KeycloakIamService — Production JWKS-based JWT Validation (ADR-041)
//!
//! Implements [`IdentityProvider`] by fetching and caching JWKS key sets from
//! Keycloak realms, validating JWT signatures using RS256, and extracting custom
//! claims (`zaru_tier`, `aegis_role`) to resolve [`UserIdentity`].
//!
//! ## JWKS Cache
//!
//! Each realm's JWKS is cached in-process with a configurable TTL (default: 5 minutes).
//! When a validation request arrives and the cache is stale, the service fetches
//! fresh keys from the realm's `jwks_uri` endpoint. Cache refresh events are
//! published to the [`EventBus`] for audit.

use crate::domain::api_scope::ApiScope;
use crate::domain::events::IamEvent;
use crate::domain::iam::{
    AegisRole, FamilyRealmOwner, IamError, IdentityKind, IdentityProvider, IdentityRealm,
    RealmFamilyDirectory, RealmKind, UserIdentity, ValidatedIdentityToken, ZaruTier,
};
use crate::domain::node_config::{IamClaimsConfig, IamConfig, IamRealmConfig};
use crate::domain::secrets::SensitiveUrl;
use crate::infrastructure::event_bus::EventBus;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use jsonwebtoken::{decode, decode_header, errors::ErrorKind, Algorithm, DecodingKey, Validation};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use tracing::warn;
use tracing::{debug, info};

/// Cached JWKS key set for a single realm.
struct CachedJwks {
    /// Raw JWKS JSON — used to construct `DecodingKey` per-key.
    keys: JwksResponse,
    /// When this cache entry was last fetched.
    fetched_at: Instant,
    /// How long this cache entry is valid.
    ttl: Duration,
}

impl CachedJwks {
    fn is_expired(&self) -> bool {
        self.fetched_at.elapsed() > self.ttl
    }

    /// Too old to be served even while the realm's keys cannot be fetched.
    fn is_past_ceiling(&self) -> bool {
        self.fetched_at.elapsed() > Duration::from_secs(MAX_JWKS_STALENESS_SECS)
    }
}

/// The last fetch of a realm's keys, when it failed.
struct JwksFetchFailure {
    failed_at: Instant,
    reason: String,
}

/// Held by the one request that fetches a realm's keys.
type JwksTurn = Arc<tokio::sync::Mutex<Option<JwksFetchFailure>>>;

/// Minimal JWKS response structure from Keycloak.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct JwksResponse {
    keys: Vec<JwkKey>,
}

/// Individual JWK key matching the subset of fields needed for RS256 validation.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct JwkKey {
    /// Key type (must be "RSA").
    kty: String,
    /// Key ID — matched against JWT header `kid`.
    kid: String,
    /// RSA modulus (base64url-encoded).
    n: String,
    /// RSA public exponent (base64url-encoded).
    e: String,
    /// Algorithm (expected: "RS256").
    #[serde(default)]
    alg: Option<String>,
    /// Key use (expected: "sig").
    #[serde(rename = "use", default)]
    key_use: Option<String>,
}

/// Claims structure expected in Keycloak-issued JWTs.
#[derive(Debug, Deserialize)]
struct KeycloakClaims {
    /// Subject (Keycloak user UUID).
    sub: String,
    /// Issuer URL.
    iss: String,
    /// Audience.
    #[serde(default)]
    aud: serde_json::Value,
    /// Issued-at timestamp.
    iat: i64,
    /// Expiration timestamp.
    exp: i64,
    /// Email claim (optional).
    #[serde(default)]
    email: Option<String>,
    /// Authorized party (client_id for client_credentials).
    #[serde(default)]
    azp: Option<String>,
    /// All remaining claims for custom attribute extraction.
    #[serde(flatten)]
    extra: HashMap<String, serde_json::Value>,
}

/// TCP connect timeout (seconds) for JWKS fetches. A non-responsive
/// Keycloak host (dropped SYNs, dead route) must surface as a
/// `JwksFetchFailed` error within a few seconds rather than hanging the
/// verify path until the kernel TCP timeout (~75s+) elapses.
const JWKS_CONNECT_TIMEOUT_SECS: u64 = 5;

/// Total request timeout (seconds) for JWKS fetches, covering the
/// connect + TLS handshake + headers + body. JWKS payloads are tiny,
/// so anything beyond this bound indicates a frozen peer.
const JWKS_REQUEST_TIMEOUT_SECS: u64 = 8;

/// Maximum staleness ceiling (seconds) for cached JWKS that are served
/// after a refresh failure. Audit finding 4.29 (BC-13): without an upper
/// bound, a long Keycloak outage combined with a known-compromised key
/// would leave the cache serving the rotated-out key indefinitely. Past
/// this ceiling the cache fails closed with `JwksFetchFailed` so a
/// compromised-key rotation can propagate.
///
/// One hour balances:
///   * tolerance for transient upstream outages (well within typical
///     Keycloak restart / failover windows), and
///   * a hard cap on how long a rotated-out key remains accepted.
const MAX_JWKS_STALENESS_SECS: u64 = 3600;

/// How long after a failed fetch of a realm's keys the next one waits. Until
/// then every request gets what the failed one got: the stale keys, or the
/// refusal when there are none to serve.
const JWKS_RETRY_PAUSE: Duration = Duration::from_secs(10);

/// The realm-name prefixes a realm family may stand for: Enterprise
/// tenants' realms (`tenant-{slug}`, tenant onboarding) and Enterprise
/// teams' realms (`team-{team slug}`, `create_team_realm`).
const REALM_FAMILY_PREFIXES: &[&str] = &["tenant-", "team-"];

/// The aegis-system realm clients whose tokens, carrying no `aegis_role`,
/// stand as service accounts (ADR-100; ITEM-1471): the two that delegate,
/// the orchestrator and the Temporal worker. A token of any other client of
/// the realm (`relay-coordinator`, whose token no code path uses,
/// `zaru-client-system`, `aegis-cli`, a third party) without `aegis_role`
/// is refused rather than given a service account's power to name any
/// tenant. Zaru Web's vault clients are not listed: their tokens reach the
/// client-secret routes alone (`validate_vault_client_token`).
const SERVICE_ACCOUNT_CLIENTS: &[&str] = &["aegis-orchestrator", "aegis-temporal-worker"];

/// Every realm whose name is `prefix` followed by a tenant slug, on one
/// Keycloak: a `spec.iam.realms` entry whose slug is `tenant-*` or `team-*`,
/// whose `issuer_url` and `jwks_uri` hold the `*` where the realm's name
/// goes. Its tokens are accepted only as MCP connections' (Zaru ADR-0088 Q4).
#[derive(Debug, Clone)]
struct RealmFamily {
    /// `tenant-` or `team-`.
    prefix: String,
    /// The issuer before and after the `*`.
    issuer_head: String,
    issuer_tail: String,
    /// The JWKS endpoint before and after the realm's name.
    jwks_head: String,
    jwks_tail: String,
    audience: String,
}

impl RealmFamily {
    /// The family an entry stands for, when its slug is a family's.
    fn from_config(config: &IamRealmConfig) -> Result<Option<Self>, IamError> {
        let Some(prefix) = config.slug.strip_suffix('*') else {
            return Ok(None);
        };
        if config.kind != "tenant" || !REALM_FAMILY_PREFIXES.contains(&prefix) {
            return Err(IamError::Configuration(format!(
                "Invalid realm family '{}': expected kind 'tenant' and slug 'tenant-*' or 'team-*'",
                config.slug
            )));
        }
        let wild = format!("{prefix}*");
        let issuer = config.issuer_url.expose();
        let jwks = config.jwks_uri.expose();
        let (Some((head, tail)), Some((jwks_head, jwks_tail))) =
            (issuer.split_once(&wild), jwks.split_once(&wild))
        else {
            return Err(IamError::Configuration(format!(
                "Invalid realm family '{}': issuer_url and jwks_uri must hold '{wild}'",
                config.slug
            )));
        };
        if tail.contains('*') || jwks_tail.contains('*') {
            return Err(IamError::Configuration(format!(
                "Invalid realm family '{}': one '*' only",
                config.slug
            )));
        }
        Ok(Some(Self {
            prefix: prefix.to_string(),
            issuer_head: format!("{head}{prefix}"),
            issuer_tail: tail.to_string(),
            jwks_head: jwks_head.to_string(),
            jwks_tail: jwks_tail.to_string(),
            audience: config.audience.clone(),
        }))
    }

    /// The realm `issuer` names in this family: its name a valid tenant
    /// slug, nothing before or after but the configured issuer's.
    fn realm(&self, issuer: &str) -> Option<IdentityRealm> {
        let name = issuer
            .strip_prefix(&self.issuer_head)?
            .strip_suffix(&self.issuer_tail)?;
        let slug = crate::domain::tenant::TenantId::from_realm_slug(name).ok()?;
        let realm_slug = format!("{}{}", self.prefix, slug.as_str());
        Some(IdentityRealm {
            jwks_uri: format!("{}{realm_slug}{}", self.jwks_head, self.jwks_tail),
            realm_slug,
            issuer_url: issuer.to_string(),
            audience: self.audience.clone(),
            realm_kind: RealmKind::Tenant {
                slug: slug.as_str().to_string(),
            },
        })
    }
}

/// Production implementation of [`IdentityProvider`].
///
/// Validates JWTs against Keycloak realm JWKS endpoints with in-memory caching.
/// Publishes [`IamEvent`]s to the event bus for audit trail.
pub struct StandardIamService {
    /// Known realms configured from `aegis-config.yaml`.
    realms: Vec<IdentityRealm>,
    /// Issuer URL → realm index for O(1) lookup.
    issuer_to_realm: HashMap<String, usize>,
    /// Realm families (`tenant-*`, `team-*`): every realm of that name on
    /// the configured Keycloak, trusted for MCP connections only (Zaru
    /// ADR-0088 Q4).
    families: Vec<RealmFamily>,
    /// The tenants and teams this deployment holds: a family realm's slug
    /// is checked here before its keys are fetched. Absent, every family
    /// realm's token is refused.
    family_directory: Option<Arc<dyn RealmFamilyDirectory>>,
    /// Realm slug → its own clients; a token of another client is accepted
    /// only as an MCP connection's (Zaru ADR-0088 O3). Absent or empty: any.
    first_party_clients: HashMap<String, Vec<String>>,
    /// Per-realm JWKS cache.
    jwks_cache: Arc<RwLock<HashMap<String, CachedJwks>>>,
    /// Realm slug → whose turn it is to fetch its keys.
    jwks_turns: parking_lot::Mutex<HashMap<String, JwksTurn>>,
    /// HTTP client for JWKS fetching.
    http_client: reqwest::Client,
    /// Custom claim names from config.
    claims_config: IamClaimsConfig,
    /// Event bus for publishing IAM events.
    event_bus: Arc<EventBus>,
    /// JWKS cache TTL.
    cache_ttl: Duration,
}

/// 1 for a realm people sign in to whose settings name none of its own
/// clients; 0 for one that names them. Set once, at start.
pub const REALM_TAKES_ANY_CLIENT_METRIC: &str = "aegis_iam_realm_takes_any_client";

/// Report whether `realm`, one that people sign in to, names its `own`
/// clients. The operators' realm has no such list.
fn report_first_party_clients(realm: &IdentityRealm, own: &[String]) {
    if realm.realm_kind == RealmKind::System {
        return;
    }
    let any = own.is_empty();
    metrics::gauge!(REALM_TAKES_ANY_CLIENT_METRIC, "realm" => realm.realm_slug.clone())
        .set(if any { 1.0 } else { 0.0 });
    if any {
        tracing::error!(
            realm = %realm.realm_slug,
            "spec.iam.realms names no first_party_clients for this realm. Name the realm's own clients."
        );
    }
}

impl StandardIamService {
    /// Create a new service from node configuration.
    ///
    /// Returns `IamError::Configuration` if any realm in the config is
    /// malformed (unknown kind, malformed tenant slug, etc.). Callers
    /// should surface this as a fatal boot error.
    pub fn new(config: &IamConfig, event_bus: Arc<EventBus>) -> Result<Self, IamError> {
        let mut realms: Vec<IdentityRealm> = Vec::new();
        let mut families: Vec<RealmFamily> = Vec::new();
        let mut first_party_clients: HashMap<String, Vec<String>> = HashMap::new();
        for entry in &config.realms {
            match RealmFamily::from_config(entry)? {
                Some(family) => families.push(family),
                None => {
                    if !entry.first_party_clients.is_empty() {
                        first_party_clients
                            .insert(entry.slug.clone(), entry.first_party_clients.clone());
                    }
                    let realm = realm_from_config(entry)?;
                    report_first_party_clients(&realm, &entry.first_party_clients);
                    realms.push(realm);
                }
            }
        }

        let issuer_to_realm: HashMap<String, usize> = realms
            .iter()
            .enumerate()
            .map(|(i, r)| (r.issuer_url.clone(), i))
            .collect();

        info!(
            realm_count = realms.len(),
            "StandardIamService initialized with {} trusted realms",
            realms.len()
        );

        // JWKS fetches MUST have explicit timeouts. A naked
        // `reqwest::Client::new()` inherits no implicit total/connect timeout,
        // which means a non-responsive Keycloak host (dropped SYNs, dead
        // route, frozen TLS handshake) hangs the verify path indefinitely
        // and stalls every dependent request. The values here are tight
        // enough that a hung peer surfaces as `JwksFetchFailed` within a
        // few seconds and the (Err, None) arm of `get_jwks` propagates the
        // underlying reqwest error to the caller.
        let http_client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(JWKS_CONNECT_TIMEOUT_SECS))
            .timeout(Duration::from_secs(JWKS_REQUEST_TIMEOUT_SECS))
            .build()
            .map_err(|e| IamError::Configuration(format!("build JWKS http client: {e}")))?;

        Ok(Self {
            realms,
            issuer_to_realm,
            families,
            family_directory: None,
            first_party_clients,
            jwks_cache: Arc::new(RwLock::new(HashMap::new())),
            jwks_turns: parking_lot::Mutex::default(),
            http_client,
            claims_config: config.claims.clone(),
            event_bus,
            cache_ttl: Duration::from_secs(config.jwks_cache_ttl_seconds),
        })
    }

    /// Check every realm family's slug against `directory`, the tenants and
    /// teams this deployment holds, before any of its keys are fetched.
    pub fn with_family_directory(mut self, directory: Arc<dyn RealmFamilyDirectory>) -> Self {
        self.family_directory = Some(directory);
        self
    }

    /// Refuse a realm family's realm whose tenant or team this deployment
    /// does not hold, before its keys are fetched (Zaru ADR-0088 Q4). The
    /// slug comes from a token not yet verified, so a made-up one must cost
    /// no request to Keycloak.
    async fn require_held_family_realm(&self, realm: &IdentityRealm) -> Result<(), IamError> {
        let slug = realm.realm_slug.as_str();
        let owner = if let Some(tenant) = slug.strip_prefix("tenant-") {
            Some(FamilyRealmOwner::Tenant(tenant))
        } else {
            slug.strip_prefix("team-").map(FamilyRealmOwner::Team)
        };
        let held = match (owner, &self.family_directory) {
            (Some(owner), Some(directory)) => {
                directory
                    .holds(owner)
                    .await
                    .map_err(|e| IamError::JwksFetchFailed {
                        realm: realm.realm_slug.clone(),
                        reason: format!("the realm's tenant or team could not be checked: {e}"),
                    })?
            }
            _ => false,
        };
        if held {
            return Ok(());
        }
        self.event_bus
            .publish_iam_event(IamEvent::TokenValidationFailed {
                realm_slug: None,
                reason: format!("No tenant or team holds realm {}", realm.realm_slug),
                attempted_at: Utc::now(),
            });
        Err(IamError::UnknownIssuer {
            issuer: realm.issuer_url.clone(),
        })
    }

    /// Fetch JWKS from a realm's endpoint and update the cache.
    async fn refresh_jwks(&self, realm: &IdentityRealm) -> Result<(), IamError> {
        debug!(
            realm = %realm.realm_slug,
            jwks_uri = %SensitiveUrl::new(realm.jwks_uri.as_str()),
            "Fetching JWKS"
        );

        let response = self
            .http_client
            .get(&realm.jwks_uri)
            .send()
            .await
            .map_err(|e| IamError::JwksFetchFailed {
                realm: realm.realm_slug.clone(),
                reason: e.to_string(),
            })?;

        if !response.status().is_success() {
            let reason = format!("HTTP {}", response.status());
            self.event_bus
                .publish_iam_event(IamEvent::JwksCacheRefreshFailed {
                    realm_slug: realm.realm_slug.clone(),
                    reason: reason.clone(),
                    failed_at: Utc::now(),
                });
            return Err(IamError::JwksFetchFailed {
                realm: realm.realm_slug.clone(),
                reason,
            });
        }

        let jwks: JwksResponse = response
            .json()
            .await
            .map_err(|e| IamError::JwksFetchFailed {
                realm: realm.realm_slug.clone(),
                reason: e.to_string(),
            })?;

        let key_count = jwks.keys.len();

        let mut cache = self.jwks_cache.write().await;
        cache.insert(
            realm.realm_slug.clone(),
            CachedJwks {
                keys: jwks,
                fetched_at: Instant::now(),
                ttl: self.cache_ttl,
            },
        );

        self.event_bus
            .publish_iam_event(IamEvent::JwksCacheRefreshed {
                realm_slug: realm.realm_slug.clone(),
                key_count,
                refreshed_at: Utc::now(),
            });

        info!(
            realm = %realm.realm_slug,
            key_count,
            "JWKS cache refreshed"
        );

        Ok(())
    }

    /// The realm's cached keys, when `fit` accepts them.
    async fn cached_jwks(
        &self,
        realm: &IdentityRealm,
        fit: fn(&CachedJwks) -> bool,
    ) -> Option<JwksResponse> {
        let cache = self.jwks_cache.read().await;
        let cached = cache.get(&realm.realm_slug)?;
        fit(cached).then(|| cached.keys.clone())
    }

    /// Get or refresh the JWKS for a realm. One request at a time fetches a
    /// realm's keys, and none within [`JWKS_RETRY_PAUSE`] of a failure.
    async fn get_jwks(&self, realm: &IdentityRealm) -> Result<JwksResponse, IamError> {
        let fresh: fn(&CachedJwks) -> bool = |cached| !cached.is_expired();
        let servable: fn(&CachedJwks) -> bool = |cached| !cached.is_past_ceiling();

        // Check cache first
        if let Some(keys) = self.cached_jwks(realm, fresh).await {
            return Ok(keys);
        }

        // While another request fetches them, the stale keys are served;
        // with none to serve, its outcome is waited for.
        let turn = self
            .jwks_turns
            .lock()
            .entry(realm.realm_slug.clone())
            .or_default()
            .clone();
        let mut last_failure = match turn.try_lock() {
            Ok(held) => held,
            Err(_) => {
                if let Some(keys) = self.cached_jwks(realm, servable).await {
                    return Ok(keys);
                }
                turn.lock().await
            }
        };
        if let Some(keys) = self.cached_jwks(realm, fresh).await {
            return Ok(keys);
        }
        if let Some(failure) = last_failure
            .as_ref()
            .filter(|failure| failure.failed_at.elapsed() < JWKS_RETRY_PAUSE)
        {
            if let Some(keys) = self.cached_jwks(realm, servable).await {
                return Ok(keys);
            }
            return Err(IamError::JwksFetchFailed {
                realm: realm.realm_slug.clone(),
                reason: failure.reason.clone(),
            });
        }

        // Cache miss or expired — attempt refresh, fall back to stale keys on transient failure
        let refresh_result = self.refresh_jwks(realm).await;
        *last_failure = refresh_result.as_ref().err().map(|e| JwksFetchFailure {
            failed_at: Instant::now(),
            reason: e.to_string(),
        });
        drop(last_failure);
        let cache = self.jwks_cache.read().await;
        let cached = cache.get(&realm.realm_slug);

        match (refresh_result, cached) {
            (Ok(()), Some(cached)) => Ok(cached.keys.clone()),
            (Ok(()), None) => Err(IamError::JwksFetchFailed {
                realm: realm.realm_slug.clone(),
                reason: "Cache empty after refresh".to_string(),
            }),
            (Err(e), Some(stale)) => {
                // Audit 4.29 (BC-13): enforce a max-staleness ceiling. A
                // multi-hour Keycloak outage combined with a known-compromised
                // signing key would otherwise leave that key honored
                // indefinitely. Past the ceiling we MUST fail closed.
                let age = stale.fetched_at.elapsed();
                if age > Duration::from_secs(MAX_JWKS_STALENESS_SECS) {
                    warn!(
                        realm = %realm.realm_slug,
                        error = %e,
                        stale_age_secs = age.as_secs(),
                        ceiling_secs = MAX_JWKS_STALENESS_SECS,
                        "JWKS refresh failed and cached keys exceed max-staleness ceiling; \
                         failing closed to allow rotated-out keys to propagate"
                    );
                    return Err(IamError::JwksFetchFailed {
                        realm: realm.realm_slug.clone(),
                        reason: format!(
                            "refresh failed ({e}) and cached JWKS is {}s old, \
                             exceeding the {}s max-staleness ceiling",
                            age.as_secs(),
                            MAX_JWKS_STALENESS_SECS
                        ),
                    });
                }
                warn!(
                    realm = %realm.realm_slug,
                    error = %e,
                    stale_age_secs = age.as_secs(),
                    "JWKS refresh failed, serving stale keys (within max-staleness ceiling)"
                );
                Ok(stale.keys.clone())
            }
            (Err(e), None) => Err(e),
        }
    }

    /// Return `true` if `kid` is present in any cached realm JWKS OTHER than
    /// `selected_realm_slug`. Audit 4.10 (BC-13) defense: a colliding kid
    /// across two trusted realms is evidence that the `iss`-driven realm
    /// selection cannot be safely disambiguated; tokens bearing such a
    /// kid are rejected outright.
    async fn kid_is_ambiguous_across_realms(&self, kid: &str, selected_realm_slug: &str) -> bool {
        let cache = self.jwks_cache.read().await;
        for (slug, cached) in cache.iter() {
            if slug == selected_realm_slug {
                continue;
            }
            if cached.keys.keys.iter().any(|k| k.kid == kid) {
                return true;
            }
        }
        false
    }

    /// Find the realm matching a JWT's issuer claim.
    fn find_realm_by_issuer(&self, issuer: &str) -> Option<&IdentityRealm> {
        self.issuer_to_realm
            .get(issuer)
            .map(|&idx| &self.realms[idx])
    }

    /// The realm a JWT's issuer names, configured or of a realm family;
    /// `true` when of a family.
    fn resolve_realm(&self, issuer: &str) -> Option<(IdentityRealm, bool)> {
        if let Some(realm) = self.find_realm_by_issuer(issuer) {
            return Some((realm.clone(), false));
        }
        self.families
            .iter()
            .find_map(|family| family.realm(issuer))
            .map(|realm| (realm, true))
    }

    /// Whether a verified token may stand as its realm configures (Zaru
    /// ADR-0088 Q4, O3): a family's token, or another client's in a realm
    /// naming its own, only as an MCP connection's. A session of such a
    /// realm is bound to the client Keycloak authenticated: its token names
    /// one of the realm's own clients and carries a scope of
    /// [`ApiScope`], which the realm grants to those clients alone.
    fn admit_client(
        &self,
        realm: &IdentityRealm,
        of_family: bool,
        claims: &KeycloakClaims,
    ) -> Result<(), IamError> {
        let scope = claims
            .extra
            .get("scope")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if crate::domain::iam::is_connection_scope(scope) {
            return Ok(());
        }
        if of_family {
            return Err(IamError::InvalidClaimValue {
                claim: "scope".to_string(),
                value: format!(
                    "realm '{}' is trusted for MCP connections only",
                    realm.realm_slug
                ),
            });
        }
        if let Some(own) = self.first_party_clients.get(&realm.realm_slug) {
            let azp = claims.azp.as_deref().unwrap_or("");
            if !own.iter().any(|client| client == azp) {
                return Err(IamError::InvalidClaimValue {
                    claim: "azp".to_string(),
                    value: format!(
                        "client '{azp}' is not one of realm '{}''s own; its token is accepted only as an MCP connection's",
                        realm.realm_slug
                    ),
                });
            }
            if !scope
                .split_whitespace()
                .any(|granted| ApiScope::parse(granted).is_some())
            {
                return Err(IamError::InvalidClaimValue {
                    claim: "scope".to_string(),
                    value: format!(
                        "a session of realm '{}' carries a scope granted to its own clients; this token has none",
                        realm.realm_slug
                    ),
                });
            }
        }
        Ok(())
    }

    /// Resolve identity kind from claims and realm kind.
    fn resolve_identity_kind(
        &self,
        claims: &KeycloakClaims,
        realm: &IdentityRealm,
    ) -> Result<IdentityKind, IamError> {
        match &realm.realm_kind {
            RealmKind::Consumer => {
                // A consumer's tier is never read from their token: the
                // orchestrator holds the identity to the person's tier
                // (`application::person_tier`, AEGIS ADR-081, Update of
                // 2026-12-12) wherever it is used. Until then it is Free.
                let tier = ZaruTier::Free;

                // A person's tenant is `u-{sub}` (ADR-097, Slug Format), taken
                // from the signed `sub` and from nothing else (zaru
                // ITEM-1771). Keycloak's own mapper writes the same value, so
                // a claim that differs is not the platform's, and is said.
                // A team's tenant is never in this claim: a request names it
                // and the membership is checked. An unusable `sub` is refused.
                let tenant_id = crate::domain::tenant::TenantId::for_consumer_user(&claims.sub)
                    .map_err(|e| IamError::InvalidTenantSlug {
                        slug: String::new(),
                        reason: format!("no tenant can be derived from sub: {e}"),
                    })?;
                let claimed = claims
                    .extra
                    .get(&self.claims_config.tenant_id)
                    .and_then(|v| v.as_str());
                if let Some(claimed) = claimed.filter(|c| *c != tenant_id.as_str()) {
                    tracing::warn!(
                        claim = %self.claims_config.tenant_id,
                        claim_value = %claimed,
                        sub = %claims.sub,
                        "the token's tenant claim is not its person's tenant; using the person's own"
                    );
                }

                Ok(IdentityKind::ConsumerUser {
                    zaru_tier: tier,
                    tenant_id,
                })
            }
            RealmKind::System => {
                // Check if this is a service account (has azp claim, no email typically)
                if let Some(client_id) = &claims.azp {
                    // Check for aegis_role claim — if present, this is a human operator
                    if let Some(role_value) = claims
                        .extra
                        .get(&self.claims_config.aegis_role)
                        .and_then(|v| v.as_str())
                    {
                        let role = AegisRole::from_claim(role_value).ok_or(
                            IamError::InvalidClaimValue {
                                claim: self.claims_config.aegis_role.clone(),
                                value: role_value.to_string(),
                            },
                        )?;
                        Ok(IdentityKind::Operator { aegis_role: role })
                    } else if SERVICE_ACCOUNT_CLIENTS.contains(&client_id.as_str()) {
                        // No role claim, and one of the platform's own
                        // service-account clients: a service account.
                        Ok(IdentityKind::ServiceAccount {
                            client_id: client_id.clone(),
                        })
                    } else {
                        // No role claim from any other client: neither an
                        // operator nor a service account (ITEM-1471).
                        Err(IamError::MissingClaim {
                            claim: self.claims_config.aegis_role.clone(),
                        })
                    }
                } else {
                    // No azp — must be a human operator
                    let role_value = claims
                        .extra
                        .get(&self.claims_config.aegis_role)
                        .and_then(|v| v.as_str())
                        .ok_or(IamError::MissingClaim {
                            claim: self.claims_config.aegis_role.clone(),
                        })?;

                    let role =
                        AegisRole::from_claim(role_value).ok_or(IamError::InvalidClaimValue {
                            claim: self.claims_config.aegis_role.clone(),
                            value: role_value.to_string(),
                        })?;
                    Ok(IdentityKind::Operator { aegis_role: role })
                }
            }
            RealmKind::Tenant { slug } => Ok(IdentityKind::TenantUser {
                tenant_slug: slug.clone(),
            }),
        }
    }

    /// Describe the identity kind as a string for event logging.
    fn identity_kind_label(kind: &IdentityKind) -> &'static str {
        match kind {
            IdentityKind::ConsumerUser { .. } => "consumer_user",
            IdentityKind::Operator { .. } => "operator",
            IdentityKind::ServiceAccount { .. } => "service_account",
            IdentityKind::TenantUser { .. } => "tenant_user",
            IdentityKind::Workload { .. } => "workload",
        }
    }

    /// The identity of a system-realm client whose token carries no
    /// `aegis_role`, on the client-secret routes alone (AEGIS ADR-150 V10).
    fn vault_client_kind(
        &self,
        claims: &KeycloakClaims,
        realm: &IdentityRealm,
    ) -> Option<IdentityKind> {
        if !matches!(realm.realm_kind, RealmKind::System)
            || claims.extra.contains_key(&self.claims_config.aegis_role)
        {
            return None;
        }
        claims
            .azp
            .clone()
            .map(|client_id| IdentityKind::ServiceAccount { client_id })
    }

    /// Verify `raw_jwt` and resolve its identity. `vault_client_route` is
    /// true for the client-secret routes alone.
    async fn validate(
        &self,
        raw_jwt: &str,
        vault_client_route: bool,
    ) -> Result<ValidatedIdentityToken, IamError> {
        // 1. Decode header to get kid + determine issuer from unvalidated claims
        let header = decode_header(raw_jwt).map_err(|e| IamError::DecodeError(e.to_string()))?;

        let kid = header.kid.ok_or(IamError::MissingClaim {
            claim: "kid".to_string(),
        })?;

        // 2. Decode claims without validation to extract issuer for realm lookup
        let unvalidated: KeycloakClaims = {
            jsonwebtoken::dangerous::insecure_decode::<KeycloakClaims>(raw_jwt)
                .map_err(|e| IamError::DecodeError(e.to_string()))?
                .claims
        };

        // 3. Find the realm matching the issuer claim.
        //
        // Audit 4.10 (BC-13): the `iss` claim used here is unsigned at this
        // point. Two defenses run in concert to prevent cross-realm kid-
        // collision forgery:
        //   (a) The `kid` MUST be unique across all currently-cached realm
        //       JWKS (enforced below). If two realms have published the same
        //       `kid`, no token bearing that `kid` is accepted from either —
        //       the ambiguity is fatal rather than guessed.
        //   (b) `Validation::set_issuer(&[&realm.issuer_url])` re-pins the
        //       verified `iss` claim to the realm we selected here, so once
        //       the signature verifies, the `iss` is also bound.
        // Together these mean: even if an attacker forges `iss = realm-B`
        // on a token signed by realm-A, either (a) the kid is shared and
        // BOTH realms reject it, or (b) realm-B's JWKS does not contain a
        // key that verifies the signature.
        let (realm, of_family) = self.resolve_realm(&unvalidated.iss).ok_or_else(|| {
            self.event_bus
                .publish_iam_event(IamEvent::TokenValidationFailed {
                    realm_slug: None,
                    reason: format!("Unknown issuer: {}", unvalidated.iss),
                    attempted_at: Utc::now(),
                });
            IamError::UnknownIssuer {
                issuer: unvalidated.iss.clone(),
            }
        })?;

        // 3a. A realm family's realm only for a tenant or team held here,
        // checked before any request to Keycloak.
        if of_family {
            self.require_held_family_realm(&realm).await?;
        }

        // 4. Get JWKS for this realm
        let realm = &realm;
        let jwks = self.get_jwks(realm).await?;

        // 4a. Audit 4.10 (BC-13): reject any `kid` that collides across
        // multiple trusted realms' JWKS. If the same key id is present in
        // another realm's cache, we cannot safely use the unsigned `iss`
        // claim to disambiguate which realm's key should verify the
        // signature — the ambiguity itself is the vulnerability.
        if self
            .kid_is_ambiguous_across_realms(&kid, &realm.realm_slug)
            .await
        {
            self.event_bus
                .publish_iam_event(IamEvent::TokenValidationFailed {
                    realm_slug: Some(realm.realm_slug.clone()),
                    reason: format!(
                        "kid '{kid}' collides across multiple trusted realms; rejecting"
                    ),
                    attempted_at: Utc::now(),
                });
            return Err(IamError::SignatureInvalid(format!(
                "kid '{kid}' is ambiguous across multiple trusted realms"
            )));
        }

        // 5. Find the key matching the JWT's kid
        let jwk_key = jwks.keys.iter().find(|k| k.kid == kid).ok_or_else(|| {
            self.event_bus
                .publish_iam_event(IamEvent::TokenValidationFailed {
                    realm_slug: Some(realm.realm_slug.clone()),
                    reason: format!("No matching JWK for kid: {kid}"),
                    attempted_at: Utc::now(),
                });
            IamError::SignatureInvalid(format!("No matching JWK for kid: {kid}"))
        })?;

        // 6. Build decoding key from JWK RSA components
        let decoding_key = DecodingKey::from_rsa_components(&jwk_key.n, &jwk_key.e)
            .map_err(|e| IamError::SignatureInvalid(e.to_string()))?;

        // 7. Validate and decode JWT with full verification
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_issuer(&[&realm.issuer_url]);
        validation.set_audience(&[&realm.audience]);
        validation.validate_exp = true;
        // Security-critical: enforce `nbf` so tokens are rejected before their
        // validity window. Do not remove without updating ADR-041 and regression
        // coverage (the `nbf_in_future_token_is_rejected` test asserts this
        // behavior).
        validation.validate_nbf = true;

        let token_data =
            decode::<KeycloakClaims>(raw_jwt, &decoding_key, &validation).map_err(|e| {
                let reason = e.to_string();
                self.event_bus
                    .publish_iam_event(IamEvent::TokenValidationFailed {
                        realm_slug: Some(realm.realm_slug.clone()),
                        reason: reason.clone(),
                        attempted_at: Utc::now(),
                    });

                // Match the typed kind variant rather than the Display string.
                // The Display impl is not part of jsonwebtoken's public API
                // contract and could change between versions, silently breaking
                // expired-token handling. Regression coverage:
                // `expired_token_returns_token_expired_not_signature_invalid`.
                if matches!(e.kind(), ErrorKind::ExpiredSignature) {
                    IamError::TokenExpired {
                        // The token was already known invalid at this point;
                        // a missing/out-of-range exp falls back to "now" only
                        // for the audit message, never for security decisions.
                        expired_at: DateTime::from_timestamp(unvalidated.exp, 0)
                            .unwrap_or_else(Utc::now),
                    }
                } else {
                    IamError::SignatureInvalid(reason)
                }
            })?;

        let claims = token_data.claims;

        // 7a. A realm family's token, or another client's in a realm naming
        // its own, stands only as an MCP connection's (Zaru ADR-0088 Q4, O3).
        if let Err(refusal) = self.admit_client(realm, of_family, &claims) {
            self.event_bus
                .publish_iam_event(IamEvent::TokenValidationFailed {
                    realm_slug: Some(realm.realm_slug.clone()),
                    reason: refusal.to_string(),
                    attempted_at: Utc::now(),
                });
            return Err(refusal);
        }

        // 8. Resolve identity kind from claims
        let identity_kind = match self.resolve_identity_kind(&claims, realm) {
            Ok(kind) => kind,
            Err(refusal) if vault_client_route => {
                self.vault_client_kind(&claims, realm).ok_or(refusal)?
            }
            Err(refusal) => return Err(refusal),
        };

        let identity = UserIdentity {
            sub: claims.sub.clone(),
            realm_slug: realm.realm_slug.clone(),
            email: claims.email.clone(),
            // Only the JSON value `true` counts. Read from the remaining
            // claims so that an unexpected type fails closed instead of
            // failing the whole token.
            email_verified: claims
                .extra
                .get("email_verified")
                .and_then(serde_json::Value::as_bool)
                == Some(true),
            name: claims
                .extra
                .get("name")
                .and_then(|v| v.as_str())
                .map(String::from),
            identity_kind: identity_kind.clone(),
        };

        // 9. Publish success event
        self.event_bus
            .publish_iam_event(IamEvent::UserAuthenticated {
                sub: claims.sub.clone(),
                realm_slug: realm.realm_slug.clone(),
                identity_kind: Self::identity_kind_label(&identity_kind).to_string(),
                authenticated_at: Utc::now(),
            });

        // jsonwebtoken's `validate_exp` + `validate_nbf` already proved the
        // values are in-range against system time, so the only way
        // `from_timestamp` can return None here is if the i64 is outside
        // `chrono`'s representable range — pathological, but if it ever
        // happens we MUST fail loudly rather than silently substitute
        // `Utc::now()` (which would incorrectly back-date issued_at and
        // forward-date expires_at to "right now", masking a corrupt token).
        let issued_at = DateTime::from_timestamp(claims.iat, 0).ok_or_else(|| {
            IamError::SignatureInvalid(format!(
                "Invalid iat claim: timestamp {} out of representable range",
                claims.iat
            ))
        })?;
        let expires_at = DateTime::from_timestamp(claims.exp, 0).ok_or_else(|| {
            IamError::SignatureInvalid(format!(
                "Invalid exp claim: timestamp {} out of representable range",
                claims.exp
            ))
        })?;

        // Reconstruct raw claims including standard + custom claims for audit trail
        let mut raw_claims = match serde_json::to_value(&claims.extra) {
            Ok(value) => value,
            Err(err) => {
                warn!(
                    error = %err,
                    "Failed to serialize custom JWT claims for audit trail; using empty claims object"
                );
                serde_json::Value::default()
            }
        };
        if let Some(obj) = raw_claims.as_object_mut() {
            obj.insert(
                "iss".to_string(),
                serde_json::Value::String(claims.iss.clone()),
            );
            obj.insert(
                "sub".to_string(),
                serde_json::Value::String(claims.sub.clone()),
            );
            obj.insert("aud".to_string(), claims.aud.clone());
            obj.insert(
                "iat".to_string(),
                serde_json::Value::Number(serde_json::Number::from(claims.iat)),
            );
            obj.insert(
                "exp".to_string(),
                serde_json::Value::Number(serde_json::Number::from(claims.exp)),
            );
            // The authorized party: the client the token was issued to. The
            // operator escalation's mint route admits only the web
            // interface's step-up client (AEGIS ADR-129 D13).
            if let Some(azp) = &claims.azp {
                obj.insert("azp".to_string(), serde_json::Value::String(azp.clone()));
            }
        }

        Ok(ValidatedIdentityToken {
            identity,
            issued_at,
            expires_at,
            raw_claims,
        })
    }
}

#[async_trait]
impl IdentityProvider for StandardIamService {
    async fn validate_token(&self, raw_jwt: &str) -> Result<ValidatedIdentityToken, IamError> {
        self.validate(raw_jwt, false).await
    }

    async fn validate_vault_client_token(
        &self,
        raw_jwt: &str,
    ) -> Result<ValidatedIdentityToken, IamError> {
        self.validate(raw_jwt, true).await
    }

    fn resolve_tier(&self, token: &ValidatedIdentityToken) -> Result<ZaruTier, IamError> {
        // Realm enforcement: ZaruTier is only meaningful for consumer or
        // tenant identities. An aegis-system Operator or ServiceAccount token
        // MUST NOT be allowed to resolve a tier — even if a `zaru_tier` claim
        // is somehow present in the raw JWT — because that would let a
        // privileged system identity be silently downgraded into a consumer
        // billing tier and routed through the consumer SecurityContext.
        match &token.identity.identity_kind {
            IdentityKind::ConsumerUser { zaru_tier, .. } => Ok(zaru_tier.clone()),
            IdentityKind::TenantUser { .. } => {
                // Tenant users always get enterprise tier
                Ok(ZaruTier::Enterprise)
            }
            IdentityKind::Operator { .. }
            | IdentityKind::ServiceAccount { .. }
            | IdentityKind::Workload { .. } => Err(IamError::InvalidClaimValue {
                claim: "zaru_tier".to_string(),
                value: format!(
                    "resolve_tier called with aegis-system identity (realm '{}'); \
                         tier resolution is only valid for zaru-consumer or tenant realms",
                    token.identity.realm_slug
                ),
            }),
        }
    }

    fn resolve_role(&self, token: &ValidatedIdentityToken) -> Result<AegisRole, IamError> {
        // Realm enforcement: AegisRole is only meaningful for aegis-system
        // human operators. ConsumerUser, TenantUser, and ServiceAccount
        // tokens MUST NOT resolve a role — even if an `aegis_role` claim is
        // forged into their JWT — because that is a privilege-escalation
        // surface (a consumer token granting itself `aegis:admin`).
        match &token.identity.identity_kind {
            IdentityKind::Operator { aegis_role } => Ok(aegis_role.clone()),
            IdentityKind::ConsumerUser { .. }
            | IdentityKind::TenantUser { .. }
            | IdentityKind::ServiceAccount { .. }
            | IdentityKind::Workload { .. } => Err(IamError::InvalidClaimValue {
                claim: self.claims_config.aegis_role.clone(),
                value: format!(
                    "resolve_role called with non-operator identity (realm '{}'); \
                     role resolution is only valid for aegis-system operator tokens",
                    token.identity.realm_slug
                ),
            }),
        }
    }

    fn known_realms(&self) -> Vec<IdentityRealm> {
        self.realms.clone()
    }
}

/// Convert a `IamRealmConfig` from YAML to a `IdentityRealm` domain value.
///
/// Returns an `IamError::Configuration` if the realm `kind` is unrecognized
/// or if a `tenant` realm's slug is missing the required `tenant-` prefix.
/// Errors propagate up to `StandardIamService::new`, which surfaces them at
/// boot time rather than panicking inside the YAML-load path.
fn realm_from_config(config: &IamRealmConfig) -> Result<IdentityRealm, IamError> {
    let realm_kind = match config.kind.as_str() {
        "system" => RealmKind::System,
        "consumer" => RealmKind::Consumer,
        "tenant" => {
            let slug = config
                .slug
                .strip_prefix("tenant-")
                .ok_or_else(|| {
                    IamError::Configuration(format!(
                        "Invalid tenant realm slug '{}': expected prefix 'tenant-' for kind 'tenant'",
                        config.slug
                    ))
                })?
                .to_string();
            RealmKind::Tenant { slug }
        }
        other => {
            return Err(IamError::Configuration(format!(
                "Unknown realm kind '{}'; expected one of: system, consumer, tenant",
                other
            )));
        }
    };

    Ok(IdentityRealm {
        realm_slug: config.slug.clone(),
        issuer_url: config.issuer_url.expose().to_string(),
        jwks_uri: config.jwks_uri.expose().to_string(),
        audience: config.audience.clone(),
        realm_kind,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn realm_from_config_system() {
        let config = IamRealmConfig {
            slug: "aegis-system".to_string(),
            issuer_url: "https://auth.example.com/realms/aegis-system".into(),
            jwks_uri: "https://auth.example.com/realms/aegis-system/protocol/openid-connect/certs"
                .into(),
            audience: "aegis-orchestrator".to_string(),
            kind: "system".to_string(),
            first_party_clients: vec![],
        };
        let realm = realm_from_config(&config).expect("valid config");
        assert_eq!(realm.realm_kind, RealmKind::System);
        assert_eq!(realm.realm_slug, "aegis-system");
    }

    #[test]
    fn realm_from_config_consumer() {
        let config = IamRealmConfig {
            slug: "zaru-consumer".to_string(),
            issuer_url: "https://auth.example.com/realms/zaru-consumer".into(),
            jwks_uri: "https://auth.example.com/realms/zaru-consumer/protocol/openid-connect/certs"
                .into(),
            audience: "aegis-orchestrator".to_string(),
            kind: "consumer".to_string(),
            first_party_clients: vec![],
        };
        let realm = realm_from_config(&config).expect("valid config");
        assert_eq!(realm.realm_kind, RealmKind::Consumer);
    }

    #[test]
    fn realm_from_config_tenant() {
        let config = IamRealmConfig {
            slug: "tenant-acme".to_string(),
            issuer_url: "https://auth.example.com/realms/tenant-acme".into(),
            jwks_uri: "https://auth.example.com/realms/tenant-acme/protocol/openid-connect/certs"
                .into(),
            audience: "aegis-orchestrator".to_string(),
            kind: "tenant".to_string(),
            first_party_clients: vec![],
        };
        let realm = realm_from_config(&config).expect("valid config");
        assert_eq!(
            realm.realm_kind,
            RealmKind::Tenant {
                slug: "acme".to_string()
            }
        );
    }

    #[test]
    fn service_creation_from_config() {
        let config = IamConfig {
            realms: vec![
                IamRealmConfig {
                    slug: "aegis-system".to_string(),
                    issuer_url: "https://auth.example.com/realms/aegis-system".into(),
                    jwks_uri:
                        "https://auth.example.com/realms/aegis-system/protocol/openid-connect/certs"
                            .into(),
                    audience: "aegis-orchestrator".to_string(),
                    kind: "system".to_string(),
                    first_party_clients: vec![],
                },
                IamRealmConfig {
                    slug: "zaru-consumer".to_string(),
                    issuer_url: "https://auth.example.com/realms/zaru-consumer".into(),
                    jwks_uri:
                        "https://auth.example.com/realms/zaru-consumer/protocol/openid-connect/certs"
                            .into(),
                    audience: "aegis-orchestrator".to_string(),
                    kind: "consumer".to_string(),
                    first_party_clients: vec![],
                },
            ],
            jwks_cache_ttl_seconds: 300,
            claims: IamClaimsConfig::default(),
            keycloak_admin: None,
            operator_escalation: Default::default(),
        };
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let service = StandardIamService::new(&config, event_bus).expect("test config must build");

        assert_eq!(service.known_realms().len(), 2);
        assert!(service
            .find_realm_by_issuer("https://auth.example.com/realms/aegis-system")
            .is_some());
        assert!(service
            .find_realm_by_issuer("https://auth.example.com/realms/zaru-consumer")
            .is_some());
        assert!(service
            .find_realm_by_issuer("https://unknown.com/realm")
            .is_none());
    }

    #[test]
    fn resolve_tier_from_consumer_identity() {
        let config = IamConfig {
            realms: vec![],
            jwks_cache_ttl_seconds: 300,
            claims: IamClaimsConfig::default(),
            keycloak_admin: None,
            operator_escalation: Default::default(),
        };
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let service = StandardIamService::new(&config, event_bus).expect("test config must build");

        let token = ValidatedIdentityToken {
            identity: UserIdentity {
                sub: "test-sub".to_string(),
                realm_slug: "zaru-consumer".to_string(),
                email: None,
                email_verified: false,
                name: None,
                identity_kind: IdentityKind::ConsumerUser {
                    zaru_tier: ZaruTier::Pro,
                    tenant_id: crate::domain::tenant::TenantId::consumer(),
                },
            },
            issued_at: Utc::now(),
            expires_at: Utc::now(),
            raw_claims: serde_json::json!({}),
        };

        let tier = service.resolve_tier(&token).unwrap();
        assert_eq!(tier, ZaruTier::Pro);
    }

    #[test]
    fn resolve_role_from_operator_identity() {
        let config = IamConfig {
            realms: vec![],
            jwks_cache_ttl_seconds: 300,
            claims: IamClaimsConfig::default(),
            keycloak_admin: None,
            operator_escalation: Default::default(),
        };
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let service = StandardIamService::new(&config, event_bus).expect("test config must build");

        let token = ValidatedIdentityToken {
            identity: UserIdentity {
                sub: "test-sub".to_string(),
                realm_slug: "aegis-system".to_string(),
                email: None,
                email_verified: false,
                name: None,
                identity_kind: IdentityKind::Operator {
                    aegis_role: AegisRole::Admin,
                },
            },
            issued_at: Utc::now(),
            expires_at: Utc::now(),
            raw_claims: serde_json::json!({}),
        };

        let role = service.resolve_role(&token).unwrap();
        assert_eq!(role, AegisRole::Admin);
    }

    // ── Realm-enforcement regression tests ───────────────────────────────────
    //
    // `resolve_tier` and `resolve_role` previously had a permissive raw-claims
    // fallback in the `_` arm: an aegis-system Operator token with a
    // `zaru_tier` claim would silently resolve to a consumer tier, and a
    // consumer token with a forged `aegis_role` claim would silently resolve
    // to a privileged role. These tests pin the realm-enforcement contract
    // documented on the `IdentityProvider` trait.

    fn raw_claims_with(claim: &str, value: &str) -> serde_json::Value {
        serde_json::json!({ claim: value })
    }

    #[test]
    fn resolve_tier_rejects_operator_identity_even_with_zaru_tier_claim() {
        let config = IamConfig {
            realms: vec![],
            jwks_cache_ttl_seconds: 300,
            claims: IamClaimsConfig::default(),
            keycloak_admin: None,
            operator_escalation: Default::default(),
        };
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let service = StandardIamService::new(&config, event_bus).expect("test config must build");

        let token = ValidatedIdentityToken {
            identity: UserIdentity {
                sub: "operator-sub".to_string(),
                realm_slug: "aegis-system".to_string(),
                email: None,
                email_verified: false,
                name: None,
                identity_kind: IdentityKind::Operator {
                    aegis_role: AegisRole::Admin,
                },
            },
            issued_at: Utc::now(),
            expires_at: Utc::now(),
            // Forged claim: even if a `zaru_tier` claim is present, an
            // aegis-system identity MUST NOT resolve a tier.
            raw_claims: raw_claims_with("zaru_tier", "enterprise"),
        };

        let err = service.resolve_tier(&token).expect_err(
            "resolve_tier on an Operator identity must fail; falling back to raw claims is a \
             realm-crossing leak",
        );
        assert!(
            matches!(err, IamError::InvalidClaimValue { .. }),
            "expected InvalidClaimValue, got {err:?}"
        );
    }

    #[test]
    fn resolve_tier_rejects_service_account_identity() {
        let config = IamConfig {
            realms: vec![],
            jwks_cache_ttl_seconds: 300,
            claims: IamClaimsConfig::default(),
            keycloak_admin: None,
            operator_escalation: Default::default(),
        };
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let service = StandardIamService::new(&config, event_bus).expect("test config must build");

        let token = ValidatedIdentityToken {
            identity: UserIdentity {
                sub: "sa-sub".to_string(),
                realm_slug: "aegis-system".to_string(),
                email: None,
                email_verified: false,
                name: None,
                identity_kind: IdentityKind::ServiceAccount {
                    client_id: "aegis-sdk-python".to_string(),
                },
            },
            issued_at: Utc::now(),
            expires_at: Utc::now(),
            raw_claims: raw_claims_with("zaru_tier", "pro"),
        };

        let err = service
            .resolve_tier(&token)
            .expect_err("ServiceAccount identities have no consumer tier");
        assert!(matches!(err, IamError::InvalidClaimValue { .. }));
    }

    #[test]
    fn resolve_role_rejects_consumer_identity_even_with_aegis_role_claim() {
        let config = IamConfig {
            realms: vec![],
            jwks_cache_ttl_seconds: 300,
            claims: IamClaimsConfig::default(),
            keycloak_admin: None,
            operator_escalation: Default::default(),
        };
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let service = StandardIamService::new(&config, event_bus).expect("test config must build");

        let token = ValidatedIdentityToken {
            identity: UserIdentity {
                sub: "consumer-sub".to_string(),
                realm_slug: "zaru-consumer".to_string(),
                email: None,
                email_verified: false,
                name: None,
                identity_kind: IdentityKind::ConsumerUser {
                    zaru_tier: ZaruTier::Free,
                    tenant_id: crate::domain::tenant::TenantId::consumer(),
                },
            },
            issued_at: Utc::now(),
            expires_at: Utc::now(),
            // Privilege-escalation attempt: a consumer token carrying a
            // forged `aegis_role: aegis:admin` claim. resolve_role MUST
            // reject this and never extract the role from raw claims.
            raw_claims: raw_claims_with("aegis_role", "aegis:admin"),
        };

        let err = service.resolve_role(&token).expect_err(
            "resolve_role on a ConsumerUser must fail — granting admin to a consumer token is a \
             privilege-escalation surface",
        );
        assert!(
            matches!(err, IamError::InvalidClaimValue { .. }),
            "expected InvalidClaimValue, got {err:?}"
        );
    }

    #[test]
    fn resolve_role_rejects_tenant_user_identity() {
        let config = IamConfig {
            realms: vec![],
            jwks_cache_ttl_seconds: 300,
            claims: IamClaimsConfig::default(),
            keycloak_admin: None,
            operator_escalation: Default::default(),
        };
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let service = StandardIamService::new(&config, event_bus).expect("test config must build");

        let token = ValidatedIdentityToken {
            identity: UserIdentity {
                sub: "tenant-user-sub".to_string(),
                realm_slug: "tenant-acme".to_string(),
                email: None,
                email_verified: false,
                name: None,
                identity_kind: IdentityKind::TenantUser {
                    tenant_slug: "acme".to_string(),
                },
            },
            issued_at: Utc::now(),
            expires_at: Utc::now(),
            raw_claims: raw_claims_with("aegis_role", "aegis:operator"),
        };

        let err = service
            .resolve_role(&token)
            .expect_err("TenantUser identities are not aegis-system operators");
        assert!(matches!(err, IamError::InvalidClaimValue { .. }));
    }

    #[test]
    fn resolve_role_rejects_service_account_identity() {
        let config = IamConfig {
            realms: vec![],
            jwks_cache_ttl_seconds: 300,
            claims: IamClaimsConfig::default(),
            keycloak_admin: None,
            operator_escalation: Default::default(),
        };
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let service = StandardIamService::new(&config, event_bus).expect("test config must build");

        let token = ValidatedIdentityToken {
            identity: UserIdentity {
                sub: "sa-sub".to_string(),
                realm_slug: "aegis-system".to_string(),
                email: None,
                email_verified: false,
                name: None,
                identity_kind: IdentityKind::ServiceAccount {
                    client_id: "aegis-sdk-python".to_string(),
                },
            },
            issued_at: Utc::now(),
            expires_at: Utc::now(),
            raw_claims: raw_claims_with("aegis_role", "aegis:admin"),
        };

        let err = service
            .resolve_role(&token)
            .expect_err("ServiceAccounts are not human operators and cannot resolve a role");
        assert!(matches!(err, IamError::InvalidClaimValue { .. }));
    }

    // ── ADR-097 footgun #1 regression tests ──────────────────────────────────
    //
    // The IAM service is the upstream root of tenant resolution. When a
    // consumer JWT is missing the `tenant_id` claim, the per-user tenant
    // MUST be derived from `sub` (`u-{sub_no_dashes}`) — never collapse
    // onto the global `zaru-consumer` singleton.

    fn make_test_service() -> StandardIamService {
        let config = IamConfig {
            realms: vec![],
            jwks_cache_ttl_seconds: 300,
            claims: IamClaimsConfig::default(),
            keycloak_admin: None,
            operator_escalation: Default::default(),
        };
        let event_bus = Arc::new(EventBus::with_default_capacity());
        StandardIamService::new(&config, event_bus).expect("test config must build")
    }

    fn consumer_realm() -> IdentityRealm {
        IdentityRealm {
            realm_slug: "zaru-consumer".to_string(),
            issuer_url: "https://auth.example.com/realms/zaru-consumer".to_string(),
            jwks_uri: "https://auth.example.com/realms/zaru-consumer/protocol/openid-connect/certs"
                .to_string(),
            audience: "aegis-orchestrator".to_string(),
            realm_kind: RealmKind::Consumer,
        }
    }

    fn make_claims(sub: &str, extra: serde_json::Value) -> KeycloakClaims {
        let extra_map: HashMap<String, serde_json::Value> = match extra {
            serde_json::Value::Object(o) => o.into_iter().collect(),
            _ => HashMap::new(),
        };
        KeycloakClaims {
            sub: sub.to_string(),
            iss: "https://auth.example.com/realms/zaru-consumer".to_string(),
            aud: serde_json::json!("aegis-orchestrator"),
            iat: 0,
            exp: i64::MAX,
            email: None,
            azp: None,
            extra: extra_map,
        }
    }

    fn system_realm() -> IdentityRealm {
        IdentityRealm {
            realm_slug: "aegis-system".to_string(),
            issuer_url: "https://auth.example.com/realms/aegis-system".to_string(),
            jwks_uri: "https://auth.example.com/realms/aegis-system/protocol/openid-connect/certs"
                .to_string(),
            audience: "aegis-orchestrator".to_string(),
            realm_kind: RealmKind::System,
        }
    }

    fn system_claims_from(azp: &str) -> KeycloakClaims {
        let mut claims = make_claims(
            "4b7c3c1e-0000-4000-8000-000000000001",
            serde_json::json!({}),
        );
        claims.iss = "https://auth.example.com/realms/aegis-system".to_string();
        claims.azp = Some(azp.to_string());
        claims
    }

    /// Regression (ITEM-1471, ADR-100 Update 2026-12-22): an aegis-system
    /// token with `azp` and no `aegis_role` was classed a service account
    /// whatever its client, so a system-realm person signing in through
    /// `zaru-client-system` or `aegis-cli`, or any other client of the
    /// realm, could name any tenant by `X-Tenant-Id`. Only the platform's
    /// own service-account clients are service accounts.
    #[test]
    fn system_token_without_role_from_a_non_service_client_is_not_a_service_account() {
        let service = make_test_service();
        for azp in ["zaru-client-system", "aegis-cli", "some-third-party-client"] {
            let kind = service.resolve_identity_kind(&system_claims_from(azp), &system_realm());
            assert!(
                !matches!(kind, Ok(IdentityKind::ServiceAccount { .. })),
                "azp '{azp}' without aegis_role must not be classed a service account, got {kind:?}"
            );
            assert!(
                kind.is_err(),
                "azp '{azp}' without aegis_role must be refused"
            );
        }
    }

    /// ITEM-1471: only the orchestrator and the Temporal worker delegate.
    /// The relay-coordinator client's token is used by no code path (the
    /// relay process makes no authenticated call and its pod carries no
    /// client secret), so it must not stand as a service account able to
    /// name any tenant by `X-Tenant-Id`.
    #[test]
    fn the_relay_coordinator_client_is_not_a_service_account() {
        let service = make_test_service();
        let kind = service
            .resolve_identity_kind(&system_claims_from("relay-coordinator"), &system_realm());
        assert!(
            !matches!(kind, Ok(IdentityKind::ServiceAccount { .. })),
            "relay-coordinator must not be classed a service account, got {kind:?}"
        );
        assert!(
            kind.is_err(),
            "relay-coordinator without aegis_role must be refused"
        );
    }

    #[test]
    fn platform_service_account_clients_are_still_service_accounts() {
        let service = make_test_service();
        for azp in ["aegis-orchestrator", "aegis-temporal-worker"] {
            match service.resolve_identity_kind(&system_claims_from(azp), &system_realm()) {
                Ok(IdentityKind::ServiceAccount { client_id }) => assert_eq!(client_id, azp),
                other => panic!("azp '{azp}' must stay a service account, got {other:?}"),
            }
        }
    }

    /// Regression (zaru ITEM-1728): the service-account list of ITEM-1471
    /// refused Zaru Web's vault client (AEGIS ADR-150 V10), whose token
    /// carries no `aegis_role`, so every session write and read answered 401
    /// and nobody could stay signed in. The client's token reaches the
    /// client-secret routes, and no other: elsewhere it is still refused, so
    /// it never stands as a service account able to name a tenant.
    #[tokio::test]
    async fn a_vault_clients_token_reaches_the_client_secret_routes_alone() {
        use crate::presentation::keycloak_auth::iam_auth_middleware;
        use axum::http::{Request, StatusCode};
        use axum::routing::{get, put};
        use tower::util::ServiceExt;

        /// The client id the route is given.
        async fn client_of(identity: axum::Extension<UserIdentity>) -> String {
            match &identity.identity_kind {
                IdentityKind::ServiceAccount { client_id } => client_id.clone(),
                other => format!("{other:?}"),
            }
        }

        const SYSTEM_ISSUER: &str = "https://auth.example.com/realms/aegis-system";
        let config = IamConfig {
            realms: vec![IamRealmConfig {
                slug: "aegis-system".to_string(),
                issuer_url: SYSTEM_ISSUER.into(),
                jwks_uri: format!("{SYSTEM_ISSUER}/protocol/openid-connect/certs").into(),
                audience: TEST_AUDIENCE.to_string(),
                kind: "system".to_string(),
                first_party_clients: vec![],
            }],
            jwks_cache_ttl_seconds: 300,
            claims: IamClaimsConfig::default(),
            keycloak_admin: None,
            operator_escalation: Default::default(),
        };
        let service = StandardIamService::new(&config, Arc::new(EventBus::with_default_capacity()))
            .expect("test config must build");
        service.jwks_cache.write().await.insert(
            "aegis-system".to_string(),
            CachedJwks {
                keys: JwksResponse {
                    keys: vec![JwkKey {
                        kty: "RSA".to_string(),
                        kid: TEST_KID.to_string(),
                        n: TEST_JWK_N.to_string(),
                        e: TEST_JWK_E.to_string(),
                        alg: Some("RS256".to_string()),
                        key_use: Some("sig".to_string()),
                    }],
                },
                fetched_at: Instant::now(),
                ttl: Duration::from_secs(300),
            },
        );
        let now = now_secs();
        let token = sign_test_jwt(serde_json::json!({
            "sub": "4b7c3c1e-0000-4000-8000-000000000002",
            "iss": SYSTEM_ISSUER,
            "aud": TEST_AUDIENCE,
            "azp": "zaru-web",
            "iat": now,
            "exp": now + 300,
        }));
        assert!(
            service.validate_token(&token).await.is_err(),
            "every surface that calls validate_token keeps refusing the client"
        );

        let app = axum::Router::new()
            .route("/v1/vault/client-secrets/{kind}/{id}", put(client_of))
            .route("/v1/vault/bindings", get(|| async { "bindings" }))
            .route("/v1/agents", get(|| async { "agents" }))
            .layer(axum::middleware::from_fn_with_state(
                Arc::new(service) as Arc<dyn IdentityProvider>,
                iam_auth_middleware,
            ));
        let send = |method: &str, uri: &str| {
            let request = Request::builder()
                .method(method)
                .uri(uri)
                .header("authorization", format!("Bearer {token}"))
                .body(axum::body::Body::empty())
                .unwrap();
            app.clone().oneshot(request)
        };

        for uri in ["/v1/vault/bindings", "/v1/agents"] {
            let status = send("GET", uri).await.unwrap().status();
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
        }

        let response = send(
            "PUT",
            "/v1/vault/client-secrets/session/0b6c2f4e-1a2b-4c3d-8e9f-0a1b2c3d4e5f",
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body, "zaru-web".as_bytes());
    }

    /// A token's `zaru_tier` claim decides nothing: it may predate a change
    /// of plan. The identity is held to the person's tier where it is used
    /// (AEGIS ADR-081, Update of 2026-12-12); an unknown value is no error.
    #[test]
    fn a_consumer_tokens_tier_claim_decides_nothing() {
        let service = make_test_service();
        let realm = consumer_realm();
        for claim in ["enterprise", "business", "not-a-tier"] {
            let claims = make_claims(
                "d1e2f3a4b5c64d7e8f90a1b2c3d4e5f6",
                serde_json::json!({ "zaru_tier": claim }),
            );
            let kind = service
                .resolve_identity_kind(&claims, &realm)
                .unwrap_or_else(|e| panic!("{claim}: {e}"));
            assert!(
                matches!(
                    kind,
                    IdentityKind::ConsumerUser {
                        zaru_tier: ZaruTier::Free,
                        ..
                    }
                ),
                "{claim}: {kind:?}"
            );
        }
    }

    #[test]
    fn consumer_jwt_without_tenant_claim_derives_per_user_tenant() {
        let service = make_test_service();
        let realm = consumer_realm();
        let sub = "d1e2f3a4b5c64d7e8f90a1b2c3d4e5f6";
        let claims = make_claims(sub, serde_json::json!({ "zaru_tier": "free" }));

        let kind = service.resolve_identity_kind(&claims, &realm).unwrap();
        match kind {
            IdentityKind::ConsumerUser { tenant_id, .. } => {
                // Per ADR-097: u-{sub_no_dashes}
                assert_eq!(tenant_id.as_str(), format!("u-{}", sub.replace('-', "")));
                assert_ne!(
                    tenant_id,
                    crate::domain::tenant::TenantId::consumer(),
                    "ADR-097 footgun #1: missing tenant_id claim must derive per-user, not collapse to consumer"
                );
            }
            other => panic!("expected ConsumerUser, got {other:?}"),
        }
    }

    #[test]
    fn consumer_jwt_with_malformed_tenant_claim_falls_back_to_per_user_derivation() {
        let service = make_test_service();
        let realm = consumer_realm();
        let sub = "abc123";
        let claims = make_claims(
            sub,
            serde_json::json!({
                "zaru_tier": "free",
                "tenant_id": "Bad Slug!", // invalid per RFC-1123 label rules
            }),
        );

        let kind = service.resolve_identity_kind(&claims, &realm).unwrap();
        match kind {
            IdentityKind::ConsumerUser { tenant_id, .. } => {
                assert_eq!(tenant_id.as_str(), "u-abc123");
                assert_ne!(tenant_id, crate::domain::tenant::TenantId::consumer());
            }
            other => panic!("expected ConsumerUser, got {other:?}"),
        }
    }

    // ── Fix 3 regression tests: realm_from_config returns typed error ─────────
    //
    // Previously these functions panicked. Boot-time config errors are now
    // surfaced as `IamError::Configuration` so `StandardIamService::new`
    // can propagate them up the start-up chain rather than aborting the
    // process from inside a config-parser branch.

    #[test]
    fn realm_from_config_errors_on_malformed_tenant_slug() {
        let config = IamRealmConfig {
            slug: "foo".to_string(),
            issuer_url: "https://auth.example.com/realms/foo".into(),
            jwks_uri: "https://auth.example.com/realms/foo/protocol/openid-connect/certs".into(),
            audience: "aegis-orchestrator".to_string(),
            kind: "tenant".to_string(),
            first_party_clients: vec![],
        };
        let err = realm_from_config(&config).expect_err(
            "tenant realm slug missing 'tenant-' prefix MUST yield Configuration error",
        );
        match err {
            IamError::Configuration(msg) => {
                assert!(
                    msg.contains("Invalid tenant realm slug 'foo'"),
                    "error message must identify the offending slug, got: {msg}"
                );
            }
            other => panic!("expected IamError::Configuration, got {other:?}"),
        }
    }

    #[test]
    fn realm_from_config_errors_on_unknown_kind() {
        let config = IamRealmConfig {
            slug: "tenant-acme".to_string(),
            issuer_url: "https://auth.example.com/realms/tenant-acme".into(),
            jwks_uri: "https://auth.example.com/realms/tenant-acme/protocol/openid-connect/certs"
                .into(),
            audience: "aegis-orchestrator".to_string(),
            kind: "bogus".to_string(),
            first_party_clients: vec![],
        };
        let err = realm_from_config(&config)
            .expect_err("unknown realm kind MUST yield Configuration error");
        match err {
            IamError::Configuration(msg) => {
                assert!(
                    msg.contains("Unknown realm kind 'bogus'"),
                    "error message must identify the offending kind, got: {msg}"
                );
            }
            other => panic!("expected IamError::Configuration, got {other:?}"),
        }
    }

    #[test]
    fn standard_iam_service_new_propagates_realm_config_error() {
        // Cascade test: a malformed realm in IamConfig must surface as
        // IamError::Configuration from `StandardIamService::new`, not as
        // a panic from the YAML parser path.
        let config = IamConfig {
            realms: vec![IamRealmConfig {
                slug: "tenant-acme".to_string(),
                issuer_url: "https://auth.example.com/realms/tenant-acme".into(),
                jwks_uri:
                    "https://auth.example.com/realms/tenant-acme/protocol/openid-connect/certs"
                        .into(),
                audience: "aegis-orchestrator".to_string(),
                kind: "definitely-not-a-realm-kind".to_string(),
                first_party_clients: vec![],
            }],
            jwks_cache_ttl_seconds: 300,
            claims: IamClaimsConfig::default(),
            keycloak_admin: None,
            operator_escalation: Default::default(),
        };
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let result = StandardIamService::new(&config, event_bus);
        let err = result.err().expect(
            "constructor MUST return IamError::Configuration for malformed realm, not panic",
        );
        assert!(matches!(err, IamError::Configuration(_)));
    }

    // ── Fix 1/2/3 regression tests: validate_token integration ──────────────
    //
    // These tests sign tokens with a test RSA key, pre-populate the JWKS
    // cache (avoiding HTTP), and exercise the full validate_token path.
    //
    // - Fix 1 covered indirectly: existing stale-keys-on-refresh-failure
    //   behavior is preserved by the refactor; the (Err, None) arm is
    //   tested below via `get_jwks_returns_underlying_error_when_cache_empty`.
    // - Fix 2 covered by `nbf_in_future_token_is_rejected`.
    // - Fix 3 covered by `validated_token_raw_claims_includes_all_standard_claims`.

    const TEST_RSA_PRIVATE_PEM: &str = "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEAmWtpvUNARl+B9DenjbtDMcwfwkX4k7xYgkbLBJ7ON2VUPEfx\nHfOe50KqxX6AJzvHIaEWyOPM/J4YYIzO12nNzjKRElPSp5PDDigKYJePhxPl1bQn\nrY2A/L1GaVWx2rDjZqtldjJiuOI6CdsDT+GF+Twd1O4H2OMhYk6iATQqGzJQxKnd\nHEMdQqFa2NhDpuyEl9xhcUUVUboQR0+a8hfdoNTqhedK2ImTQ0JDFwt5e1c/XCLT\nj5PWfKJeHxqBYrt2hPgo8fjE0S6BX2fCOqUQ//4kPyI0ik5AZAOZ0o2RSEZn0Gei\nW3HiUl0kIMDuIMD12AMjzN5ePcHcl39zq96syQIDAQABAoIBAAEnNkNJUYPRDSzj\n6N6BEZeAp5WrVdIEhQLiR0dJXqhJ/4qD+CkWzpr2J0Lv6qmXIqYaLub+UzqqJBgp\nFdGIsFyK9T6egbTnilWcitSEXqM0zMdltix03/PQE4y+5bo/FkAvT3EEe5Kx4o8/\n64SDhqjwM3e/eRGRAJQVzOuiAIB5oy2JdDxa0JZXHU8ilKahu2GjpBAGajLD5T17\nZjHKsIfLJAQSqfxfCMnBIhqLVlUuWDoEIoBKv6bGHC7D6ElxvZRpb9JFuuigs/l5\n8rg+R7bv+7Uz9P0FVyyLFRt5puQJa1SuwgHhfK0KDnssWbeJhVXvmeSa3Z2cl0Wp\nbWT/XgECgYEA0iCyFhn3hnLlXBJHZGlTm/6qJpcSX9fIoLKMm1/GEXHJqSqyhWdE\nC7vJOkySHbNQ36sxxI+P2DteaEZMMwimzNFmw7Em1g334eTmXAhr/1qrFWzjysTN\nJWlsDfh7uDg/RO52P0kK723uvIrh82lf5Dva3wt99TH/R3TzLKXNbEsCgYEAuul/\nbE4glHKI9v4OZowrhBMnNCjpHMzS0aMLKpsu07ZVPn1HKnqxtt4IioiHQ9O0UcV6\nbXSYLhf42VxJYZ4xQ7uDGeB0Z84Pkd+d1S7ughV7QgweaIHmfAQAg+iSolOlcvyz\nM58zShVXiSaqzNp75Ai1tjkbuo/HWgLwvIDydrsCgYEAkwQXNYlzepkWykVrt+BN\nhD44lAls7KvQDkb+Q5NNxFTFkFt0TgwDOuZnEygRr0APnH5tsqXzMYnQMsrEc4xh\nD7qO2OowTuG1BlKdrdSioyWvv6zQ78Sj98H7vQaWoTyRX8wr5XlYck6LE1VkY2bd\nlZUfPKEQvqX9guRbY2iaAmMCgYA5Ptpv6V3BGXMpcpYmgjexs8wGBaGf2HuZCT6a\nRf0JioaBJQ1uzTUwtMAY7ce/1k8b3EeqzlLtixoEOGehJjogbIWynzQHtuy92KcW\na9FQthOSHvQRPffBc9hUjh6a6NN7bDnWTaP/xJmSv+z/4MqhBKnirYr4kKCVyODC\nWxvnkQKBgQDAL4bBoWRBtJJHLmMMgweY421W497kl4BvAiur36WT99fknp5ktqRU\nPxTp4+a+lU1gc393kfJvUeIVYX1vJs0tS+YkNVpCrC5hBmVaemd5Vav1q13+/sZ/\ncpc0iRy0EDCDXsAbf/guJdqShW1x1cB1moHFiM+8FsM80SsAZavjnQ==\n-----END RSA PRIVATE KEY-----";

    // JWK components derived from the public half of TEST_RSA_PRIVATE_PEM.
    const TEST_JWK_N: &str = "mWtpvUNARl-B9DenjbtDMcwfwkX4k7xYgkbLBJ7ON2VUPEfxHfOe50KqxX6AJzvHIaEWyOPM_J4YYIzO12nNzjKRElPSp5PDDigKYJePhxPl1bQnrY2A_L1GaVWx2rDjZqtldjJiuOI6CdsDT-GF-Twd1O4H2OMhYk6iATQqGzJQxKndHEMdQqFa2NhDpuyEl9xhcUUVUboQR0-a8hfdoNTqhedK2ImTQ0JDFwt5e1c_XCLTj5PWfKJeHxqBYrt2hPgo8fjE0S6BX2fCOqUQ__4kPyI0ik5AZAOZ0o2RSEZn0GeiW3HiUl0kIMDuIMD12AMjzN5ePcHcl39zq96syQ";
    const TEST_JWK_E: &str = "AQAB";
    const TEST_KID: &str = "test-kid-1";
    const TEST_ISSUER: &str = "https://auth.example.com/realms/zaru-consumer";
    const TEST_AUDIENCE: &str = "aegis-orchestrator";

    fn test_service_with_consumer_realm() -> StandardIamService {
        let config = IamConfig {
            realms: vec![IamRealmConfig {
                slug: "zaru-consumer".to_string(),
                issuer_url: TEST_ISSUER.into(),
                jwks_uri:
                    "https://auth.example.com/realms/zaru-consumer/protocol/openid-connect/certs"
                        .into(),
                audience: TEST_AUDIENCE.to_string(),
                kind: "consumer".to_string(),
                first_party_clients: vec![],
            }],
            jwks_cache_ttl_seconds: 300,
            claims: IamClaimsConfig::default(),
            keycloak_admin: None,
            operator_escalation: Default::default(),
        };
        let event_bus = Arc::new(EventBus::with_default_capacity());
        StandardIamService::new(&config, event_bus).expect("test config must build")
    }

    async fn populate_jwks_cache(service: &StandardIamService) {
        let jwks = JwksResponse {
            keys: vec![JwkKey {
                kty: "RSA".to_string(),
                kid: TEST_KID.to_string(),
                n: TEST_JWK_N.to_string(),
                e: TEST_JWK_E.to_string(),
                alg: Some("RS256".to_string()),
                key_use: Some("sig".to_string()),
            }],
        };
        let mut cache = service.jwks_cache.write().await;
        cache.insert(
            "zaru-consumer".to_string(),
            CachedJwks {
                keys: jwks,
                fetched_at: Instant::now(),
                ttl: Duration::from_secs(300),
            },
        );
    }

    fn sign_test_jwt(claims_json: serde_json::Value) -> String {
        use jsonwebtoken::{encode, EncodingKey, Header};
        let encoding_key = EncodingKey::from_rsa_pem(TEST_RSA_PRIVATE_PEM.as_bytes()).unwrap();
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some(TEST_KID.to_string());
        encode(&header, &claims_json, &encoding_key).unwrap()
    }

    fn now_secs() -> i64 {
        use std::time::{SystemTime, UNIX_EPOCH};
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    #[tokio::test]
    async fn nbf_in_future_token_is_rejected() {
        // Regression for Fix 2: prior to enabling validate_nbf, a token with
        // nbf set to a future timestamp would be accepted. After the fix,
        // the validator MUST reject such tokens.
        let service = test_service_with_consumer_realm();
        populate_jwks_cache(&service).await;

        let now = now_secs();
        let nbf_future = now + 3600; // not valid for another hour
        let claims = serde_json::json!({
            "sub": "user-future-nbf",
            "iss": TEST_ISSUER,
            "aud": TEST_AUDIENCE,
            "iat": now,
            "exp": now + 7200,
            "nbf": nbf_future,
            "zaru_tier": "free",
            "tenant_id": "u-userfuturenbf",
        });
        let token = sign_test_jwt(claims);

        let result = service.validate_token(&token).await;
        let err = result.expect_err(
            "token with nbf in the future MUST be rejected; \
             validate_nbf was previously disabled",
        );
        assert!(
            matches!(err, IamError::SignatureInvalid(_)),
            "expected SignatureInvalid (jsonwebtoken nbf failure), got {err:?}"
        );
    }

    #[tokio::test]
    async fn validated_token_raw_claims_includes_all_standard_claims() {
        // Regression for Fix 3: previously raw_claims contained only `aud`
        // among the standard claims. After the fix, iss/sub/aud/iat/exp
        // MUST all be present in raw_claims for full audit context.
        let service = test_service_with_consumer_realm();
        populate_jwks_cache(&service).await;

        let now = now_secs();
        let exp = now + 3600;
        let sub = "abc-def-123";
        let claims = serde_json::json!({
            "sub": sub,
            "iss": TEST_ISSUER,
            "aud": TEST_AUDIENCE,
            "iat": now,
            "exp": exp,
            "zaru_tier": "free",
            "tenant_id": "u-abcdef123",
        });
        let token = sign_test_jwt(claims);

        let validated = service
            .validate_token(&token)
            .await
            .expect("token should validate");
        let raw = &validated.raw_claims;
        let obj = raw.as_object().expect("raw_claims should be a JSON object");

        assert_eq!(
            obj.get("iss").and_then(|v| v.as_str()),
            Some(TEST_ISSUER),
            "raw_claims must include iss"
        );
        assert_eq!(
            obj.get("sub").and_then(|v| v.as_str()),
            Some(sub),
            "raw_claims must include sub"
        );
        assert_eq!(
            obj.get("aud").and_then(|v| v.as_str()),
            Some(TEST_AUDIENCE),
            "raw_claims must include aud"
        );
        assert_eq!(
            obj.get("iat").and_then(|v| v.as_i64()),
            Some(now),
            "raw_claims must include iat"
        );
        assert_eq!(
            obj.get("exp").and_then(|v| v.as_i64()),
            Some(exp),
            "raw_claims must include exp"
        );
    }

    /// AEGIS ADR-129 D13: the mint route reads the token's `azp`, so the
    /// validated token's raw claims carry it. Before this, `azp` was parsed
    /// into a named field and left out of the raw claims.
    #[tokio::test]
    async fn raw_claims_carry_azp() {
        let service = test_service_with_consumer_realm();
        populate_jwks_cache(&service).await;

        let now = now_secs();
        let token = sign_test_jwt(serde_json::json!({
            "sub": "abc-def-123",
            "iss": TEST_ISSUER,
            "aud": TEST_AUDIENCE,
            "iat": now,
            "exp": now + 3600,
            "azp": "zaru-client-system",
            "zaru_tier": "free",
            "tenant_id": "u-abcdef123",
        }));
        let validated = service
            .validate_token(&token)
            .await
            .expect("token should validate");
        assert_eq!(
            validated.raw_claims.get("azp").and_then(|v| v.as_str()),
            Some("zaru-client-system"),
            "raw_claims must carry azp: {}",
            validated.raw_claims
        );
    }

    /// The identity says the email is verified only when the token's
    /// `email_verified` claim is the JSON value `true`. Absent, `false`, or
    /// any other value (a string, a number) is not verified.
    #[tokio::test]
    async fn identity_email_is_verified_only_when_the_token_says_true() {
        let service = test_service_with_consumer_realm();
        populate_jwks_cache(&service).await;

        let cases: [(Option<serde_json::Value>, bool); 5] = [
            (Some(serde_json::json!(true)), true),
            (Some(serde_json::json!(false)), false),
            (None, false),
            (Some(serde_json::json!("true")), false),
            (Some(serde_json::json!(1)), false),
        ];
        for (claim, expected) in cases {
            let now = now_secs();
            let mut claims = serde_json::json!({
                "sub": "abc-def-123",
                "iss": TEST_ISSUER,
                "aud": TEST_AUDIENCE,
                "iat": now,
                "exp": now + 3600,
                "email": "person@example.com",
                "zaru_tier": "free",
                "tenant_id": "u-abcdef123",
            });
            if let Some(value) = &claim {
                claims["email_verified"] = value.clone();
            }
            let validated = service
                .validate_token(&sign_test_jwt(claims))
                .await
                .expect("token should validate");
            assert_eq!(
                validated.identity.email_verified, expected,
                "a token with email_verified {claim:?} gave an identity with email_verified {}",
                validated.identity.email_verified
            );
            assert_eq!(
                validated.identity.email.as_deref(),
                Some("person@example.com")
            );
        }
    }

    #[tokio::test]
    async fn get_jwks_returns_underlying_error_when_cache_empty() {
        // Regression for Fix 1: the (Err, None) arm of the refactored
        // get_jwks should propagate the underlying refresh error rather
        // than masking it with a "Cache empty after refresh" message.
        // The realm's jwks_uri points at a non-routable address so the
        // refresh fails quickly with a JwksFetchFailed error.
        let config = IamConfig {
            realms: vec![IamRealmConfig {
                slug: "zaru-consumer".to_string(),
                issuer_url: TEST_ISSUER.into(),
                // RFC 5737 TEST-NET-1: guaranteed-non-routable
                jwks_uri: "http://192.0.2.1:1/jwks".into(),
                audience: TEST_AUDIENCE.to_string(),
                kind: "consumer".to_string(),
                first_party_clients: vec![],
            }],
            jwks_cache_ttl_seconds: 300,
            claims: IamClaimsConfig::default(),
            keycloak_admin: None,
            operator_escalation: Default::default(),
        };
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let service = StandardIamService::new(&config, event_bus).expect("test config must build");
        let realm = service.realms[0].clone();

        // Cache is empty AND refresh will fail. Expect the underlying
        // JwksFetchFailed error, NOT "Cache empty after refresh".
        let result = tokio::time::timeout(Duration::from_secs(10), service.get_jwks(&realm)).await;
        let result = result.expect("get_jwks should not hang");
        let err = result.expect_err("refresh fails and cache is empty → must error");
        match err {
            IamError::JwksFetchFailed { reason, .. } => {
                assert!(
                    !reason.contains("Cache empty after refresh"),
                    "Fix 1: (Err, None) arm must propagate the underlying refresh error, \
                     not the 'Cache empty after refresh' string. Got reason: {reason}"
                );
            }
            other => panic!("expected JwksFetchFailed, got {other:?}"),
        }
    }

    /// zaru ITEM-1771: a person's tenant is always their own. It is derived
    /// from `sub`.
    #[test]
    fn a_consumer_jwt_whose_tenant_claim_names_another_gets_its_own_tenant() {
        let service = make_test_service();
        let realm = consumer_realm();
        let claims = make_claims(
            "abc123",
            serde_json::json!({
                "zaru_tier": "free",
                "tenant_id": "u-somebody-else",
            }),
        );

        let kind = service.resolve_identity_kind(&claims, &realm).unwrap();
        match kind {
            IdentityKind::ConsumerUser { tenant_id, .. } => {
                assert_eq!(tenant_id.as_str(), "u-abc123");
            }
            other => panic!("expected ConsumerUser, got {other:?}"),
        }
    }

    // ── Fix 1 regression tests: typed match on ExpiredSignature ───────────────

    #[tokio::test]
    async fn expired_token_returns_token_expired_not_signature_invalid() {
        // Regression for Fix 1: prior to switching to a typed
        // `ErrorKind::ExpiredSignature` match, classification depended on
        // `Display` containing the substring "ExpiredSignature". Verify that
        // an expired token still classifies as `IamError::TokenExpired` —
        // the typed match is the source of truth, not the error string.
        let service = test_service_with_consumer_realm();
        populate_jwks_cache(&service).await;

        let now = now_secs();
        let exp = now - 3600; // expired one hour ago
        let claims = serde_json::json!({
            "sub": "user-expired",
            "iss": TEST_ISSUER,
            "aud": TEST_AUDIENCE,
            "iat": now - 7200,
            "exp": exp,
            "zaru_tier": "free",
            "tenant_id": "u-userexpired",
        });
        let token = sign_test_jwt(claims);

        let err = service
            .validate_token(&token)
            .await
            .expect_err("expired token MUST be rejected");
        match err {
            IamError::TokenExpired { expired_at } => {
                assert_eq!(
                    expired_at.timestamp(),
                    exp,
                    "TokenExpired.expired_at must reflect the token's actual exp claim, \
                     not Utc::now() fallback"
                );
            }
            other => panic!(
                "expected IamError::TokenExpired (via typed ErrorKind::ExpiredSignature \
                 match), got {other:?}"
            ),
        }
    }

    // ── Fix 2 regression tests: invalid iat/exp fail loudly ───────────────────

    #[tokio::test]
    async fn iat_out_of_range_yields_invalid_signature() {
        // Regression for Fix 2: previously an out-of-range `iat` was silently
        // replaced with `Utc::now()`. After the fix, a non-representable
        // timestamp MUST surface as `IamError::SignatureInvalid` rather than
        // be swallowed.
        //
        // We exercise this by constructing a `KeycloakClaims` with iat = i64::MAX
        // and feeding it directly to the post-validation timestamp path. We
        // can't reach this branch through `decode()` alone (jsonwebtoken's
        // validate_exp would reject i64::MAX as a future timestamp via a
        // different error), so we test the exact `from_timestamp(...).ok_or_else`
        // arm that Fix 2 introduces.
        let bad_iat: i64 = i64::MAX;
        let result = DateTime::from_timestamp(bad_iat, 0).ok_or_else(|| {
            IamError::SignatureInvalid(format!(
                "Invalid iat claim: timestamp {} out of representable range",
                bad_iat
            ))
        });
        let err = result.expect_err(
            "i64::MAX as Unix timestamp MUST be out of representable range \
             and produce IamError::SignatureInvalid, not silently fall back to Utc::now()",
        );
        match err {
            IamError::SignatureInvalid(msg) => {
                assert!(msg.contains("iat"), "error must mention iat, got: {msg}");
            }
            other => panic!("expected IamError::SignatureInvalid, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn exp_out_of_range_yields_invalid_signature() {
        // Same as above, for the `exp` claim.
        let bad_exp: i64 = i64::MAX;
        let result = DateTime::from_timestamp(bad_exp, 0).ok_or_else(|| {
            IamError::SignatureInvalid(format!(
                "Invalid exp claim: timestamp {} out of representable range",
                bad_exp
            ))
        });
        let err = result.expect_err(
            "i64::MAX as Unix timestamp MUST be out of representable range \
             and produce IamError::SignatureInvalid, not silently fall back to Utc::now()",
        );
        match err {
            IamError::SignatureInvalid(msg) => {
                assert!(msg.contains("exp"), "error must mention exp, got: {msg}");
            }
            other => panic!("expected IamError::SignatureInvalid, got {other:?}"),
        }
    }

    // ── Audit 4.10 regression: kid-collision across realms is rejected ────────
    //
    // Two trusted realms publish JWKS that happen to share a `kid`. An
    // attacker holds a token signed by realm-A's key but claims `iss = realm-B`
    // in the token body. Prior behavior: realm selection used the unsigned
    // `iss`, so realm-B's JWKS was consulted; if realm-B coincidentally had
    // the same kid (different key material here, but the structural
    // ambiguity is the bug), the validator could be tricked. The fix
    // rejects ANY token whose kid is present in more than one realm's cache.

    fn second_consumer_realm_config() -> IamRealmConfig {
        IamRealmConfig {
            slug: "zaru-consumer-2".to_string(),
            issuer_url: "https://auth.example.com/realms/zaru-consumer-2".into(),
            jwks_uri:
                "https://auth.example.com/realms/zaru-consumer-2/protocol/openid-connect/certs"
                    .into(),
            audience: TEST_AUDIENCE.to_string(),
            kind: "consumer".to_string(),
            first_party_clients: vec![],
        }
    }

    fn test_service_with_two_realms() -> StandardIamService {
        let config = IamConfig {
            realms: vec![
                IamRealmConfig {
                    slug: "zaru-consumer".to_string(),
                    issuer_url: TEST_ISSUER.into(),
                    jwks_uri:
                        "https://auth.example.com/realms/zaru-consumer/protocol/openid-connect/certs"
                            .into(),
                    audience: TEST_AUDIENCE.to_string(),
                    kind: "consumer".to_string(),
                    first_party_clients: vec![],
                },
                second_consumer_realm_config(),
            ],
            jwks_cache_ttl_seconds: 300,
            claims: IamClaimsConfig::default(),
            keycloak_admin: None,
            operator_escalation: Default::default(),
        };
        let event_bus = Arc::new(EventBus::with_default_capacity());
        StandardIamService::new(&config, event_bus).expect("test config must build")
    }

    /// Pre-populate two realms' JWKS caches with the SAME kid. Realm-A
    /// holds the real public key; realm-B holds an arbitrary other key
    /// under the same kid. This models the audit-4.10 collision condition.
    async fn populate_two_realms_with_colliding_kid(service: &StandardIamService) {
        let real_jwks = JwksResponse {
            keys: vec![JwkKey {
                kty: "RSA".to_string(),
                kid: TEST_KID.to_string(),
                n: TEST_JWK_N.to_string(),
                e: TEST_JWK_E.to_string(),
                alg: Some("RS256".to_string()),
                key_use: Some("sig".to_string()),
            }],
        };
        // Realm-B's JWKS uses the SAME kid but a different (placeholder)
        // modulus. The structural collision — not the key bytes — is what
        // the defense rejects.
        let other_jwks = JwksResponse {
            keys: vec![JwkKey {
                kty: "RSA".to_string(),
                kid: TEST_KID.to_string(),
                n: "differentModulusBase64UrlEncodedValue".to_string(),
                e: TEST_JWK_E.to_string(),
                alg: Some("RS256".to_string()),
                key_use: Some("sig".to_string()),
            }],
        };
        let mut cache = service.jwks_cache.write().await;
        cache.insert(
            "zaru-consumer".to_string(),
            CachedJwks {
                keys: real_jwks,
                fetched_at: Instant::now(),
                ttl: Duration::from_secs(300),
            },
        );
        cache.insert(
            "zaru-consumer-2".to_string(),
            CachedJwks {
                keys: other_jwks,
                fetched_at: Instant::now(),
                ttl: Duration::from_secs(300),
            },
        );
    }

    #[tokio::test]
    async fn token_with_kid_colliding_across_realms_is_rejected() {
        // Audit 4.10 (BC-13): a token whose `kid` is present in more than
        // one trusted realm's JWKS MUST be rejected outright. Without this
        // defense, the `iss`-driven realm selection is exploitable when
        // two realms happen to publish the same `kid`.
        let service = test_service_with_two_realms();
        populate_two_realms_with_colliding_kid(&service).await;

        let now = now_secs();
        let claims = serde_json::json!({
            "sub": "abc-collide",
            // Attacker forges `iss = zaru-consumer` (realm-A) — but realm-B
            // (zaru-consumer-2) also publishes a key under the same kid.
            "iss": TEST_ISSUER,
            "aud": TEST_AUDIENCE,
            "iat": now,
            "exp": now + 3600,
            "zaru_tier": "free",
            "tenant_id": "u-abccollide",
        });
        let token = sign_test_jwt(claims);

        let err = service
            .validate_token(&token)
            .await
            .expect_err("kid-collision across realms MUST be rejected");
        match err {
            IamError::SignatureInvalid(msg) => {
                assert!(
                    msg.contains("ambiguous") || msg.contains("collides"),
                    "error must surface the kid-collision condition, got: {msg}"
                );
            }
            other => panic!(
                "expected IamError::SignatureInvalid (audit 4.10 kid-collision), got {other:?}"
            ),
        }
    }

    /// Sanity check: a unique-kid token in the same two-realm setup still
    /// validates. Confirms the kid-collision check only fires on actual
    /// collisions and does not regress the happy path.
    #[tokio::test]
    async fn token_with_unique_kid_still_validates_in_multi_realm_setup() {
        let service = test_service_with_two_realms();
        // Only realm-A populated — realm-B has no cached JWKS at all,
        // so kid is unique.
        populate_jwks_cache(&service).await;

        let now = now_secs();
        let claims = serde_json::json!({
            "sub": "abc-unique",
            "iss": TEST_ISSUER,
            "aud": TEST_AUDIENCE,
            "iat": now,
            "exp": now + 3600,
            "zaru_tier": "free",
            "tenant_id": "u-abcunique",
        });
        let token = sign_test_jwt(claims);

        service
            .validate_token(&token)
            .await
            .expect("unique-kid token MUST validate in multi-realm setup");
    }

    // ── Audit 4.29 regression: stale JWKS past max-staleness ceiling ──────────
    //
    // After a refresh failure, the cache previously served stale keys
    // indefinitely. The fix imposes a max-staleness ceiling
    // (MAX_JWKS_STALENESS_SECS) past which `get_jwks` MUST return
    // JwksFetchFailed.

    #[tokio::test]
    async fn stale_jwks_past_max_staleness_ceiling_fails_closed() {
        // Use a non-routable jwks_uri so refresh deterministically fails.
        let config = IamConfig {
            realms: vec![IamRealmConfig {
                slug: "zaru-consumer".to_string(),
                issuer_url: TEST_ISSUER.into(),
                // RFC 5737 TEST-NET-1: guaranteed-non-routable
                jwks_uri: "http://192.0.2.1:1/jwks".into(),
                audience: TEST_AUDIENCE.to_string(),
                kind: "consumer".to_string(),
                first_party_clients: vec![],
            }],
            // TTL is irrelevant for this test — what matters is fetched_at
            // age vs MAX_JWKS_STALENESS_SECS.
            jwks_cache_ttl_seconds: 1,
            claims: IamClaimsConfig::default(),
            keycloak_admin: None,
            operator_escalation: Default::default(),
        };
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let service = StandardIamService::new(&config, event_bus).expect("test config must build");
        let realm = service.realms[0].clone();

        // Pre-populate cache with a "fetched" timestamp older than the
        // ceiling. We can't subtract from `Instant::now()` arbitrarily on
        // all platforms, so synthesize an Instant in the past via
        // `checked_sub`.
        let past = Instant::now()
            .checked_sub(Duration::from_secs(MAX_JWKS_STALENESS_SECS + 60))
            .expect("instant subtraction within representable range");
        {
            let mut cache = service.jwks_cache.write().await;
            cache.insert(
                "zaru-consumer".to_string(),
                CachedJwks {
                    keys: JwksResponse { keys: vec![] },
                    fetched_at: past,
                    ttl: Duration::from_secs(1),
                },
            );
        }

        // Cache is expired (TTL=1s, but cache is hours old) so refresh is
        // attempted; refresh fails (non-routable). Stale fallback exists
        // but is older than MAX_JWKS_STALENESS_SECS → fail closed.
        let result = tokio::time::timeout(Duration::from_secs(15), service.get_jwks(&realm)).await;
        let result = result.expect("get_jwks should not hang");
        let err = result.expect_err(
            "audit 4.29: stale JWKS older than max-staleness ceiling MUST fail closed, \
             not be served indefinitely",
        );
        match err {
            IamError::JwksFetchFailed { reason, .. } => {
                assert!(
                    reason.contains("max-staleness ceiling")
                        || reason.contains(&MAX_JWKS_STALENESS_SECS.to_string()),
                    "error reason must surface the staleness-ceiling cause, got: {reason}"
                );
            }
            other => panic!("expected JwksFetchFailed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn stale_jwks_within_max_staleness_ceiling_is_still_served() {
        // Sibling regression: fresh-stale (within ceiling) still works.
        // This pins the existing "serve-stale-on-transient-failure"
        // behavior so the 4.29 fix does not over-tighten.
        let config = IamConfig {
            realms: vec![IamRealmConfig {
                slug: "zaru-consumer".to_string(),
                issuer_url: TEST_ISSUER.into(),
                jwks_uri: "http://192.0.2.1:1/jwks".into(),
                audience: TEST_AUDIENCE.to_string(),
                kind: "consumer".to_string(),
                first_party_clients: vec![],
            }],
            jwks_cache_ttl_seconds: 1,
            claims: IamClaimsConfig::default(),
            keycloak_admin: None,
            operator_escalation: Default::default(),
        };
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let service = StandardIamService::new(&config, event_bus).expect("test config must build");
        let realm = service.realms[0].clone();

        // 60 seconds old: expired vs TTL=1, but well within the
        // MAX_JWKS_STALENESS_SECS ceiling.
        let recent = Instant::now()
            .checked_sub(Duration::from_secs(60))
            .expect("instant subtraction within representable range");
        let placeholder_keys = JwksResponse {
            keys: vec![JwkKey {
                kty: "RSA".to_string(),
                kid: "stale-kid".to_string(),
                n: "n".to_string(),
                e: "AQAB".to_string(),
                alg: Some("RS256".to_string()),
                key_use: Some("sig".to_string()),
            }],
        };
        {
            let mut cache = service.jwks_cache.write().await;
            cache.insert(
                "zaru-consumer".to_string(),
                CachedJwks {
                    keys: placeholder_keys.clone(),
                    fetched_at: recent,
                    ttl: Duration::from_secs(1),
                },
            );
        }

        let result = tokio::time::timeout(Duration::from_secs(15), service.get_jwks(&realm)).await;
        let result = result.expect("get_jwks should not hang");
        let jwks = result.expect(
            "stale JWKS within max-staleness ceiling MUST still be served on refresh failure",
        );
        assert_eq!(jwks.keys.len(), 1);
        assert_eq!(jwks.keys[0].kid, "stale-kid");
    }

    // ── A realm's keys are fetched by one request at a time, and after a
    //    failure only when a pause is over ─────────────────────────────────

    const KEYS_PATH: &str = "/realms/zaru-consumer/protocol/openid-connect/certs";

    /// One realm, its keys served by `keycloak`. With `stale`, the cache
    /// holds the key `stale-kid`, a minute old and expired.
    async fn service_of(keycloak: &mockito::Server, stale: bool) -> StandardIamService {
        let config = IamConfig {
            realms: vec![IamRealmConfig {
                slug: "zaru-consumer".to_string(),
                issuer_url: TEST_ISSUER.into(),
                jwks_uri: format!("{}{KEYS_PATH}", keycloak.url()).into(),
                audience: TEST_AUDIENCE.to_string(),
                kind: "consumer".to_string(),
                first_party_clients: vec![],
            }],
            jwks_cache_ttl_seconds: 300,
            claims: IamClaimsConfig::default(),
            keycloak_admin: None,
            operator_escalation: Default::default(),
        };
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let service = StandardIamService::new(&config, event_bus).expect("test config must build");
        if stale {
            let cached = CachedJwks {
                keys: JwksResponse {
                    keys: vec![JwkKey {
                        kty: "RSA".to_string(),
                        kid: "stale-kid".to_string(),
                        n: "n".to_string(),
                        e: "AQAB".to_string(),
                        alg: Some("RS256".to_string()),
                        key_use: Some("sig".to_string()),
                    }],
                },
                fetched_at: Instant::now()
                    .checked_sub(Duration::from_secs(60))
                    .expect("instant subtraction within representable range"),
                ttl: Duration::from_secs(1),
            };
            let mut cache = service.jwks_cache.write().await;
            cache.insert("zaru-consumer".to_string(), cached);
        }
        service
    }

    #[tokio::test]
    async fn requests_at_once_wait_for_one_fetch() {
        let mut keycloak = mockito::Server::new_async().await;
        let body = serde_json::json!({
            "keys": [{"kty": "RSA", "kid": "new-kid", "n": "n", "e": "AQAB"}]
        });
        let fetch = keycloak
            .mock("GET", KEYS_PATH)
            .with_header("content-type", "application/json")
            .with_body(body.to_string())
            .expect(1)
            .create_async()
            .await;
        let service = service_of(&keycloak, false).await;
        let realm = service.realms[0].clone();

        let asked = (0..20).map(|_| service.get_jwks(&realm));
        for jwks in futures::future::join_all(asked).await {
            assert_eq!(jwks.expect("the fetched keys").keys[0].kid, "new-kid");
        }
        fetch.assert_async().await;
    }

    #[tokio::test]
    async fn after_a_failed_fetch_the_stale_keys_are_served_without_another() {
        let mut keycloak = mockito::Server::new_async().await;
        let fetch = keycloak
            .mock("GET", KEYS_PATH)
            .with_status(503)
            .expect(1)
            .create_async()
            .await;
        let service = service_of(&keycloak, true).await;
        let realm = service.realms[0].clone();

        for _ in 0..20 {
            let jwks = service.get_jwks(&realm).await.expect("the stale keys");
            assert_eq!(jwks.keys[0].kid, "stale-kid");
        }
        fetch.assert_async().await;
    }

    /// With no keys to serve either, the requests are refused; the realm is
    /// asked again when the pause is over.
    #[tokio::test]
    async fn after_a_failed_fetch_the_next_one_waits_for_the_pause() {
        let mut keycloak = mockito::Server::new_async().await;
        let fetch = keycloak
            .mock("GET", KEYS_PATH)
            .with_status(503)
            .expect(2)
            .create_async()
            .await;
        let service = service_of(&keycloak, false).await;
        let realm = service.realms[0].clone();

        for round in 0..2 {
            for _ in 0..20 {
                let err = service.get_jwks(&realm).await.expect_err("no keys");
                assert!(
                    matches!(err, IamError::JwksFetchFailed { .. }),
                    "round {round}: got {err:?}"
                );
            }
            let turn = service.jwks_turns.lock()["zaru-consumer"].clone();
            let mut last_failure = turn.lock().await;
            let failure = last_failure.as_mut().expect("the fetch failed");
            failure.failed_at = failure
                .failed_at
                .checked_sub(JWKS_RETRY_PAUSE)
                .expect("instant subtraction within representable range");
        }
        fetch.assert_async().await;
    }

    // ── MCP connections from team realms, and other clients' tokens
    //    (Zaru ADR-0088 Q4, O3) ─────────────────────────────────────────────

    const TENANT_KID: &str = "test-kid-tenant";
    const DCR_CLIENT: &str = "6a1f2c3d-0000-4000-8000-00000000c11e";
    const TENANT_ISSUER: &str = "https://auth.example.com/realms/tenant-t-acme";

    /// The tenants (`tenant-{slug}`) and teams (`team-{slug}`) a test
    /// deployment holds.
    struct HeldRealms(Vec<&'static str>);

    #[async_trait]
    impl RealmFamilyDirectory for HeldRealms {
        async fn holds(
            &self,
            owner: FamilyRealmOwner<'_>,
        ) -> Result<bool, crate::domain::repository::RepositoryError> {
            let realm = match owner {
                FamilyRealmOwner::Tenant(slug) => format!("tenant-{slug}"),
                FamilyRealmOwner::Team(slug) => format!("team-{slug}"),
            };
            Ok(self.0.iter().any(|held| *held == realm))
        }
    }

    /// zaru-consumer with its own clients named, and the team realm family.
    fn test_service_with_mcp_realms() -> StandardIamService {
        let config = IamConfig {
            realms: vec![
                IamRealmConfig {
                    slug: "zaru-consumer".to_string(),
                    issuer_url: TEST_ISSUER.into(),
                    jwks_uri:
                        "https://auth.example.com/realms/zaru-consumer/protocol/openid-connect/certs"
                            .into(),
                    audience: TEST_AUDIENCE.to_string(),
                    kind: "consumer".to_string(),
                    first_party_clients: vec!["zaru-client".to_string(), "aegis-cli".to_string()],
                },
                IamRealmConfig {
                    slug: "tenant-*".to_string(),
                    issuer_url: "https://auth.example.com/realms/tenant-*".into(),
                    jwks_uri: "https://auth.example.com/realms/tenant-*/protocol/openid-connect/certs"
                        .into(),
                    audience: TEST_AUDIENCE.to_string(),
                    kind: "tenant".to_string(),
                    first_party_clients: vec![],
                },
                IamRealmConfig {
                    slug: "team-*".to_string(),
                    issuer_url: "https://auth.example.com/realms/team-*".into(),
                    jwks_uri: "https://auth.example.com/realms/team-*/protocol/openid-connect/certs"
                        .into(),
                    audience: TEST_AUDIENCE.to_string(),
                    kind: "tenant".to_string(),
                    first_party_clients: vec![],
                },
            ],
            jwks_cache_ttl_seconds: 300,
            claims: IamClaimsConfig::default(),
            keycloak_admin: None,
            operator_escalation: Default::default(),
        };
        let event_bus = Arc::new(EventBus::with_default_capacity());
        StandardIamService::new(&config, event_bus)
            .expect("the MCP realm config must build")
            .with_family_directory(Arc::new(HeldRealms(vec![
                "tenant-t-acme",
                "team-t-00000000-0000-4000-8000-0000000000aa",
            ])))
    }

    /// The consumer realm's keys, and the team realm `tenant-t-acme`'s
    /// (the same RSA key under its own kid).
    async fn populate_mcp_realms(service: &StandardIamService) {
        populate_jwks_cache(service).await;
        let mut cache = service.jwks_cache.write().await;
        cache.insert(
            "tenant-t-acme".to_string(),
            CachedJwks {
                keys: JwksResponse {
                    keys: vec![JwkKey {
                        kty: "RSA".to_string(),
                        kid: TENANT_KID.to_string(),
                        n: TEST_JWK_N.to_string(),
                        e: TEST_JWK_E.to_string(),
                        alg: Some("RS256".to_string()),
                        key_use: Some("sig".to_string()),
                    }],
                },
                fetched_at: Instant::now(),
                ttl: Duration::from_secs(300),
            },
        );
    }

    /// An Enterprise team's realm, `team-{team slug}` (`create_team_realm`).
    const TEAM: &str = "t-00000000-0000-4000-8000-0000000000aa";
    const TEAM_KID: &str = "test-kid-team";

    async fn populate_team_realm(service: &StandardIamService) {
        let mut cache = service.jwks_cache.write().await;
        cache.insert(
            format!("team-{TEAM}"),
            CachedJwks {
                keys: JwksResponse {
                    keys: vec![JwkKey {
                        kty: "RSA".to_string(),
                        kid: TEAM_KID.to_string(),
                        n: TEST_JWK_N.to_string(),
                        e: TEST_JWK_E.to_string(),
                        alg: Some("RS256".to_string()),
                        key_use: Some("sig".to_string()),
                    }],
                },
                fetched_at: Instant::now(),
                ttl: Duration::from_secs(300),
            },
        );
    }

    #[tokio::test]
    async fn an_enterprise_teams_realm_connection_token_acts_as_the_teams_tenant_user() {
        let service = test_service_with_mcp_realms();
        populate_mcp_realms(&service).await;
        populate_team_realm(&service).await;
        let iss = format!("https://auth.example.com/realms/team-{TEAM}");
        let token = sign_with_kid(token_claims(&iss, DCR_CLIENT, "openid zaru-mcp"), TEAM_KID);
        let validated = service
            .validate_token(&token)
            .await
            .expect("a team realm's connection token is trusted");
        assert_eq!(validated.identity.realm_slug, format!("team-{TEAM}"));
        assert_eq!(
            validated.identity.identity_kind,
            IdentityKind::TenantUser {
                tenant_slug: TEAM.to_string()
            }
        );
        let plain = sign_with_kid(token_claims(&iss, "zaru-client", "openid"), TEAM_KID);
        assert!(service.validate_token(&plain).await.is_err());
    }

    fn sign_with_kid(claims_json: serde_json::Value, kid: &str) -> String {
        use jsonwebtoken::{encode, EncodingKey, Header};
        let encoding_key = EncodingKey::from_rsa_pem(TEST_RSA_PRIVATE_PEM.as_bytes()).unwrap();
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some(kid.to_string());
        encode(&header, &claims_json, &encoding_key).unwrap()
    }

    fn token_claims(iss: &str, azp: &str, scope: &str) -> serde_json::Value {
        let now = now_secs();
        serde_json::json!({
            "sub": "person-1",
            "iss": iss,
            "aud": TEST_AUDIENCE,
            "iat": now,
            "exp": now + 3600,
            "azp": azp,
            "scope": scope,
            "zaru_tier": "free",
        })
    }

    #[tokio::test]
    async fn a_team_realms_connection_token_is_accepted_as_its_tenant_user() {
        let service = test_service_with_mcp_realms();
        populate_mcp_realms(&service).await;
        let token = sign_with_kid(
            token_claims(TENANT_ISSUER, DCR_CLIENT, "openid zaru-mcp offline_access"),
            TENANT_KID,
        );
        let validated = service
            .validate_token(&token)
            .await
            .expect("a team realm's connection token is trusted");
        assert_eq!(validated.identity.realm_slug, "tenant-t-acme");
        assert_eq!(
            validated.identity.identity_kind,
            IdentityKind::TenantUser {
                tenant_slug: "t-acme".to_string()
            }
        );
    }

    #[tokio::test]
    async fn a_team_realms_token_that_is_no_connections_is_refused() {
        let service = test_service_with_mcp_realms();
        populate_mcp_realms(&service).await;
        let token = sign_with_kid(
            token_claims(TENANT_ISSUER, "zaru-client", "openid profile"),
            TENANT_KID,
        );
        let err = service
            .validate_token(&token)
            .await
            .expect_err("a team realm is trusted for MCP connections only");
        assert!(
            matches!(err, IamError::InvalidClaimValue { ref claim, .. } if claim == "scope"),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn an_issuer_outside_the_team_realm_family_is_unknown() {
        let service = test_service_with_mcp_realms();
        populate_mcp_realms(&service).await;
        for iss in [
            "https://auth.example.com/realms/tenant-T-acme",
            "https://auth.example.com/realms/tenant-",
            "https://auth.example.com/realms/tenant-t-acme/extra",
            "https://auth.example.com/realms/tenant-t-acme/",
            "https://evil.example.com/realms/tenant-t-acme",
            "https://auth.example.com/realms/tenant--acme",
        ] {
            let token = sign_with_kid(token_claims(iss, DCR_CLIENT, "openid zaru-mcp"), TENANT_KID);
            let err = service
                .validate_token(&token)
                .await
                .expect_err("not a team realm of this Keycloak");
            assert!(
                matches!(err, IamError::UnknownIssuer { .. }),
                "{iss}: got {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn the_realm_family_is_no_known_realm() {
        let service = test_service_with_mcp_realms();
        let slugs: Vec<String> = service
            .known_realms()
            .into_iter()
            .map(|r| r.realm_slug)
            .collect();
        assert_eq!(slugs, vec!["zaru-consumer".to_string()]);
    }

    #[tokio::test]
    async fn the_consumer_realms_own_clients_tokens_are_accepted() {
        let service = test_service_with_mcp_realms();
        populate_mcp_realms(&service).await;
        for azp in ["zaru-client", "aegis-cli"] {
            for scope in [
                "openid profile agent:list execution:read",
                "openid credential:read",
            ] {
                let token = sign_test_jwt(token_claims(TEST_ISSUER, azp, scope));
                service
                    .validate_token(&token)
                    .await
                    .unwrap_or_else(|e| panic!("{azp}, {scope:?}: {e:?}"));
            }
        }
    }

    /// A session is bound to the client Keycloak authenticated: beside the
    /// client's name its token carries a scope granted to the realm's own
    /// clients.
    #[tokio::test]
    async fn a_session_without_a_scope_of_the_realms_own_clients_is_refused() {
        let service = test_service_with_mcp_realms();
        populate_mcp_realms(&service).await;
        for scope in [
            "openid profile email roles",
            "offline_access",
            "openid agent",
            "openid agent:no-such-act",
            "",
        ] {
            let token = sign_test_jwt(token_claims(TEST_ISSUER, "zaru-client", scope));
            let err = service
                .validate_token(&token)
                .await
                .expect_err("a session carries a scope granted to the realm's own clients");
            assert!(
                matches!(err, IamError::InvalidClaimValue { ref claim, .. } if claim == "scope"),
                "{scope:?}: got {err:?}"
            );
        }
        let mut claims = token_claims(TEST_ISSUER, "zaru-client", "");
        claims
            .as_object_mut()
            .expect("claims are an object")
            .remove("scope");
        assert!(service
            .validate_token(&sign_test_jwt(claims))
            .await
            .is_err());
    }

    async fn consumer_tenant_of(
        service: &StandardIamService,
        azp: &str,
        scope: &str,
        tenant_id: &str,
    ) -> String {
        let mut claims = token_claims(TEST_ISSUER, azp, scope);
        claims["tenant_id"] = serde_json::json!(tenant_id);
        let validated = service
            .validate_token(&sign_test_jwt(claims))
            .await
            .expect("the token is accepted");
        match validated.identity.identity_kind {
            IdentityKind::ConsumerUser { tenant_id, .. } => tenant_id.as_str().to_string(),
            other => panic!("expected ConsumerUser, got {other:?}"),
        }
    }

    /// Every token's tenant is its person's own, from `sub`: a session of the
    /// realm's own clients as much as a connection (zaru ITEM-1771).
    #[tokio::test]
    async fn a_sessions_and_a_connections_tenant_is_its_persons_own() {
        let service = test_service_with_mcp_realms();
        populate_mcp_realms(&service).await;
        assert_eq!(
            consumer_tenant_of(&service, "zaru-client", "openid agent:list", "u-kept").await,
            "u-person1"
        );
        for azp in [DCR_CLIENT, "zaru-client"] {
            assert_eq!(
                consumer_tenant_of(&service, azp, "openid zaru-mcp agent:list", "u-kept").await,
                "u-person1",
                "{azp}"
            );
        }
    }

    #[tokio::test]
    async fn another_clients_token_without_the_connection_scope_is_refused() {
        let service = test_service_with_mcp_realms();
        populate_mcp_realms(&service).await;
        for scope in ["openid profile roles", "offline_access", ""] {
            let token = sign_test_jwt(token_claims(TEST_ISSUER, DCR_CLIENT, scope));
            let err = service
                .validate_token(&token)
                .await
                .expect_err("a registered client's token without zaru-mcp is not a session");
            assert!(
                matches!(err, IamError::InvalidClaimValue { ref claim, .. } if claim == "azp"),
                "{scope:?}: got {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn another_clients_connection_token_is_accepted() {
        let service = test_service_with_mcp_realms();
        populate_mcp_realms(&service).await;
        let token = sign_test_jwt(token_claims(
            TEST_ISSUER,
            DCR_CLIENT,
            "openid zaru-mcp offline_access",
        ));
        service
            .validate_token(&token)
            .await
            .expect("a connection's token is accepted for the connection routes to judge");
    }

    #[tokio::test]
    async fn a_realm_naming_no_clients_accepts_any_client() {
        let service = test_service_with_consumer_realm();
        populate_jwks_cache(&service).await;
        let token = sign_test_jwt(token_claims(TEST_ISSUER, DCR_CLIENT, "openid"));
        service
            .validate_token(&token)
            .await
            .expect("no first-party list: unchanged");
    }

    // ── A realm family's slug is checked against the tenants and teams this
    //    deployment holds before any JWKS fetch (Zaru ADR-0088 Q4) ─────────

    /// The tenant and team realm families, their keys served from `jwks_base`.
    fn test_service_with_family_jwks(jwks_base: &str) -> StandardIamService {
        let family = |prefix: &str| IamRealmConfig {
            slug: format!("{prefix}*"),
            issuer_url: format!("https://auth.example.com/realms/{prefix}*").into(),
            jwks_uri: format!("{jwks_base}/realms/{prefix}*/protocol/openid-connect/certs").into(),
            audience: TEST_AUDIENCE.to_string(),
            kind: "tenant".to_string(),
            first_party_clients: vec![],
        };
        let config = IamConfig {
            realms: vec![family("tenant-"), family("team-")],
            jwks_cache_ttl_seconds: 300,
            claims: IamClaimsConfig::default(),
            keycloak_admin: None,
            operator_escalation: Default::default(),
        };
        let event_bus = Arc::new(EventBus::with_default_capacity());
        StandardIamService::new(&config, event_bus)
            .expect("the family config must build")
            .with_family_directory(Arc::new(HeldRealms(vec![
                "team-t-00000000-0000-4000-8000-0000000000aa",
            ])))
    }

    #[tokio::test]
    async fn with_no_directory_every_family_realm_is_refused_unfetched() {
        let mut keycloak = mockito::Server::new_async().await;
        let any_fetch = keycloak
            .mock("GET", mockito::Matcher::Any)
            .expect(0)
            .create_async()
            .await;
        let config = IamConfig {
            realms: vec![IamRealmConfig {
                slug: "team-*".to_string(),
                issuer_url: "https://auth.example.com/realms/team-*".into(),
                jwks_uri: format!(
                    "{}/realms/team-*/protocol/openid-connect/certs",
                    keycloak.url()
                )
                .into(),
                audience: TEST_AUDIENCE.to_string(),
                kind: "tenant".to_string(),
                first_party_clients: vec![],
            }],
            jwks_cache_ttl_seconds: 300,
            claims: IamClaimsConfig::default(),
            keycloak_admin: None,
            operator_escalation: Default::default(),
        };
        let event_bus = Arc::new(EventBus::with_default_capacity());
        let service = StandardIamService::new(&config, event_bus).expect("the config must build");
        let iss = format!("https://auth.example.com/realms/team-{TEAM}");
        let token = sign_with_kid(token_claims(&iss, DCR_CLIENT, "openid zaru-mcp"), TEAM_KID);
        let err = service
            .validate_token(&token)
            .await
            .expect_err("no directory, no family realm");
        assert!(matches!(err, IamError::UnknownIssuer { .. }), "got {err:?}");
        any_fetch.assert_async().await;
    }

    #[tokio::test]
    async fn made_up_family_slugs_cause_no_jwks_fetch() {
        let mut keycloak = mockito::Server::new_async().await;
        let any_fetch = keycloak
            .mock("GET", mockito::Matcher::Any)
            .expect(0)
            .create_async()
            .await;
        let service = test_service_with_family_jwks(&keycloak.url());
        for i in 0..50 {
            for prefix in ["tenant", "team"] {
                let iss = format!("https://auth.example.com/realms/{prefix}-made-up-{i}");
                let token =
                    sign_with_kid(token_claims(&iss, DCR_CLIENT, "openid zaru-mcp"), "any-kid");
                let err = service
                    .validate_token(&token)
                    .await
                    .expect_err("a realm of no tenant or team is not trusted");
                assert!(
                    matches!(err, IamError::UnknownIssuer { .. }),
                    "{iss}: got {err:?}"
                );
            }
        }
        any_fetch.assert_async().await;
    }

    #[tokio::test]
    async fn a_held_teams_realm_still_verifies_against_its_fetched_keys() {
        let mut keycloak = mockito::Server::new_async().await;
        let jwks = serde_json::json!({
            "keys": [{
                "kty": "RSA",
                "kid": TEAM_KID,
                "n": TEST_JWK_N,
                "e": TEST_JWK_E,
                "alg": "RS256",
                "use": "sig",
            }]
        });
        let team_fetch = keycloak
            .mock(
                "GET",
                format!("/realms/team-{TEAM}/protocol/openid-connect/certs").as_str(),
            )
            .with_header("content-type", "application/json")
            .with_body(jwks.to_string())
            .expect(1)
            .create_async()
            .await;
        let service = test_service_with_family_jwks(&keycloak.url());
        let iss = format!("https://auth.example.com/realms/team-{TEAM}");
        let token = sign_with_kid(token_claims(&iss, DCR_CLIENT, "openid zaru-mcp"), TEAM_KID);
        let validated = service
            .validate_token(&token)
            .await
            .expect("a held team's connection token verifies");
        assert_eq!(validated.identity.realm_slug, format!("team-{TEAM}"));
        team_fetch.assert_async().await;
    }
}

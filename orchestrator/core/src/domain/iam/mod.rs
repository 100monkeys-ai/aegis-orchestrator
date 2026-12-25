// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # IAM & Identity Federation Domain Types (BC-13, ADR-041)
//!
//! The OIDC provider is the single trusted issuer for all human and
//! service-account authentication on the AEGIS platform. This module defines
//! the aggregate roots, entities, value objects, domain service traits, and
//! error types for BC-13.
//!
//! ## Key Types
//!
//! | Type | Role | Description |
//! |------|------|-------------|
//! | [`IdentityRealm`] | Aggregate Root | Configured OIDC realm known to AEGIS |
//! | [`OidcClient`] | Entity | Registered OIDC client within a realm |
//! | [`UserIdentity`] | Value Object | Resolved identity from a validated JWT |
//! | [`ValidatedIdentityToken`] | Value Object | Immutable decoded JWT (never constructed directly) |
//! | [`IdentityProvider`] | Domain Service | Token validation, tier/role resolution |
//! | [`RealmRepository`] | Repository | Persistence for known realms |
//!
//! ## Design Notes
//!
//! - `UserIdentity` is **never persisted** — reconstructed from JWT on every request.
//! - `ZaruTier` is owned by BC-13 (IAM) and sourced from an OIDC custom claim.
//!   Previously defined on `ZaruSession` in BC-12; the source of truth has moved.
//! - SEAL agent attestation (Ed25519 ephemeral keypair) is **unchanged** by ADR-041.
//!   OIDC is for human and service-account identities only.

pub mod delegation;
pub mod tenant_scope;
pub use delegation::{derive_tenant_id_strict, resolve_effective_tenant};
pub use tenant_scope::TenantScope;

use crate::domain::tenant::TenantId;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

// ── Aggregate Root: IdentityRealm ────────────────────────────────────────────
/// The client scope every MCP client connected by OAuth holds (Zaru
/// ADR-0088 O4): its token is a connection's.
pub const CONNECTION_SCOPE: &str = "zaru-mcp";

/// Whether a token's `scope` claim makes it a connection's.
pub fn is_connection_scope(scope: &str) -> bool {
    scope.split_whitespace().any(|s| s == CONNECTION_SCOPE)
}

/// Represents a configured OIDC realm known to the AEGIS platform.
/// Each realm corresponds to a secret-backend namespace (ADR-034 alignment).
/// The realm is the top-level trust boundary for all tokens issued within it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IdentityRealm {
    /// Realm identifier: "aegis-system" | "zaru-consumer" | "tenant-{slug}"
    pub realm_slug: String,
    /// Full issuer URL: `https://auth.example.com/realms/{slug}`
    pub issuer_url: String,
    /// JWKS endpoint: {issuer_url}/protocol/openid-connect/certs
    pub jwks_uri: String,
    /// Expected "aud" claim value for tokens from this realm
    pub audience: String,
    /// Classification of this realm
    pub realm_kind: RealmKind,
}

/// Classification of OIDC realms.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RealmKind {
    /// "aegis-system" — operators, SDK service accounts
    System,
    /// "zaru-consumer" — individual Zaru users
    Consumer,
    /// "tenant-{slug}" — enterprise tenant users
    Tenant { slug: String },
}

// ── Entity: OidcClient ───────────────────────────────────────────────────────

/// A registered OIDC client within an OIDC realm.
/// Service accounts use ClientCredentials grant.
/// UI applications use AuthorizationCode + PKCE.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OidcClient {
    /// OIDC client_id (e.g. "zaru-client", "aegis-sdk-python")
    pub client_id: String,
    /// Which realm this client belongs to
    pub realm_slug: String,
    /// OAuth2 grant type used by this client
    pub grant_type: GrantType,
    /// Scopes this client is allowed to request
    pub allowed_scopes: Vec<String>,
}

/// OAuth2 grant type for OIDC clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GrantType {
    /// Zaru Client
    AuthorizationCodePkce,
    /// SDK clients, CI/CD pipelines
    ClientCredentials,
}

// ── Value Objects ────────────────────────────────────────────────────────────

/// Resolved identity from a validated OIDC JWT.
/// This is the canonical human/service identity used throughout the application layer.
/// Never persisted — reconstructed from JWT on every request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserIdentity {
    /// OIDC subject UUID (stable per user per realm)
    pub sub: String,
    /// Which realm issued this token
    pub realm_slug: String,
    /// User email if present in claims
    pub email: Option<String>,
    /// True only when the identity provider said the user proved that
    /// `email` is theirs: the token's `email_verified` claim was `true`.
    /// Absent, false, or any other value is false. Nothing that an email
    /// address grants may be given when this is false.
    #[serde(default)]
    pub email_verified: bool,
    /// User's display name if present in claims (e.g. "given_name family_name")
    pub name: Option<String>,
    /// Classification of this identity
    pub identity_kind: IdentityKind,
}

impl UserIdentity {
    /// Derive the SEAL SecurityContext name from this identity (ADR-083).
    ///
    /// - Consumer users map to their Zaru tier context (`zaru-free`, `zaru-pro`, …).
    /// - Operators map to `aegis-system-operator`.
    /// - Service accounts, such as the Temporal worker and the orchestrator's
    ///   own services, map to `aegis-system-agent-runtime`, never the
    ///   operator's (AEGIS security-audits/015).
    /// - Tenant users map to their own context, `aegis-tenant-user`, never
    ///   the operator's (AEGIS security-audits/014).
    pub fn to_security_context_name(&self) -> String {
        match &self.identity_kind {
            IdentityKind::ConsumerUser { zaru_tier, .. } => {
                zaru_tier.to_security_context_name().to_string()
            }
            IdentityKind::Operator { .. } => "aegis-system-operator".to_string(),
            IdentityKind::ServiceAccount { .. } => "aegis-system-agent-runtime".to_string(),
            IdentityKind::TenantUser { .. } => {
                crate::domain::security_context::TENANT_USER_CONTEXT.to_string()
            }
            // A workload attests under its binding's context alone (AEGIS
            // ADR-164 W6); derived from the identity, it is the least one.
            IdentityKind::Workload { .. } => ZaruTier::Free.to_security_context_name().to_string(),
        }
    }

    /// A service of the orchestrator's own that starts executions for no
    /// person, such as `aegis-judge` and `aegis-output-handler` (AEGIS
    /// security-audits/015): a service account of the `aegis-system` realm
    /// named by `client_id`, which needs no client in the identity provider.
    /// Its executions are always given their context explicitly.
    pub fn internal_service(client_id: &str) -> Self {
        Self {
            sub: format!("service-account-{client_id}"),
            realm_slug: "aegis-system".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::ServiceAccount {
                client_id: client_id.to_string(),
            },
        }
    }

    /// Classify this identity's OIDC realm.
    ///
    /// Derived from `identity_kind` rather than `realm_slug` so that the
    /// returned `RealmKind` matches the strongly-typed classification produced
    /// by the IAM service when it validated the JWT.
    pub fn realm_kind(&self) -> RealmKind {
        match &self.identity_kind {
            IdentityKind::ConsumerUser { .. } => RealmKind::Consumer,
            IdentityKind::Operator { .. } | IdentityKind::ServiceAccount { .. } => {
                RealmKind::System
            }
            IdentityKind::TenantUser { tenant_slug } => RealmKind::Tenant {
                slug: tenant_slug.clone(),
            },
            // A workload acts in its workspace as the workspace's people do,
            // never in the system realm (AEGIS ADR-164 W6).
            IdentityKind::Workload { .. } => RealmKind::Consumer,
        }
    }
}

/// Classification of the authenticated entity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum IdentityKind {
    /// zaru-consumer realm user (ADR-097: carries per-user tenant_id)
    ConsumerUser {
        zaru_tier: ZaruTier,
        tenant_id: TenantId,
    },
    /// aegis-system realm human operator
    Operator { aegis_role: AegisRole },
    /// aegis-system realm M2M client
    ServiceAccount { client_id: String },
    /// tenant-{slug} realm enterprise user
    TenantUser { tenant_slug: String },
    /// A workload identity (AEGIS ADR-164 W6): a CI job whose OIDC token was
    /// exchanged for a machine token, acting in `tenant_id` through
    /// `binding` of `issuer`. It has no person and no realm session: it is
    /// never an operator, never holds an escalation, and never answers an
    /// approval.
    Workload {
        tenant_id: TenantId,
        binding: uuid::Uuid,
        issuer: uuid::Uuid,
    },
}

/// ZaruTier is owned by BC-13 (IAM) and sourced from an OIDC custom claim.
/// Maps to SEAL SecurityContext names consumed by the OIDC-authenticated
/// IAM → AttestationService flow.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ZaruTier {
    Free,
    Pro,
    Business,
    Enterprise,
}

impl ZaruTier {
    /// Map to SEAL SecurityContext name (consumed by the
    /// OIDC-authenticated IAM → AttestationService flow).
    pub fn to_security_context_name(&self) -> &'static str {
        match self {
            ZaruTier::Free => "zaru-free",
            ZaruTier::Pro => "zaru-pro",
            ZaruTier::Business => "zaru-business",
            ZaruTier::Enterprise => "zaru-enterprise",
        }
    }

    /// The tier's place in Free < Pro < Business < Enterprise, as
    /// [`crate::domain::tenancy::TenantTier::rank`] orders the same tiers.
    pub fn rank(&self) -> u8 {
        match self {
            ZaruTier::Free => 0,
            ZaruTier::Pro => 1,
            ZaruTier::Business => 2,
            ZaruTier::Enterprise => 3,
        }
    }

    /// Derive from a SEAL SecurityContext name.
    ///
    /// Returns `None` for non-Zaru contexts (e.g. `aegis-system-operator`).
    pub fn from_security_context_name(name: &str) -> Option<ZaruTier> {
        match name {
            "zaru-free" => Some(ZaruTier::Free),
            "zaru-pro" => Some(ZaruTier::Pro),
            "zaru-business" => Some(ZaruTier::Business),
            "zaru-enterprise" => Some(ZaruTier::Enterprise),
            _ => None,
        }
    }

    /// Parse from the string value in the OIDC `zaru_tier` custom claim.
    ///
    /// The comparison is case-insensitive (audit 002 §4.16): claim values may
    /// be stored as `"free"`, `"Free"`, or `"FREE"` in different upstreams,
    /// and silently collapsing unknown casings to `Free` masked paying tiers
    /// at the SEAL rate-limit boundary. Unknown values still return `None`
    /// so callers can reject loudly instead of degrading silently.
    pub fn from_claim(value: &str) -> Option<ZaruTier> {
        match value.trim().to_ascii_lowercase().as_str() {
            "free" => Some(ZaruTier::Free),
            "pro" => Some(ZaruTier::Pro),
            "business" => Some(ZaruTier::Business),
            "enterprise" => Some(ZaruTier::Enterprise),
            _ => None,
        }
    }

    /// Convert to the canonical bare claim string (`"free"`, `"pro"`, …).
    ///
    /// This is the inverse of [`ZaruTier::from_claim`]: the value a token's
    /// `zaru_tier` claim and the API-key validate answer carry. Do **NOT**
    /// use [`ZaruTier::to_security_context_name`] for a claim — that returns
    /// the `zaru-`-prefixed SEAL SecurityContext name and will fail to parse
    /// on read-back.
    pub fn to_claim_str(&self) -> &'static str {
        match self {
            ZaruTier::Free => "free",
            ZaruTier::Pro => "pro",
            ZaruTier::Business => "business",
            ZaruTier::Enterprise => "enterprise",
        }
    }
}

/// Role for operators authenticated via the aegis-system realm.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AegisRole {
    /// "aegis:admin" — full platform access
    Admin,
    /// "aegis:operator" — deploy/manage agents, view executions
    Operator,
    /// "aegis:readonly" — view-only access to all surfaces
    Readonly,
}

impl AegisRole {
    /// Parse from the string value in the OIDC `aegis_role` custom claim.
    pub fn from_claim(value: &str) -> Option<AegisRole> {
        match value {
            "aegis:admin" => Some(AegisRole::Admin),
            "aegis:operator" => Some(AegisRole::Operator),
            "aegis:readonly" => Some(AegisRole::Readonly),
            _ => None,
        }
    }

    /// Returns `true` if this role has full administrative privileges.
    pub fn is_admin(&self) -> bool {
        matches!(self, AegisRole::Admin)
    }

    /// Whether this role changes a workflow's or an agent's scope, to or
    /// from global: `aegis:operator` and `aegis:admin`, never
    /// `aegis:readonly`, whatever API scopes its key holds (AEGIS DEC-97 c4,
    /// DEC-76 c5; Jeshua, aegis-architecture Q-4).
    pub fn changes_scope(&self) -> bool {
        matches!(self, AegisRole::Admin | AegisRole::Operator)
    }

    /// Whether this role approves or rejects a human-approval request (a
    /// tool approval, a workflow run's Human gate): `aegis:operator` and
    /// `aegis:admin`, never `aegis:readonly` (AEGIS DEC-73 c14,
    /// CLAUSE-1075; aegis-architecture ITEM-260).
    pub fn decides_approvals(&self) -> bool {
        matches!(self, AegisRole::Admin | AegisRole::Operator)
    }

    /// Convert to the canonical claim string representation.
    pub fn as_claim_str(&self) -> &'static str {
        match self {
            AegisRole::Admin => "aegis:admin",
            AegisRole::Operator => "aegis:operator",
            AegisRole::Readonly => "aegis:readonly",
        }
    }
}

/// A validated, decoded OIDC JWT. Immutable value object.
/// Constructed by `IdentityProvider::validate_token()`; never constructed directly.
#[derive(Debug, Clone)]
pub struct ValidatedIdentityToken {
    /// Resolved identity from the token claims
    pub identity: UserIdentity,
    /// When the token was issued
    pub issued_at: DateTime<Utc>,
    /// When the token expires
    pub expires_at: DateTime<Utc>,
    /// Full claims for audit trail
    pub raw_claims: serde_json::Value,
}

/// Represents an OIDC tenant realm with its JWKS endpoint.
/// Used during tenant onboarding (Phase 2).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TenantRealm {
    /// Tenant slug identifier
    pub slug: String,
    /// Full issuer URL for this tenant realm
    pub issuer_url: String,
    /// JWKS endpoint for token validation
    pub jwks_uri: String,
}

// ── Domain Service: IdentityProvider ───────────────────────────────────────

/// Domain service for OIDC IAM token validation and identity resolution.
///
/// Implementations validate Bearer JWTs against the appropriate realm's JWKS
/// endpoint, extract custom claims (zaru_tier, aegis_role), and resolve
/// the canonical `UserIdentity` for use in authorization decisions.
#[async_trait]
pub trait IdentityProvider: Send + Sync {
    /// Validate a Bearer JWT against the appropriate realm's JWKS.
    /// Realm is determined from the JWT's `iss` claim.
    /// Returns a resolved `ValidatedIdentityToken` or an `IamError`.
    async fn validate_token(&self, raw_jwt: &str) -> Result<ValidatedIdentityToken, IamError>;

    /// Validate a Bearer JWT for the client-secret routes alone (AEGIS
    /// ADR-150 V10): as [`Self::validate_token`], and a system-realm client
    /// that is no platform service account is named by its client id, for
    /// the route to hold to `spec.vault.client_secret_clients`. Call it for
    /// no other route.
    async fn validate_vault_client_token(
        &self,
        raw_jwt: &str,
    ) -> Result<ValidatedIdentityToken, IamError> {
        self.validate_token(raw_jwt).await
    }

    /// Resolve the ZaruTier for a consumer user (extracts zaru_tier claim).
    /// Only valid for tokens from the zaru-consumer realm or a tenant realm.
    /// Implementations MUST validate the token realm and return `Err(IamError)`
    /// when called with an incompatible realm (for example, `aegis-system`).
    fn resolve_tier(&self, token: &ValidatedIdentityToken) -> Result<ZaruTier, IamError>;

    /// Resolve the AegisRole for an operator (extracts `aegis_role` claim).
    /// Implementations MUST validate that the token originates from the
    /// `aegis-system` realm (issuer) before resolving the role.
    /// If called with a token from any other realm, implementations MUST
    /// return an `IamError` (for example `InvalidClaimValue` or `UnknownIssuer`)
    /// and MUST NOT resolve a role.
    fn resolve_role(&self, token: &ValidatedIdentityToken) -> Result<AegisRole, IamError>;

    /// List all configured realms (used for JWKS cache warm-up on startup).
    fn known_realms(&self) -> Vec<IdentityRealm>;
}

// ── Domain Service: RealmFamilyDirectory ──────────────────────────────────

/// The tenant or team a realm family's realm stands for (Zaru ADR-0088 Q4):
/// `tenant-{slug}` an Enterprise tenant's realm, `team-{slug}` an
/// Enterprise team's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FamilyRealmOwner<'a> {
    Tenant(&'a str),
    Team(&'a str),
}

/// Which tenants and teams this deployment holds, asked before a realm
/// family's keys are fetched. The slug of a family realm comes from a token
/// not yet verified, so it is checked against the tenants and teams held
/// here: a made-up slug is refused with no request to Keycloak.
#[async_trait]
pub trait RealmFamilyDirectory: Send + Sync {
    /// Whether the tenant or team is held here. Never calls Keycloak.
    async fn holds(
        &self,
        owner: FamilyRealmOwner<'_>,
    ) -> Result<bool, crate::domain::repository::RepositoryError>;
}

// ── Error Type ───────────────────────────────────────────────────────────────

/// Errors from IAM token validation and identity resolution.
#[derive(Debug, thiserror::Error)]
pub enum IamError {
    #[error("JWT signature verification failed: {0}")]
    SignatureInvalid(String),

    #[error("JWT expired at {expired_at}")]
    TokenExpired { expired_at: DateTime<Utc> },

    #[error("Issuer {issuer} is not a trusted identity realm")]
    UnknownIssuer { issuer: String },

    #[error("Required claim {claim} missing from token")]
    MissingClaim { claim: String },

    #[error("JWKS fetch failed for realm {realm}: {reason}")]
    JwksFetchFailed { realm: String, reason: String },

    #[error("Invalid claim value for {claim}: {value}")]
    InvalidClaimValue { claim: String, value: String },

    /// The token's tenant slug claim is malformed, empty, or otherwise
    /// unparseable as a `TenantId`. Authentication MUST be rejected — it is
    /// never safe to silently fall back to a default tenant, because the
    /// caller's effective tenant is unknown.
    #[error("Invalid tenant slug '{slug}' in token: {reason}")]
    InvalidTenantSlug { slug: String, reason: String },

    #[error("JWT decode error: {0}")]
    DecodeError(String),

    /// IAM configuration is malformed or invalid (e.g. unknown realm kind,
    /// malformed tenant realm slug). Surfaced at boot time when parsing
    /// `aegis-config.yaml` rather than via panic.
    #[error("IAM configuration error: {0}")]
    Configuration(String),
}

// ── Repository: RealmRepository ──────────────────────────────────────────────

/// Repository trait for persisting and querying known OIDC realms.
///
/// Phase 1: in-memory implementation backed by the node config.
/// Phase 2: PostgreSQL-backed for dynamic tenant realm discovery.
#[async_trait]
pub trait RealmRepository: Send + Sync {
    /// Persist a realm configuration.
    async fn save(&self, realm: IdentityRealm) -> anyhow::Result<()>;

    /// Look up a realm by its slug identifier.
    async fn find_by_slug(&self, slug: &str) -> anyhow::Result<Option<IdentityRealm>>;

    /// List all known realms.
    async fn list_all(&self) -> anyhow::Result<Vec<IdentityRealm>>;

    /// Remove a realm configuration.
    async fn delete(&self, slug: &str) -> anyhow::Result<()>;
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zaru_tier_to_security_context_name() {
        assert_eq!(ZaruTier::Free.to_security_context_name(), "zaru-free");
        assert_eq!(ZaruTier::Pro.to_security_context_name(), "zaru-pro");
        assert_eq!(
            ZaruTier::Business.to_security_context_name(),
            "zaru-business"
        );
        assert_eq!(
            ZaruTier::Enterprise.to_security_context_name(),
            "zaru-enterprise"
        );
    }

    #[test]
    fn zaru_tier_from_security_context_name() {
        assert_eq!(
            ZaruTier::from_security_context_name("zaru-free"),
            Some(ZaruTier::Free)
        );
        assert_eq!(
            ZaruTier::from_security_context_name("zaru-pro"),
            Some(ZaruTier::Pro)
        );
        assert_eq!(
            ZaruTier::from_security_context_name("zaru-business"),
            Some(ZaruTier::Business)
        );
        assert_eq!(
            ZaruTier::from_security_context_name("zaru-enterprise"),
            Some(ZaruTier::Enterprise)
        );
        assert_eq!(
            ZaruTier::from_security_context_name("aegis-system-operator"),
            None
        );
        assert_eq!(ZaruTier::from_security_context_name("unknown"), None);
    }

    #[test]
    fn zaru_tier_from_claim() {
        assert_eq!(ZaruTier::from_claim("free"), Some(ZaruTier::Free));
        assert_eq!(ZaruTier::from_claim("pro"), Some(ZaruTier::Pro));
        assert_eq!(ZaruTier::from_claim("business"), Some(ZaruTier::Business));
        assert_eq!(
            ZaruTier::from_claim("enterprise"),
            Some(ZaruTier::Enterprise)
        );
        assert_eq!(ZaruTier::from_claim("invalid"), None);
    }

    #[test]
    fn aegis_role_from_claim() {
        assert_eq!(AegisRole::from_claim("aegis:admin"), Some(AegisRole::Admin));
        assert_eq!(
            AegisRole::from_claim("aegis:operator"),
            Some(AegisRole::Operator)
        );
        assert_eq!(
            AegisRole::from_claim("aegis:readonly"),
            Some(AegisRole::Readonly)
        );
        assert_eq!(AegisRole::from_claim("unknown"), None);
    }

    /// The bare claim (`"pro"`), never the SecurityContext name
    /// (`"zaru-pro"`), round-trips through `ZaruTier::from_claim`: a claim
    /// written with the name once degraded every reader to
    /// `ZaruTier::Free` and a malformed `"zaru-zaru-free"` context.
    #[test]
    fn zaru_tier_to_claim_str_roundtrips_via_from_claim() {
        for tier in [
            ZaruTier::Free,
            ZaruTier::Pro,
            ZaruTier::Business,
            ZaruTier::Enterprise,
        ] {
            let claim_str = tier.to_claim_str();
            // Bare claim, no `zaru-` prefix — that prefix is the
            // SecurityContext name, not the column value.
            assert!(
                !claim_str.starts_with("zaru-"),
                "to_claim_str must return the bare claim (got {claim_str:?})"
            );
            let parsed = ZaruTier::from_claim(claim_str).unwrap_or_else(|| {
                panic!("from_claim({claim_str:?}) must round-trip but returned None")
            });
            assert_eq!(parsed, tier);
        }
    }

    /// Regression: confirm `to_security_context_name` is NOT a valid input
    /// to `from_claim`. If this ever starts succeeding, the two encodings
    /// have collapsed into one and the api_keys column-write contract
    /// needs to be re-examined.
    #[test]
    fn zaru_tier_security_context_name_is_not_a_claim() {
        for tier in [
            ZaruTier::Free,
            ZaruTier::Pro,
            ZaruTier::Business,
            ZaruTier::Enterprise,
        ] {
            let ctx_name = tier.to_security_context_name();
            assert_eq!(
                ZaruTier::from_claim(ctx_name),
                None,
                "from_claim({ctx_name:?}) must return None — that is the SecurityContext name, not a claim"
            );
        }
    }

    #[test]
    fn aegis_role_as_claim_str_roundtrip() {
        for role in [AegisRole::Admin, AegisRole::Operator, AegisRole::Readonly] {
            let claim_str = role.as_claim_str();
            let parsed = AegisRole::from_claim(claim_str).unwrap();
            assert_eq!(parsed, role);
        }
    }

    #[test]
    fn realm_kind_equality() {
        assert_eq!(RealmKind::System, RealmKind::System);
        assert_eq!(RealmKind::Consumer, RealmKind::Consumer);
        assert_eq!(
            RealmKind::Tenant {
                slug: "acme".to_string()
            },
            RealmKind::Tenant {
                slug: "acme".to_string()
            }
        );
        assert_ne!(
            RealmKind::Tenant {
                slug: "acme".to_string()
            },
            RealmKind::Tenant {
                slug: "beta".to_string()
            }
        );
    }

    #[test]
    fn user_identity_serialization_roundtrip() {
        let identity = UserIdentity {
            sub: "550e8400-e29b-41d4-a716-446655440000".to_string(),
            realm_slug: "zaru-consumer".to_string(),
            email: Some("user@example.com".to_string()),
            email_verified: false,
            name: Some("Test User".to_string()),
            identity_kind: IdentityKind::ConsumerUser {
                zaru_tier: ZaruTier::Pro,
                tenant_id: TenantId::consumer(),
            },
        };
        let json = serde_json::to_string(&identity).unwrap();
        let deserialized: UserIdentity = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized, identity);
    }

    #[test]
    fn identity_realm_serialization_roundtrip() {
        let realm = IdentityRealm {
            realm_slug: "aegis-system".to_string(),
            issuer_url: "https://auth.example.com/realms/aegis-system".to_string(),
            jwks_uri: "https://auth.example.com/realms/aegis-system/protocol/openid-connect/certs"
                .to_string(),
            audience: "aegis-orchestrator".to_string(),
            realm_kind: RealmKind::System,
        };
        let json = serde_json::to_string(&realm).unwrap();
        let deserialized: IdentityRealm = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.realm_slug, "aegis-system");
        assert_eq!(deserialized.realm_kind, RealmKind::System);
    }

    fn identity_of(kind: IdentityKind) -> UserIdentity {
        UserIdentity {
            sub: "u-1".to_string(),
            realm_slug: "tenant-acme".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: kind,
        }
    }

    /// AEGIS security-audits/014: a tenant user's context is its own, never
    /// the operator's.
    #[test]
    fn a_tenant_user_maps_to_the_tenant_context_not_operator() {
        let tenant_user = identity_of(IdentityKind::TenantUser {
            tenant_slug: "acme".to_string(),
        });
        assert_eq!(tenant_user.to_security_context_name(), "aegis-tenant-user");
    }

    /// AEGIS security-audits/015: a service account, such as the Temporal
    /// worker or an internal service, maps to the agent runtime's context,
    /// never the operator's.
    #[test]
    fn a_service_account_maps_to_agent_runtime_never_operator() {
        for identity in [
            identity_of(IdentityKind::ServiceAccount {
                client_id: "aegis-temporal-worker".to_string(),
            }),
            UserIdentity::internal_service("aegis-judge"),
            UserIdentity::internal_service("aegis-output-handler"),
        ] {
            assert_eq!(
                identity.to_security_context_name(),
                "aegis-system-agent-runtime"
            );
        }
    }

    /// An internal service is a service account of the system realm named
    /// by its client id.
    #[test]
    fn an_internal_service_is_a_system_service_account() {
        let judge = UserIdentity::internal_service("aegis-judge");
        assert_eq!(
            judge.identity_kind,
            IdentityKind::ServiceAccount {
                client_id: "aegis-judge".to_string()
            }
        );
        assert_eq!(judge.realm_kind(), RealmKind::System);
    }

    /// Guard: the operator's and the consumer's mappings are unchanged.
    #[test]
    fn operator_and_consumer_mappings_are_unchanged() {
        for role in [AegisRole::Admin, AegisRole::Operator, AegisRole::Readonly] {
            assert_eq!(
                identity_of(IdentityKind::Operator { aegis_role: role }).to_security_context_name(),
                "aegis-system-operator"
            );
        }
        assert_eq!(
            identity_of(IdentityKind::ConsumerUser {
                zaru_tier: ZaruTier::Enterprise,
                tenant_id: TenantId::consumer(),
            })
            .to_security_context_name(),
            "zaru-enterprise"
        );
    }
}

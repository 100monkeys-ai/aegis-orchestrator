// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Team Tenancy Domain (ADR-111)
//!
//! Domain model for [`Team`] — a first-class tenant kind that wraps a Keycloak
//! group (Pro/Business) or a dedicated realm (Enterprise) and owns a single
//! Stripe subscription whose seat quantity tracks active membership.
//!
//! ## Type Map
//!
//! | Type | Role |
//! |------|------|
//! | [`TeamId`] | UUID newtype — aggregate root identity |
//! | [`TeamSlug`] | User-facing slug of the form `t-{uuid}` |
//! | [`TeamInvitationId`] | UUID newtype — invitation identity |
//! | [`MembershipRole`] | Owner / Admin / Member |
//! | [`MembershipStatus`] | Active / Revoked |
//! | [`InvitationStatus`] | Pending / Accepted / Cancelled / Expired |
//! | [`Team`] | Aggregate root |
//! | [`Membership`] | Value object: `(team_id, user_id)` composite |
//! | [`TeamInvitation`] | Aggregate: pending → accepted / cancelled / expired |
//! | [`TeamEvent`] | Domain events published to the event bus |
//! | [`TeamRepository`] / [`MembershipRepository`] / [`TeamInvitationRepository`] | Persistence traits |

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::repository::RepositoryError;
use crate::domain::secrets::SensitiveString;
use crate::domain::team_ownership::OfferStatus;
use crate::domain::tenancy::TenantTier;
use crate::domain::tenant::TenantId;
use sha2::{Digest, Sha256};

// ============================================================================
// Value Object — Identity
// ============================================================================

/// Unique identifier for a [`Team`] aggregate root (ADR-111 §Domain Model).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TeamId(pub Uuid);

impl TeamId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for TeamId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for TeamId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Unique identifier for a [`TeamInvitation`] aggregate (ADR-111 §Domain Model).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TeamInvitationId(pub Uuid);

impl TeamInvitationId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for TeamInvitationId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for TeamInvitationId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// User-facing slug of the form `t-{uuid}` (ADR-111 §Decision).
///
/// The slug is the public identifier for a team and is foreign-keyed into the
/// `tenants` table. Instances are created via [`TeamSlug::new`] from a
/// [`TeamId`], or via [`TeamSlug::parse`] when reconstructing from storage.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TeamSlug(String);

impl TeamSlug {
    /// Construct a team slug from a [`TeamId`]. Always produces a `t-{uuid}`
    /// string.
    pub fn new(id: TeamId) -> Self {
        Self(format!("t-{}", id.0))
    }

    /// Parse and validate a `t-{uuid}` slug. Returns `Err` if the string does
    /// not have the `t-` prefix or if the remainder is not a valid UUID.
    pub fn parse(s: &str) -> Result<Self, String> {
        let rest = s
            .strip_prefix("t-")
            .ok_or_else(|| format!("team slug must start with 't-': {s}"))?;
        Uuid::parse_str(rest).map_err(|e| format!("invalid team slug uuid: {e}"))?;
        Ok(Self(s.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Convert this slug to the matching [`TenantId`] used as the team's
    /// tenant anchor in the `tenants` table.
    pub fn to_tenant_id(&self) -> Result<TenantId, String> {
        TenantId::from_realm_slug(&self.0).map_err(|e| e.to_string())
    }
}

impl std::fmt::Display for TeamSlug {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

// ============================================================================
// Value Object — Roles, Statuses
// ============================================================================

/// Role of a [`Membership`] within a team (ADR-111 §Domain Model).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MembershipRole {
    /// Exactly one per team; same user as [`Team::owner_user_id`]. Cannot be
    /// demoted through role change — owner transfer is a distinct operation.
    Owner,
    /// Can manage members and invitations; cannot change billing.
    Admin,
    /// Can access team resources; cannot manage membership.
    Member,
}

impl MembershipRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            MembershipRole::Owner => "owner",
            MembershipRole::Admin => "admin",
            MembershipRole::Member => "member",
        }
    }

    /// `true` if this role may manage membership (invite, kick, change role).
    /// Both Owner and Admin qualify.
    pub fn can_manage_membership(&self) -> bool {
        matches!(self, MembershipRole::Owner | MembershipRole::Admin)
    }
}

impl std::str::FromStr for MembershipRole {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "owner" => Ok(MembershipRole::Owner),
            "admin" => Ok(MembershipRole::Admin),
            "member" => Ok(MembershipRole::Member),
            other => Err(format!("unknown membership role: {other}")),
        }
    }
}

/// Lifecycle state of a [`Membership`] (ADR-111 §Domain Model).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MembershipStatus {
    Active,
    Revoked,
}

impl MembershipStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            MembershipStatus::Active => "active",
            MembershipStatus::Revoked => "revoked",
        }
    }
}

impl std::str::FromStr for MembershipStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "active" => Ok(MembershipStatus::Active),
            "revoked" => Ok(MembershipStatus::Revoked),
            other => Err(format!("unknown membership status: {other}")),
        }
    }
}

/// Lifecycle state of a [`Team`] (ADR-111 §Team Status).
///
/// A team is `Active` by default. When a team's billing subscription lapses
/// (Stripe webhook reports past-due beyond grace, or admin intervention),
/// Phase 4 transitions the team to `Suspended` — which gates member access
/// to team resources without destroying the team or its data.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TeamStatus {
    #[default]
    Active,
    Suspended,
}

impl TeamStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            TeamStatus::Active => "active",
            TeamStatus::Suspended => "suspended",
        }
    }
}

impl std::str::FromStr for TeamStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "active" => Ok(TeamStatus::Active),
            "suspended" => Ok(TeamStatus::Suspended),
            other => Err(format!("unknown team status: {other}")),
        }
    }
}

/// Lifecycle state of a [`TeamInvitation`] (ADR-111 §Domain Model).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InvitationStatus {
    Pending,
    Accepted,
    Cancelled,
    Expired,
}

impl InvitationStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            InvitationStatus::Pending => "pending",
            InvitationStatus::Accepted => "accepted",
            InvitationStatus::Cancelled => "cancelled",
            InvitationStatus::Expired => "expired",
        }
    }
}

impl std::str::FromStr for InvitationStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "pending" => Ok(InvitationStatus::Pending),
            "accepted" => Ok(InvitationStatus::Accepted),
            "cancelled" => Ok(InvitationStatus::Cancelled),
            "expired" => Ok(InvitationStatus::Expired),
            other => Err(format!("unknown invitation status: {other}")),
        }
    }
}

// ============================================================================
// Domain Events
// ============================================================================

/// Domain events published by team-tenancy state transitions (ADR-111
/// §Domain Events).
///
/// Emitted by aggregate methods and drained via `take_events` at the aggregate
/// boundary for publication through the event bus.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TeamEvent {
    TeamProvisioned {
        team_id: TeamId,
        tenant_id: TenantId,
        owner_user_id: String,
        tier: TenantTier,
        provisioned_at: DateTime<Utc>,
    },
    InvitationSent {
        invitation_id: TeamInvitationId,
        team_id: TeamId,
        invitee_email: String,
        invited_by: String,
        sent_at: DateTime<Utc>,
    },
    InvitationAccepted {
        invitation_id: TeamInvitationId,
        team_id: TeamId,
        user_id: String,
        accepted_at: DateTime<Utc>,
    },
    InvitationCancelled {
        invitation_id: TeamInvitationId,
        team_id: TeamId,
        cancelled_by: String,
        cancelled_at: DateTime<Utc>,
    },
    InvitationExpired {
        invitation_id: TeamInvitationId,
        team_id: TeamId,
        expired_at: DateTime<Utc>,
    },
    MembershipRevoked {
        team_id: TeamId,
        user_id: String,
        revoked_by: String,
        revoked_at: DateTime<Utc>,
    },
    MembershipRoleChanged {
        team_id: TeamId,
        user_id: String,
        from_role: MembershipRole,
        to_role: MembershipRole,
        changed_by: String,
        changed_at: DateTime<Utc>,
    },
    SeatCountChanged {
        team_id: TeamId,
        previous_count: u32,
        new_count: u32,
        changed_at: DateTime<Utc>,
    },
    /// Team lifecycle status transitioned between Active and Suspended
    /// (ADR-111 §Team Status). Emitted by [`Team::suspend`] and
    /// [`Team::resume`].
    StatusChanged {
        team_id: TeamId,
        previous: TeamStatus,
        current: TeamStatus,
        changed_at: DateTime<Utc>,
    },
    /// The Owner offered the team to a member (ADR-111, Update
    /// `ownership-transfer-2026-12-31`).
    OwnershipOffered {
        offer_id: Uuid,
        team_id: TeamId,
        from_user_id: String,
        to_user_id: String,
        offered_at: DateTime<Utc>,
    },
    /// An offer ended and the team stayed as it was.
    OwnershipOfferClosed {
        offer_id: Uuid,
        team_id: TeamId,
        to_user_id: String,
        outcome: OfferStatus,
        /// Who ended it; `None` when it lapsed.
        closed_by: Option<String>,
        closed_at: DateTime<Utc>,
    },
    /// The receiver accepted: they are the Owner now, and who offered is an
    /// Admin.
    OwnershipTransferred {
        offer_id: Uuid,
        team_id: TeamId,
        from_user_id: String,
        to_user_id: String,
        transferred_at: DateTime<Utc>,
    },
    TenantContextSwitched {
        caller_user_id: String,
        from_tenant_id: TenantId,
        to_tenant_id: TenantId,
        /// The header that triggered the switch (always `"X-Tenant-Id"` for
        /// team-context switches — operator and service-account paths have
        /// their own audit trails).
        via_header: String,
        switched_at: DateTime<Utc>,
    },
}

// ============================================================================
// Aggregate Root — Team
// ============================================================================

/// Why a team is suspended (ADR-111 §Colony Suspension), as the API names it.
pub const SUSPENSION_REASON: &str = "owner_subscription_below_business";

/// Aggregate root for a team tenant (ADR-111 §Domain Model).
///
/// A team wraps a [`TenantId`] (`t-{uuid}`) and owns the tier, owner, and
/// display metadata. The Stripe subscription is keyed on `tenant_id` via the
/// existing [`TenantSubscription`](crate::domain::billing::TenantSubscription)
/// record; seat synchronization is the responsibility of `BillingService`.
#[derive(Debug, Clone)]
pub struct Team {
    pub id: TeamId,
    pub slug: TeamSlug,
    pub display_name: String,
    pub owner_user_id: String,
    pub tier: TenantTier,
    pub tenant_id: TenantId,
    /// Current lifecycle status (ADR-111 §Team Status). New teams default to
    /// [`TeamStatus::Active`]; Phase 4 billing enforcement flips this to
    /// [`TeamStatus::Suspended`] when a subscription lapses.
    pub status: TeamStatus,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Event buffer. Drained via [`take_events`](Self::take_events) at the
    /// aggregate boundary.
    pub domain_events: Vec<TeamEvent>,
}

impl Team {
    /// Provision a new team. Rejects the Free tier (ADR-111 §Tier Gating).
    ///
    /// Emits a [`TeamEvent::TeamProvisioned`] event.
    pub fn provision(
        display_name: String,
        owner_user_id: String,
        tier: TenantTier,
    ) -> Result<Self, String> {
        if matches!(tier, TenantTier::Free) {
            return Err("teams cannot be provisioned on the Free tier".to_string());
        }
        if matches!(tier, TenantTier::System) {
            return Err("teams cannot be provisioned on the System tier".to_string());
        }
        if display_name.trim().is_empty() {
            return Err("team display_name must not be empty".to_string());
        }
        if owner_user_id.trim().is_empty() {
            return Err("team owner_user_id must not be empty".to_string());
        }

        let id = TeamId::new();
        let slug = TeamSlug::new(id);
        let tenant_id = slug.to_tenant_id()?;
        let now = Utc::now();

        let mut team = Self {
            id,
            slug,
            display_name,
            owner_user_id: owner_user_id.clone(),
            tier,
            tenant_id: tenant_id.clone(),
            status: TeamStatus::Active,
            created_at: now,
            updated_at: now,
            domain_events: Vec::new(),
        };
        team.domain_events.push(TeamEvent::TeamProvisioned {
            team_id: id,
            tenant_id,
            owner_user_id,
            tier,
            provisioned_at: now,
        });
        Ok(team)
    }

    /// Transition this team to [`TeamStatus::Suspended`] (ADR-111 §Team
    /// Status). Idempotent — calling `suspend()` on an already-suspended
    /// team is a no-op and emits no event.
    pub fn suspend(&mut self) -> Result<(), String> {
        if self.status == TeamStatus::Suspended {
            return Ok(());
        }
        let previous = self.status;
        self.status = TeamStatus::Suspended;
        self.updated_at = Utc::now();
        self.domain_events.push(TeamEvent::StatusChanged {
            team_id: self.id,
            previous,
            current: self.status,
            changed_at: self.updated_at,
        });
        Ok(())
    }

    /// Transition this team to [`TeamStatus::Active`] (ADR-111 §Team Status).
    /// Idempotent — calling `resume()` on an already-active team is a no-op
    /// and emits no event.
    pub fn resume(&mut self) -> Result<(), String> {
        if self.status == TeamStatus::Active {
            return Ok(());
        }
        let previous = self.status;
        self.status = TeamStatus::Active;
        self.updated_at = Utc::now();
        self.domain_events.push(TeamEvent::StatusChanged {
            team_id: self.id,
            previous,
            current: self.status,
            changed_at: self.updated_at,
        });
        Ok(())
    }

    /// When this team was suspended; `None` for an active one. A team is
    /// saved again only when its status changes, so its last change is that.
    pub fn suspended_since(&self) -> Option<DateTime<Utc>> {
        (self.status == TeamStatus::Suspended).then_some(self.updated_at)
    }

    /// Drain and return the buffered [`TeamEvent`]s. The application service
    /// calls this at the aggregate boundary to publish them.
    pub fn take_events(&mut self) -> Vec<TeamEvent> {
        std::mem::take(&mut self.domain_events)
    }

    /// Return the tier-specific seat cap (ADR-111 §Tier Gating).
    ///
    /// Business and Enterprise have no hard seat cap — owners may purchase
    /// extra seats beyond the included count. Free, Pro, and System tiers
    /// cannot own a colony (see [`TenantTier::allows_colony`]).
    ///
    /// - Business: unlimited (`u32::MAX`)
    /// - Enterprise: unlimited (`u32::MAX`)
    /// - Free / Pro / System: 0 (no colony — teams cannot exist on these tiers)
    pub fn max_seats(&self) -> u32 {
        match self.tier {
            TenantTier::Business | TenantTier::Enterprise => u32::MAX,
            TenantTier::Free | TenantTier::Pro | TenantTier::System => 0,
        }
    }
}

// ============================================================================
// Value Object — Membership
// ============================================================================

/// Membership of a user in a team (ADR-111 §Domain Model).
///
/// Identified by the composite key `(team_id, user_id)`. Not an aggregate
/// root — its lifecycle is driven from the [`Team`] aggregate via the
/// application service.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Membership {
    pub team_id: TeamId,
    pub user_id: String,
    pub role: MembershipRole,
    pub status: MembershipStatus,
    pub joined_at: DateTime<Utc>,
    pub revoked_at: Option<DateTime<Utc>>,
}

impl Membership {
    /// Construct an active membership.
    pub fn new_active(team_id: TeamId, user_id: String, role: MembershipRole) -> Self {
        Self {
            team_id,
            user_id,
            role,
            status: MembershipStatus::Active,
            joined_at: Utc::now(),
            revoked_at: None,
        }
    }
}

// ============================================================================
// Value object — InvitationTokenDigest
// ============================================================================

/// What `team_invitations.token_hash` holds: the SHA-256 digest of an
/// invitation token, written `sha256:` followed by 64 lowercase hex digits.
///
/// The token itself is never stored. Accepting an invitation takes the
/// token, and the invitation is found by the digest of the token presented,
/// so the stored value cannot be used in the token's place. The token has
/// 256 bits that cannot be guessed without the invitation key, so a plain
/// SHA-256 is enough and needs no key of its own; it is also what migration
/// 033 computes in SQL for the rows stored before it.
///
/// The only way to make one is [`of`](Self::of), from a token, or
/// [`from_stored`](Self::from_stored), which refuses anything that is not a
/// digest in this form. So a token cannot be stored in its place by mistake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvitationTokenDigest(String);

impl InvitationTokenDigest {
    /// The prefix every stored digest starts with. A token is hex digits
    /// only, so it never does.
    pub const PREFIX: &'static str = "sha256:";

    /// The digest of `token`.
    pub fn of(token: &SensitiveString) -> Self {
        // Read to digest the token; the digest is what is stored and looked up.
        let digest = Sha256::digest(token.expose().as_bytes());
        Self(format!("{}{}", Self::PREFIX, hex::encode(digest)))
    }

    /// A digest as read back from storage. Refuses a value that is not
    /// `sha256:` followed by 64 lowercase hex digits.
    pub fn from_stored(stored: String) -> Result<Self, String> {
        let well_formed = stored.strip_prefix(Self::PREFIX).is_some_and(|hex| {
            hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        });
        if well_formed {
            Ok(Self(stored))
        } else {
            Err("stored invitation token digest is not in the form sha256:<64 hex>".to_string())
        }
    }

    /// The digest as stored.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

// ============================================================================
// Aggregate — TeamInvitation
// ============================================================================

/// Team invitation aggregate (ADR-111 §Domain Model).
///
/// Lifecycle: `Pending → Accepted | Cancelled | Expired` (single transition
/// from `Pending`). Transitions are guarded by the methods below.
#[derive(Debug, Clone)]
pub struct TeamInvitation {
    pub id: TeamInvitationId,
    pub team_id: TeamId,
    pub invitee_email: String,
    /// The digest of the invitation token. The token itself is not kept.
    pub token_hash: InvitationTokenDigest,
    pub status: InvitationStatus,
    pub expires_at: DateTime<Utc>,
    pub invited_by: String,
    pub created_at: DateTime<Utc>,
    pub accepted_at: Option<DateTime<Utc>>,
    pub cancelled_at: Option<DateTime<Utc>>,
    /// Event buffer. Drained via [`take_events`](Self::take_events) at the
    /// aggregate boundary.
    pub domain_events: Vec<TeamEvent>,
}

impl TeamInvitation {
    /// Construct a fresh [`InvitationStatus::Pending`] invitation and buffer
    /// a [`TeamEvent::InvitationSent`] event.
    pub fn send(
        team_id: TeamId,
        invitee_email: String,
        token_hash: InvitationTokenDigest,
        invited_by: String,
        expires_at: DateTime<Utc>,
    ) -> Self {
        let id = TeamInvitationId::new();
        let now = Utc::now();
        let mut inv = Self {
            id,
            team_id,
            invitee_email: invitee_email.clone(),
            token_hash,
            status: InvitationStatus::Pending,
            expires_at,
            invited_by: invited_by.clone(),
            created_at: now,
            accepted_at: None,
            cancelled_at: None,
            domain_events: Vec::new(),
        };
        inv.domain_events.push(TeamEvent::InvitationSent {
            invitation_id: id,
            team_id,
            invitee_email,
            invited_by,
            sent_at: now,
        });
        inv
    }

    /// Transition `Pending → Accepted`. Guarded: fails if not Pending or
    /// expired.
    pub fn accept(&mut self, user_id: String) -> Result<(), String> {
        if self.status != InvitationStatus::Pending {
            return Err(format!(
                "invitation is not pending (status={})",
                self.status.as_str()
            ));
        }
        let now = Utc::now();
        if now >= self.expires_at {
            return Err("invitation has expired".to_string());
        }
        self.status = InvitationStatus::Accepted;
        self.accepted_at = Some(now);
        self.domain_events.push(TeamEvent::InvitationAccepted {
            invitation_id: self.id,
            team_id: self.team_id,
            user_id,
            accepted_at: now,
        });
        Ok(())
    }

    /// Transition `Pending → Cancelled`. Guarded: fails if not Pending.
    pub fn cancel(&mut self, cancelled_by: String) -> Result<(), String> {
        if self.status != InvitationStatus::Pending {
            return Err(format!(
                "invitation is not pending (status={})",
                self.status.as_str()
            ));
        }
        let now = Utc::now();
        self.status = InvitationStatus::Cancelled;
        self.cancelled_at = Some(now);
        self.domain_events.push(TeamEvent::InvitationCancelled {
            invitation_id: self.id,
            team_id: self.team_id,
            cancelled_by,
            cancelled_at: now,
        });
        Ok(())
    }

    /// Transition `Pending → Expired`. Guarded: fails if not Pending.
    pub fn expire(&mut self) -> Result<(), String> {
        if self.status != InvitationStatus::Pending {
            return Err(format!(
                "invitation is not pending (status={})",
                self.status.as_str()
            ));
        }
        let now = Utc::now();
        self.status = InvitationStatus::Expired;
        self.domain_events.push(TeamEvent::InvitationExpired {
            invitation_id: self.id,
            team_id: self.team_id,
            expired_at: now,
        });
        Ok(())
    }

    /// Drain and return the buffered [`TeamEvent`]s.
    pub fn take_events(&mut self) -> Vec<TeamEvent> {
        std::mem::take(&mut self.domain_events)
    }

    /// `true` if the invitation is pending and not yet past its expiry.
    pub fn is_redeemable(&self) -> bool {
        self.status == InvitationStatus::Pending && Utc::now() < self.expires_at
    }
}

// ============================================================================
// Repository Traits
// ============================================================================

/// Persistence interface for the [`Team`] aggregate (ADR-111 §Domain Model).
#[async_trait]
pub trait TeamRepository: Send + Sync {
    async fn save(&self, team: &Team) -> Result<(), RepositoryError>;
    async fn find_by_id(&self, id: &TeamId) -> Result<Option<Team>, RepositoryError>;
    async fn find_by_slug(&self, slug: &TeamSlug) -> Result<Option<Team>, RepositoryError>;
    async fn find_by_owner(&self, owner_user_id: &str) -> Result<Vec<Team>, RepositoryError>;
    /// Look up the team anchored at a given tenant id (ADR-111). Used to
    /// resolve a team aggregate from its backing `tenants` row — for example
    /// when a subscription webhook keyed on `tenant_id` needs to locate the
    /// corresponding [`Team`].
    async fn find_by_tenant_id(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Option<Team>, RepositoryError>;
    async fn delete(&self, id: &TeamId) -> Result<(), RepositoryError>;
}

/// Persistence interface for [`Membership`] value objects (ADR-111).
///
/// Membership is identified by the composite key `(team_id, user_id)` and
/// never lives outside a team context. This trait is the authorization
/// primitive for `X-Tenant-Id` team-context resolution — see
/// [`is_active_member`](MembershipRepository::is_active_member).
#[async_trait]
pub trait MembershipRepository: Send + Sync {
    /// Store `membership`. The Owner's role is not taken by it: that is an
    /// error, for it moves only by a handover of the team.
    async fn save(&self, membership: &Membership) -> Result<(), RepositoryError>;
    async fn find_by_team(&self, team_id: &TeamId) -> Result<Vec<Membership>, RepositoryError>;
    async fn find_by_user(&self, user_id: &str) -> Result<Vec<Membership>, RepositoryError>;

    /// Return every **active** membership for a user, filtering out revoked
    /// rows (ADR-111). Phase 3's `EffectiveTierService` uses this to compute
    /// the set of colonies currently covering a user.
    async fn find_active_for_user(&self, user_id: &str)
        -> Result<Vec<Membership>, RepositoryError>;

    /// Return the `t-{uuid}` tenant slugs of every team the user is currently
    /// an **active** member of. Used to populate the `team_memberships` JWT
    /// claim — the upstream MCP middleware reads this list to authorize
    /// tenant-scoped tool calls (a missing entry causes a fail-closed 403).
    ///
    /// Implementations SHOULD push this down to the database (JOIN
    /// `team_memberships` against `teams` and project the slug column) rather
    /// than fan out via `find_by_id` per row, but the default contract only
    /// requires that the returned slugs match the active memberships.
    async fn find_active_team_tenants_for_user(
        &self,
        user_id: &str,
    ) -> Result<Vec<String>, RepositoryError>;

    /// Authorization primitive for team-context `X-Tenant-Id` switching.
    /// Returns `true` iff the user currently has an Active membership on the
    /// given team.
    async fn is_active_member(
        &self,
        user_id: &str,
        team_id: &TeamId,
    ) -> Result<bool, RepositoryError>;

    /// Count the active memberships for a team (ADR-111 §Billing Model —
    /// drives Stripe seat synchronization).
    async fn count_active(&self, team_id: &TeamId) -> Result<u32, RepositoryError>;

    /// Transition a membership to [`MembershipStatus::Revoked`]. The seat
    /// count it leaves and the bill it owes at Stripe are stored with it, or
    /// nothing is (DEC-111 clause 4). An offer of the team to them ends. The
    /// Owner's membership is not ended by it: that is an error.
    async fn revoke(&self, team_id: &TeamId, user_id: &str) -> Result<(), RepositoryError>;
}

/// Persistence interface for the [`TeamInvitation`] aggregate (ADR-111).
#[async_trait]
pub trait TeamInvitationRepository: Send + Sync {
    async fn save(&self, invitation: &TeamInvitation) -> Result<(), RepositoryError>;
    async fn find_by_id(
        &self,
        id: &TeamInvitationId,
    ) -> Result<Option<TeamInvitation>, RepositoryError>;
    /// Find the invitation whose stored digest is `token_hash`.
    async fn find_by_token_hash(
        &self,
        token_hash: &InvitationTokenDigest,
    ) -> Result<Option<TeamInvitation>, RepositoryError>;
    async fn find_pending_by_team(
        &self,
        team_id: &TeamId,
    ) -> Result<Vec<TeamInvitation>, RepositoryError>;
    /// Accept a pending invitation and store `membership`, the seat count it
    /// leaves and the bill it owes at Stripe: all of it or nothing (DEC-111
    /// clause 4).
    /// Someone who is an active member already keeps the role they have.
    /// Answers the membership as it is stored; `None`, with nothing stored,
    /// when the invitation is no longer pending or has expired.
    async fn accept(
        &self,
        id: &TeamInvitationId,
        membership: &Membership,
    ) -> Result<Option<Membership>, RepositoryError>;
    /// Cancel a pending invitation; `false` when it is no longer pending.
    async fn cancel(&self, id: &TeamInvitationId) -> Result<bool, RepositoryError>;
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn digest_of(token: &str) -> InvitationTokenDigest {
        InvitationTokenDigest::of(&SensitiveString::new(token))
    }

    #[test]
    fn team_invitation_debug_does_not_print_the_token() {
        let invitation = TeamInvitation::send(
            TeamId::new(),
            "invitee@example.com".to_string(),
            digest_of("Mk7-team-invitation-token-marker"),
            "user-1".to_string(),
            Utc::now(),
        );
        let printed = format!("{invitation:?}");
        assert!(
            !printed.contains("Mk7-team-invitation-token-marker"),
            "TeamInvitation's Debug printed its token: {printed}"
        );
        assert!(
            printed.contains("invitee@example.com"),
            "Debug lost the invitee: {printed}"
        );
    }

    /// The digest is `sha256:` and the lowercase hex SHA-256 of the token's
    /// text: the form migration 033 writes with
    /// `'sha256:' || encode(sha256(convert_to(token, 'UTF8')), 'hex')`.
    /// The expected value is SHA-256 of "abc" (FIPS 180-2, appendix B.1).
    #[test]
    fn invitation_token_digest_is_sha256_hex_of_the_token() {
        let digest = digest_of("abc");
        assert_eq!(
            digest.as_str(),
            "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_ne!(digest, digest_of("abd"));
    }

    #[test]
    fn invitation_token_digest_from_stored_takes_only_a_digest() {
        let digest = digest_of("token-a");
        assert_eq!(
            InvitationTokenDigest::from_stored(digest.as_str().to_string()),
            Ok(digest)
        );
        // A token as the column held it before migration 033: 64 hex digits.
        let token = "a".repeat(64);
        assert!(InvitationTokenDigest::from_stored(token.clone()).is_err());
        for refused in [
            String::new(),
            "sha256:".to_string(),
            format!("sha256:{}", "A".repeat(64)),
            format!("sha256:{}", "a".repeat(63)),
            format!("sha256:{}", "a".repeat(65)),
            format!("sha256:{}g", "a".repeat(63)),
            format!("sha512:{token}"),
        ] {
            assert!(
                InvitationTokenDigest::from_stored(refused.clone()).is_err(),
                "from_stored accepted {refused:?}"
            );
        }
    }

    #[test]
    fn slug_roundtrip() {
        let id = TeamId::new();
        let slug = TeamSlug::new(id);
        let parsed = TeamSlug::parse(slug.as_str()).unwrap();
        assert_eq!(slug, parsed);
        assert!(slug.as_str().starts_with("t-"));
    }

    #[test]
    fn slug_rejects_wrong_prefix() {
        assert!(TeamSlug::parse("u-12345").is_err());
        assert!(TeamSlug::parse("bogus").is_err());
    }

    #[test]
    fn provision_rejects_free_tier() {
        let err = Team::provision("My Team".into(), "user-1".into(), TenantTier::Free);
        assert!(err.is_err());
    }

    #[test]
    fn provision_emits_team_provisioned() {
        let mut team = Team::provision("My Team".into(), "user-1".into(), TenantTier::Pro).unwrap();
        assert_eq!(team.tier, TenantTier::Pro);
        assert!(team.slug.as_str().starts_with("t-"));
        let events = team.take_events();
        assert_eq!(events.len(), 1);
        assert!(matches!(events[0], TeamEvent::TeamProvisioned { .. }));
    }

    #[test]
    fn max_seats_matches_tier_gating() {
        // Pro cannot own a colony at the application layer (team_service),
        // but domain-level Team::provision doesn't gate — so we can still
        // construct one here and assert it has no seats.
        let pro = Team::provision("p".into(), "u".into(), TenantTier::Pro).unwrap();
        let biz = Team::provision("b".into(), "u".into(), TenantTier::Business).unwrap();
        let ent = Team::provision("e".into(), "u".into(), TenantTier::Enterprise).unwrap();
        assert_eq!(pro.max_seats(), 0);
        assert_eq!(biz.max_seats(), u32::MAX);
        assert_eq!(ent.max_seats(), u32::MAX);
    }

    #[test]
    fn invitation_accept_from_pending_emits_event() {
        let team_id = TeamId::new();
        let mut inv = TeamInvitation::send(
            team_id,
            "alice@example.com".into(),
            digest_of("token-a"),
            "owner-1".into(),
            Utc::now() + chrono::Duration::days(7),
        );
        let _sent = inv.take_events();
        inv.accept("alice".into()).unwrap();
        let events = inv.take_events();
        assert_eq!(events.len(), 1);
        assert!(matches!(events[0], TeamEvent::InvitationAccepted { .. }));
        assert_eq!(inv.status, InvitationStatus::Accepted);
    }

    #[test]
    fn invitation_accept_rejects_expired() {
        let team_id = TeamId::new();
        let mut inv = TeamInvitation::send(
            team_id,
            "alice@example.com".into(),
            digest_of("token-a"),
            "owner-1".into(),
            Utc::now() - chrono::Duration::days(1),
        );
        assert!(inv.accept("alice".into()).is_err());
    }

    #[test]
    fn invitation_double_transition_rejected() {
        let team_id = TeamId::new();
        let mut inv = TeamInvitation::send(
            team_id,
            "alice@example.com".into(),
            digest_of("token-a"),
            "owner-1".into(),
            Utc::now() + chrono::Duration::days(7),
        );
        inv.cancel("owner-1".into()).unwrap();
        assert!(inv.accept("alice".into()).is_err());
        assert!(inv.expire().is_err());
    }

    #[test]
    fn membership_role_manage_gates() {
        assert!(MembershipRole::Owner.can_manage_membership());
        assert!(MembershipRole::Admin.can_manage_membership());
        assert!(!MembershipRole::Member.can_manage_membership());
    }

    #[test]
    fn team_provision_defaults_to_active_status() {
        let team =
            Team::provision("My Team".into(), "user-1".into(), TenantTier::Business).unwrap();
        assert_eq!(team.status, TeamStatus::Active);
    }

    #[test]
    fn team_suspend_emits_status_changed_event() {
        let mut team =
            Team::provision("My Team".into(), "user-1".into(), TenantTier::Business).unwrap();
        // Drain the provisioning event so the assertion targets suspend's event.
        let _ = team.take_events();
        team.suspend().unwrap();
        assert_eq!(team.status, TeamStatus::Suspended);
        let events = team.take_events();
        assert_eq!(events.len(), 1);
        match &events[0] {
            TeamEvent::StatusChanged {
                previous, current, ..
            } => {
                assert_eq!(*previous, TeamStatus::Active);
                assert_eq!(*current, TeamStatus::Suspended);
            }
            other => panic!("expected StatusChanged, got {other:?}"),
        }
    }

    #[test]
    fn team_suspend_is_idempotent() {
        let mut team =
            Team::provision("My Team".into(), "user-1".into(), TenantTier::Business).unwrap();
        let _ = team.take_events();
        team.suspend().unwrap();
        let _ = team.take_events();
        // Second suspend must be a no-op — no state change, no event.
        team.suspend().unwrap();
        assert_eq!(team.status, TeamStatus::Suspended);
        assert!(team.take_events().is_empty());
    }

    #[test]
    fn team_resume_is_idempotent() {
        let mut team =
            Team::provision("My Team".into(), "user-1".into(), TenantTier::Business).unwrap();
        let _ = team.take_events();
        // Already Active — resume must be a no-op.
        team.resume().unwrap();
        assert_eq!(team.status, TeamStatus::Active);
        assert!(team.take_events().is_empty());

        // Suspend then resume emits exactly one event for the resume.
        team.suspend().unwrap();
        let _ = team.take_events();
        team.resume().unwrap();
        let events = team.take_events();
        assert_eq!(events.len(), 1);
        assert!(matches!(events[0], TeamEvent::StatusChanged { .. }));

        // Second resume is a no-op.
        team.resume().unwrap();
        assert!(team.take_events().is_empty());
    }

    /// Regression: `TeamEvent` derives `Deserialize` and must be fully
    /// deserializable as an owned value. Previously `via_header` was typed
    /// `&'static str`, which forced the derived `Deserialize<'de>` impl to
    /// require `'de: 'static` and broke doc/check builds with
    /// "lifetime may not live long enough". `via_header` is now `String`.
    #[test]
    fn tenant_context_switched_event_round_trips_serde() {
        let from = TenantId::consumer();
        let to = TenantId::consumer();
        let event = TeamEvent::TenantContextSwitched {
            caller_user_id: "user-123".to_string(),
            from_tenant_id: from,
            to_tenant_id: to,
            via_header: "X-Tenant-Id".to_string(),
            switched_at: Utc::now(),
        };
        let json = serde_json::to_string(&event).unwrap();
        let restored: TeamEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(event, restored);
    }
}

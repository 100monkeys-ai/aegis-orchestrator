// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A person's tier: the one place it is decided
//!
//! Every limit and feature gate derived from a person's Zaru tier (git
//! repository bindings, scripts, volumes and storage, canvas sessions, tool
//! discovery, SEAL rate limits, the agent and execution quotas of a person's
//! own tenant) resolves the tier here, from the database, at the moment it
//! is needed (AEGIS ADR-081, Update of 2026-12-12).
//!
//! The rule is ADR-111 Phase 3's effective tier: the highest of the person's
//! own subscription (their `u-{hex}` tenant's, when Active or Trialing) and
//! the tier of every active team they are an active member of, which is what
//! its owner's own subscription, or its own, pays for. So a limit
//! set by a Business team reaches its members' personal workspaces. A plan an
//! operator gave the team counts for its members as a paid one does (ADR-111,
//! Update `plan-by-hand-2026-12-23`, G5).
//! Jeshua, 2026-12-12: "I think all limits should trickle down from business
//! to personal accounts." and "We may tighten this in the future, but for
//! now it makes it coherent."
//!
//! A tier stored beside a credential when it was issued is never read for a
//! limit: it goes stale the moment the person's subscription or memberships
//! change. A Keycloak `zaru_tier` claim is the same rule's output written for
//! clients ([`super::effective_tier_service`]); the orchestrator reads the
//! database instead.
//!
//! One reader remembers the answer: the REST authentication path holds a
//! request's identity to a tier read at most 30 s earlier
//! ([`super::request_context_cache`], ADR-081 Update of 2026-12-13). A tier
//! that could not be read is never remembered; this node's team events
//! (a revoked membership, a team suspended or resumed, an accepted
//! invitation) forget it at once; a change on another node, or a
//! subscription change, reaches that path within the 30 s. Every other
//! reader (quotas, API keys, attestation, billing) reads the database each
//! time.

use std::sync::Arc;

use async_trait::async_trait;

use crate::domain::iam::{IdentityKind, UserIdentity, ZaruTier};
use crate::domain::repository::RepositoryError;
use crate::domain::team::{MembershipRepository, Team, TeamId, TeamRepository, TeamStatus};
use crate::domain::tenancy::TenantTier;
use crate::domain::tenant::TenantId;
use crate::infrastructure::repositories::BillingRepository;

/// Why a person's tier could not be resolved. A caller refuses the request
/// rather than guess a tier.
#[derive(Debug, thiserror::Error)]
pub enum PersonTierError {
    #[error("the person's tier could not be read: {0}")]
    Repository(String),
    #[error("not a person's id: {0}")]
    NotAPerson(String),
}

impl From<RepositoryError> for PersonTierError {
    fn from(e: RepositoryError) -> Self {
        PersonTierError::Repository(e.to_string())
    }
}

/// The source of a person's tier. Production is [`RepositoryPersonTiers`];
/// tests substitute a table.
#[async_trait]
pub trait PersonTiers: Send + Sync {
    /// The person's tier: the highest of their own subscription and their
    /// active teams' tiers.
    async fn tier_of(&self, user_id: &str) -> Result<ZaruTier, PersonTierError>;

    /// The tier the team `tenant_id` has from its owner (AEGIS ADR-111;
    /// aegis-architecture Q-3): the owner's own Business or Enterprise
    /// subscription while it is active, never their effective tier, which
    /// another team may have given them. `None` when it gives the team
    /// nothing, and from a source that knows no teams (a test's table).
    async fn tier_from_team_owner(
        &self,
        _tenant_id: &TenantId,
    ) -> Result<Option<TenantTier>, PersonTierError> {
        Ok(None)
    }

    /// The team's own tier, or the plan an operator gave it where that is
    /// higher, which what its members share is held to (ADR-078 SD5). `None` for no such team, and from a source that knows
    /// no teams.
    async fn tier_of_team(&self, _team: uuid::Uuid) -> Result<Option<ZaruTier>, PersonTierError> {
        Ok(None)
    }
}

/// Hold `identity` to its person's tier: a consumer's `zaru_tier`, whatever
/// its credential carried (a token's claim), becomes the tier read now.
/// Any other identity is unchanged.
pub async fn hold_to_person_tier(
    tiers: &dyn PersonTiers,
    identity: &mut UserIdentity,
) -> Result<(), PersonTierError> {
    if let IdentityKind::ConsumerUser { zaru_tier, .. } = &mut identity.identity_kind {
        *zaru_tier = tiers.tier_of(&identity.sub).await?;
    }
    Ok(())
}

/// The tier a person's own tenant (`u-{hex}`) is held to: its person's tier.
/// `None` for any other tenant: a team's follows its owner
/// ([`PersonTiers::tier_from_team_owner`]), an enterprise realm's its own
/// subscription.
pub async fn tier_of_personal_tenant(
    tiers: &dyn PersonTiers,
    tenant_id: &TenantId,
) -> Result<Option<ZaruTier>, PersonTierError> {
    match tenant_id.consumer_user_sub() {
        Some(user_id) => tiers.tier_of(&user_id).await.map(Some),
        None => Ok(None),
    }
}

/// The database's answer: the person's subscription, their memberships and
/// their teams.
pub struct RepositoryPersonTiers {
    team_repo: Arc<dyn TeamRepository>,
    membership_repo: Arc<dyn MembershipRepository>,
    billing_repo: Arc<dyn BillingRepository>,
}

impl RepositoryPersonTiers {
    pub fn new(
        team_repo: Arc<dyn TeamRepository>,
        membership_repo: Arc<dyn MembershipRepository>,
        billing_repo: Arc<dyn BillingRepository>,
    ) -> Self {
        Self {
            team_repo,
            membership_repo,
            billing_repo,
        }
    }
}

#[async_trait]
impl PersonTiers for RepositoryPersonTiers {
    async fn tier_of(&self, user_id: &str) -> Result<ZaruTier, PersonTierError> {
        effective_tier(
            self.team_repo.as_ref(),
            self.membership_repo.as_ref(),
            self.billing_repo.as_ref(),
            user_id,
        )
        .await
        .map(zaru_tier_of)
    }

    async fn tier_of_team(&self, team: uuid::Uuid) -> Result<Option<ZaruTier>, PersonTierError> {
        let Some(team) = self.team_repo.find_by_id(&TeamId(team)).await? else {
            return Ok(None);
        };
        let given = self.billing_repo.given_plan(&team.tenant_id).await?;
        let tier = given.map_or(team.tier, |plan| plan.tier.max(team.tier));
        Ok(Some(zaru_tier_of(tier)))
    }

    async fn tier_from_team_owner(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Option<TenantTier>, PersonTierError> {
        let Some(team) = self.team_repo.find_by_tenant_id(tenant_id).await? else {
            return Ok(None);
        };
        if team.status != TeamStatus::Active {
            return Ok(None);
        }
        // An owner without a person's id has no subscription of their own.
        let Ok(owners_tenant) = TenantId::for_consumer_user(&team.owner_user_id) else {
            return Ok(None);
        };
        Ok(self
            .billing_repo
            .get_subscription(&owners_tenant)
            .await?
            .filter(|sub| sub.status.is_active_or_trialing() && sub.tier.allows_colony())
            .map(|sub| sub.tier))
    }
}

/// The rule (ADR-111 Phase 3): the person's own subscription tier, raised
/// to the tier of each active team they are an active member of, or to the
/// plan an operator gave that team where it is higher. Shared by
/// [`RepositoryPersonTiers`] and the Keycloak claim's recompute, so the claim
/// and every limit follow one rule.
pub(crate) async fn effective_tier(
    team_repo: &dyn TeamRepository,
    membership_repo: &dyn MembershipRepository,
    billing_repo: &dyn BillingRepository,
    user_id: &str,
) -> Result<TenantTier, PersonTierError> {
    let mut effective = own_tier(billing_repo, user_id).await?;
    for membership in membership_repo.find_active_for_user(user_id).await? {
        let Some(team) = team_repo.find_by_id(&membership.team_id).await? else {
            continue; // a dangling membership
        };
        if team.status != TeamStatus::Active {
            continue;
        }
        // A team nothing pays for keeps the tier it was created at until the
        // daily job suspends it (ADR-111, Update `a-plan-ends-2026-12-23`).
        let paid = paid_tier_of_team(billing_repo, &team).await?;
        effective = effective.max(paid.unwrap_or(team.tier));
        if let Some(given) = billing_repo.given_plan(&team.tenant_id).await? {
            effective = effective.max(given.tier);
        }
    }
    Ok(effective)
}

/// The tier of the person's own subscription while it is active, else Free.
pub(crate) async fn own_tier(
    billing_repo: &dyn BillingRepository,
    user_id: &str,
) -> Result<TenantTier, PersonTierError> {
    let personal_tenant = TenantId::for_consumer_user(user_id)
        .map_err(|e| PersonTierError::NotAPerson(format!("{user_id}: {e}")))?;
    Ok(
        match billing_repo.get_subscription(&personal_tenant).await? {
            Some(sub) if sub.status.is_active_or_trialing() => sub.tier,
            _ => TenantTier::Free,
        },
    )
}

/// The tier that is paid for `team` now (ADR-111; aegis-architecture Q-3):
/// the higher of its owner's own active Business or Enterprise subscription
/// and its own. `None` when neither pays for a team. A plan an operator gave
/// it is not in it.
pub async fn paid_tier_of_team(
    billing_repo: &dyn BillingRepository,
    team: &Team,
) -> Result<Option<TenantTier>, RepositoryError> {
    // An owner without a person's id has no subscription of their own.
    let owners = TenantId::for_consumer_user(&team.owner_user_id).ok();
    let mut paid = None;
    for tenant_id in owners.iter().chain([&team.tenant_id]) {
        let tier = billing_repo
            .get_subscription(tenant_id)
            .await?
            .filter(|sub| sub.status.is_active_or_trialing() && sub.tier.allows_colony())
            .map(|sub| sub.tier);
        paid = paid.max(tier);
    }
    Ok(paid)
}

/// A tenant tier as the Zaru tier a person's limits are read for. The
/// system tier is unlimited, as Enterprise is.
pub fn zaru_tier_of(tier: TenantTier) -> ZaruTier {
    match tier {
        TenantTier::Free => ZaruTier::Free,
        TenantTier::Pro => ZaruTier::Pro,
        TenantTier::Business => ZaruTier::Business,
        TenantTier::Enterprise | TenantTier::System => ZaruTier::Enterprise,
    }
}

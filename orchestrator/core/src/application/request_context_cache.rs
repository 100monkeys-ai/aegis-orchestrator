// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The request context, remembered briefly
//!
//! Every authenticated REST request resolves two things before its handler
//! runs: the caller's person tier ([`super::person_tier`]) and, for a team
//! workspace, whether the caller is an active member of the team and whether
//! the team is suspended ([`crate::presentation::tenant_middleware`]). Each
//! is several database round trips. Measured on production on 2026-12-13
//! (`Server-Timing`, the approvals list): about 25 ms each on an idle node,
//! and 210 to 370 ms each while a node's storage refresh loaded the
//! database, on an empty list whose own query took 50 to 70 ms.
//!
//! So the request path remembers each answer for [`REQUEST_CONTEXT_TTL`]
//! (ADR-081, Update of 2026-12-13).
//! An answer this node learns has changed is forgotten at once
//! ([`forget_on_team_events`]): a revoked membership, a team suspended or
//! resumed, an accepted invitation. A change made on another node, or a
//! subscription change, reaches this node's requests within the TTL.
//!
//! Only answers that let a request through are remembered. A refusal (not a
//! member, a lookup that failed) is read again on the next request, so a
//! person who has just joined a team is let in at once.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use dashmap::DashMap;

use super::person_tier::{PersonTierError, PersonTiers};
use crate::domain::iam::ZaruTier;
use crate::domain::team::{TeamEvent, TeamId, TeamStatus};
use crate::domain::tenant::TenantId;
use crate::infrastructure::event_bus::{DomainEvent, EventBusError, EventReceiver};

/// How long the request path remembers a person's tier and their access to a
/// team.
pub const REQUEST_CONTEXT_TTL: Duration = Duration::from_secs(30);

fn fresh(at: Instant, ttl: Duration) -> bool {
    at.elapsed() < ttl
}

/// A person's tier as the request path reads it: [`PersonTiers`] remembered
/// per person for the TTL. Errors are not remembered.
pub struct CachedPersonTiers {
    inner: Arc<dyn PersonTiers>,
    ttl: Duration,
    tiers: DashMap<String, (ZaruTier, Instant)>,
}

impl CachedPersonTiers {
    pub fn new(inner: Arc<dyn PersonTiers>, ttl: Duration) -> Self {
        Self {
            inner,
            ttl,
            tiers: DashMap::new(),
        }
    }

    /// Forget `user_id`'s tier: the next request reads it again.
    pub fn forget(&self, user_id: &str) {
        self.tiers.remove(user_id);
    }

    /// Forget every tier (a team's status changed: each member's may have).
    pub fn forget_all(&self) {
        self.tiers.clear();
    }
}

#[async_trait]
impl PersonTiers for CachedPersonTiers {
    async fn tier_of(&self, user_id: &str) -> Result<ZaruTier, PersonTierError> {
        if let Some(entry) = self.tiers.get(user_id) {
            if fresh(entry.1, self.ttl) {
                return Ok(entry.0.clone());
            }
        }
        let tier = self.inner.tier_of(user_id).await?;
        self.tiers
            .insert(user_id.to_string(), (tier.clone(), Instant::now()));
        Ok(tier)
    }
}

/// A team a person was found to be an active member of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamAccess {
    pub team_id: TeamId,
    pub tenant_id: TenantId,
}

/// What a team tenant's suspension gate read: the team and its status, or
/// no team.
pub type ColonyStatus = Option<(TeamId, TeamStatus)>;

/// The tenant middleware's team lookups, remembered for the TTL: a person's
/// active membership of a team (by the slug their request names), and a
/// team tenant's status for the suspension gate.
pub struct TeamAccessCache {
    ttl: Duration,
    members: DashMap<(String, String), (TeamAccess, Instant)>,
    colonies: DashMap<TenantId, (ColonyStatus, Instant)>,
}

impl Default for TeamAccessCache {
    fn default() -> Self {
        Self::new(REQUEST_CONTEXT_TTL)
    }
}

impl TeamAccessCache {
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            members: DashMap::new(),
            colonies: DashMap::new(),
        }
    }

    /// The team `sub` was found to be an active member of, by the slug
    /// their request named, when that was found within the TTL.
    pub fn member(&self, sub: &str, slug: &str) -> Option<TeamAccess> {
        let entry = self.members.get(&(sub.to_string(), slug.to_string()))?;
        fresh(entry.1, self.ttl).then(|| entry.0.clone())
    }

    pub fn remember_member(&self, sub: &str, slug: &str, access: TeamAccess) {
        self.members.insert(
            (sub.to_string(), slug.to_string()),
            (access, Instant::now()),
        );
    }

    /// A team tenant's status as the suspension gate last read it, when
    /// read within the TTL.
    pub fn colony(&self, tenant_id: &TenantId) -> Option<ColonyStatus> {
        let entry = self.colonies.get(tenant_id)?;
        fresh(entry.1, self.ttl).then_some(entry.0)
    }

    pub fn remember_colony(&self, tenant_id: &TenantId, status: ColonyStatus) {
        self.colonies
            .insert(tenant_id.clone(), (status, Instant::now()));
    }

    /// Forget that `sub` is a member of `team_id`.
    pub fn forget_member(&self, sub: &str, team_id: &TeamId) {
        self.members
            .retain(|(member, _), (access, _)| !(member == sub && access.team_id == *team_id));
    }

    /// Forget everything remembered about `team_id`: its members and its
    /// status.
    pub fn forget_team(&self, team_id: &TeamId) {
        self.members
            .retain(|_, (access, _)| access.team_id != *team_id);
        self.colonies
            .retain(|_, (status, _)| !matches!(status, Some((id, _)) if id == team_id));
    }

    pub fn forget_all(&self) {
        self.members.clear();
        self.colonies.clear();
    }
}

/// Forget what a team event on this node changes, until the bus closes. A
/// receiver that lagged (events were dropped) forgets everything.
pub async fn forget_on_team_events(
    mut events: EventReceiver,
    tiers: Option<Arc<CachedPersonTiers>>,
    access: Arc<TeamAccessCache>,
) {
    loop {
        match events.recv().await {
            Ok(DomainEvent::Team(event)) => forget(&event, tiers.as_deref(), &access),
            Ok(_) => {}
            Err(EventBusError::Lagged(_)) => {
                access.forget_all();
                if let Some(tiers) = tiers.as_deref() {
                    tiers.forget_all();
                }
            }
            Err(_) => return,
        }
    }
}

fn forget(event: &TeamEvent, tiers: Option<&CachedPersonTiers>, access: &TeamAccessCache) {
    match event {
        TeamEvent::MembershipRevoked {
            team_id, user_id, ..
        } => {
            access.forget_member(user_id, team_id);
            if let Some(tiers) = tiers {
                tiers.forget(user_id);
            }
        }
        TeamEvent::InvitationAccepted { user_id, .. } => {
            if let Some(tiers) = tiers {
                tiers.forget(user_id);
            }
        }
        TeamEvent::TeamProvisioned { owner_user_id, .. } => {
            if let Some(tiers) = tiers {
                tiers.forget(owner_user_id);
            }
        }
        TeamEvent::StatusChanged { team_id, .. } => {
            access.forget_team(team_id);
            if let Some(tiers) = tiers {
                tiers.forget_all();
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::event_bus::EventBus;
    use chrono::Utc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Mutex;

    /// A tier table that counts its reads.
    #[derive(Default)]
    struct Table {
        tier: Mutex<Option<ZaruTier>>,
        reads: AtomicU32,
    }

    #[async_trait]
    impl PersonTiers for Table {
        async fn tier_of(&self, _: &str) -> Result<ZaruTier, PersonTierError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.tier
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| PersonTierError::Repository("down".into()))
        }
    }

    fn table(tier: Option<ZaruTier>) -> Arc<Table> {
        let table = Arc::new(Table::default());
        *table.tier.lock().unwrap() = tier;
        table
    }

    #[tokio::test]
    async fn a_tier_is_read_once_within_the_ttl() {
        let source = table(Some(ZaruTier::Pro));
        let tiers = CachedPersonTiers::new(source.clone(), Duration::from_secs(30));
        assert_eq!(tiers.tier_of("u1").await.unwrap(), ZaruTier::Pro);
        *source.tier.lock().unwrap() = Some(ZaruTier::Business);
        assert_eq!(tiers.tier_of("u1").await.unwrap(), ZaruTier::Pro);
        assert_eq!(source.reads.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_forgotten_or_expired_tier_is_read_again() {
        let source = table(Some(ZaruTier::Pro));
        let tiers = CachedPersonTiers::new(source.clone(), Duration::from_secs(30));
        tiers.tier_of("u1").await.unwrap();
        *source.tier.lock().unwrap() = Some(ZaruTier::Business);
        tiers.forget("u1");
        assert_eq!(tiers.tier_of("u1").await.unwrap(), ZaruTier::Business);

        let expiring = CachedPersonTiers::new(source.clone(), Duration::ZERO);
        expiring.tier_of("u2").await.unwrap();
        expiring.tier_of("u2").await.unwrap();
        assert_eq!(source.reads.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn a_tier_that_could_not_be_read_is_not_remembered() {
        let source = table(None);
        let tiers = CachedPersonTiers::new(source.clone(), Duration::from_secs(30));
        assert!(tiers.tier_of("u1").await.is_err());
        *source.tier.lock().unwrap() = Some(ZaruTier::Free);
        assert_eq!(tiers.tier_of("u1").await.unwrap(), ZaruTier::Free);
    }

    fn access(team_id: TeamId) -> TeamAccess {
        TeamAccess {
            team_id,
            tenant_id: TenantId::from_realm_slug("t-11111111-2222-3333-4444-555555555555").unwrap(),
        }
    }

    #[test]
    fn a_membership_is_remembered_per_person_and_slug_until_forgotten() {
        let cache = TeamAccessCache::new(Duration::from_secs(30));
        let team = TeamId::new();
        cache.remember_member("u1", "t-a", access(team));
        assert_eq!(cache.member("u1", "t-a"), Some(access(team)));
        assert_eq!(cache.member("u2", "t-a"), None);
        cache.forget_member("u1", &team);
        assert_eq!(cache.member("u1", "t-a"), None);
    }

    #[test]
    fn forgetting_a_team_forgets_its_members_and_its_status() {
        let cache = TeamAccessCache::new(Duration::from_secs(30));
        let team = TeamId::new();
        let tenant = access(team).tenant_id;
        cache.remember_member("u1", "t-a", access(team));
        cache.remember_colony(&tenant, Some((team, TeamStatus::Active)));
        cache.forget_team(&team);
        assert_eq!(cache.member("u1", "t-a"), None);
        assert_eq!(cache.colony(&tenant), None);
    }

    #[test]
    fn nothing_is_remembered_past_the_ttl() {
        let cache = TeamAccessCache::new(Duration::ZERO);
        let team = TeamId::new();
        cache.remember_member("u1", "t-a", access(team));
        cache.remember_colony(&access(team).tenant_id, None);
        assert_eq!(cache.member("u1", "t-a"), None);
        assert_eq!(cache.colony(&access(team).tenant_id), None);
    }

    #[tokio::test]
    async fn a_revoked_membership_and_a_status_change_on_this_node_are_forgotten() {
        let bus = EventBus::new(16);
        let source = table(Some(ZaruTier::Business));
        let tiers = Arc::new(CachedPersonTiers::new(
            source.clone(),
            Duration::from_secs(30),
        ));
        let cache = Arc::new(TeamAccessCache::new(Duration::from_secs(30)));
        let team = TeamId::new();
        let other = TeamId::new();
        cache.remember_member("u1", "t-a", access(team));
        cache.remember_colony(&access(other).tenant_id, Some((other, TeamStatus::Active)));
        tiers.tier_of("u1").await.unwrap();
        tokio::spawn(forget_on_team_events(
            bus.subscribe(),
            Some(tiers.clone()),
            cache.clone(),
        ));
        tokio::task::yield_now().await;

        bus.publish_team_event(TeamEvent::MembershipRevoked {
            team_id: team,
            user_id: "u1".into(),
            revoked_by: "owner".into(),
            revoked_at: Utc::now(),
        });
        bus.publish_team_event(TeamEvent::StatusChanged {
            team_id: other,
            previous: TeamStatus::Active,
            current: TeamStatus::Suspended,
            changed_at: Utc::now(),
        });
        for _ in 0..100 {
            if cache.member("u1", "t-a").is_none()
                && cache.colony(&access(other).tenant_id).is_none()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(cache.member("u1", "t-a"), None);
        assert_eq!(cache.colony(&access(other).tenant_id), None);
        tiers.tier_of("u1").await.unwrap();
        assert_eq!(source.reads.load(Ordering::SeqCst), 2);
    }
}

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
//! An answer the cluster learns has changed is forgotten at once on every
//! node ([`forget_on_team_events`]): a revoked membership, a team suspended
//! or resumed, an accepted invitation, a team provisioned. Those events are
//! relayed to every node (ADR-152 D3); when the relay may have missed some
//! (a gap, a dropped stream, a peer it cannot reach) everything is
//! forgotten. A lookup that began before a forget does not store its answer
//! (each cache's generation). A subscription change reaches this node's
//! requests within the TTL.
//!
//! A team's status is remembered whether it is active or suspended. That a
//! person is not a member, and a lookup that failed, are not remembered: the
//! next request reads again, so a person who has just joined a team is let in
//! at once.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use dashmap::DashMap;

use super::person_tier::{PersonTierError, PersonTiers};
use crate::domain::events::TenantEvent;
use crate::domain::iam::ZaruTier;
use crate::domain::team::{TeamEvent, TeamId, TeamStatus};
use crate::domain::tenant::TenantId;
use crate::infrastructure::event_bus::{DomainEvent, EventBus, EventBusError, EventReceiver};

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
    /// One more on each forget; a read that began at an older one stores
    /// nothing.
    generation: Mutex<u64>,
}

impl CachedPersonTiers {
    pub fn new(inner: Arc<dyn PersonTiers>, ttl: Duration) -> Self {
        Self {
            inner,
            ttl,
            tiers: DashMap::new(),
            generation: Mutex::new(0),
        }
    }

    /// Forget `user_id`'s tier: the next request reads it again.
    pub fn forget(&self, user_id: &str) {
        let mut generation = lock(&self.generation);
        *generation += 1;
        self.tiers.remove(user_id);
    }

    /// Forget every tier (a team's status changed: each member's may have).
    pub fn forget_all(&self) {
        let mut generation = lock(&self.generation);
        *generation += 1;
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
        let read_at = *lock(&self.generation);
        let tier = self.inner.tier_of(user_id).await?;
        let generation = lock(&self.generation);
        if *generation == read_at {
            self.tiers
                .insert(user_id.to_string(), (tier.clone(), Instant::now()));
        }
        Ok(tier)
    }

    /// Read each time: no request path asks for it.
    async fn tier_from_team_owner(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Option<crate::domain::tenancy::TenantTier>, PersonTierError> {
        self.inner.tier_from_team_owner(tenant_id).await
    }

    /// Read each time, as [`Self::tier_from_team_owner`] is.
    async fn tier_of_team(&self, team: uuid::Uuid) -> Result<Option<ZaruTier>, PersonTierError> {
        self.inner.tier_of_team(team).await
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
    /// The tenants the registry was found not to hold as suspended or deleted
    /// ([`super::tenant_standing`]).
    open_tenants: DashMap<TenantId, Instant>,
    /// One more on each forget; a lookup read at an older one stores
    /// nothing.
    generation: Mutex<u64>,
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
            open_tenants: DashMap::new(),
            generation: Mutex::new(0),
        }
    }

    /// The team `sub` was found to be an active member of, by the slug
    /// their request named, when that was found within the TTL.
    pub fn member(&self, sub: &str, slug: &str) -> Option<TeamAccess> {
        let entry = self.members.get(&(sub.to_string(), slug.to_string()))?;
        fresh(entry.1, self.ttl).then(|| entry.0.clone())
    }

    /// The cache's generation, read before the lookup whose answer is
    /// to be remembered.
    pub fn generation(&self) -> u64 {
        *lock(&self.generation)
    }

    /// Remember a membership read at generation `read_at`, unless something
    /// was forgotten since.
    pub fn remember_member(&self, sub: &str, slug: &str, access: TeamAccess, read_at: u64) {
        let generation = lock(&self.generation);
        if *generation == read_at {
            self.members.insert(
                (sub.to_string(), slug.to_string()),
                (access, Instant::now()),
            );
        }
    }

    /// A team tenant's status as the suspension gate last read it, when
    /// read within the TTL.
    pub fn colony(&self, tenant_id: &TenantId) -> Option<ColonyStatus> {
        let entry = self.colonies.get(tenant_id)?;
        fresh(entry.1, self.ttl).then_some(entry.0)
    }

    /// Remember a team tenant's status read at generation `read_at`, unless
    /// something was forgotten since.
    pub fn remember_colony(&self, tenant_id: &TenantId, status: ColonyStatus, read_at: u64) {
        let generation = lock(&self.generation);
        if *generation == read_at {
            self.colonies
                .insert(tenant_id.clone(), (status, Instant::now()));
        }
    }

    /// Whether `tenant_id` was found open within the TTL.
    pub fn tenant_is_open(&self, tenant_id: &TenantId) -> bool {
        self.open_tenants
            .get(tenant_id)
            .is_some_and(|at| fresh(*at, self.ttl))
    }

    /// Remember that `tenant_id` was open, read at generation `read_at`,
    /// unless something was forgotten since.
    pub fn remember_open_tenant(&self, tenant_id: &TenantId, read_at: u64) {
        let generation = lock(&self.generation);
        if *generation == read_at {
            self.open_tenants.insert(tenant_id.clone(), Instant::now());
        }
    }

    /// Forget that `tenant_id` was open: the next request reads it again.
    pub fn forget_tenant(&self, tenant_id: &TenantId) {
        let mut generation = lock(&self.generation);
        *generation += 1;
        self.open_tenants.remove(tenant_id);
    }

    /// Forget that `sub` is a member of `team_id`.
    pub fn forget_member(&self, sub: &str, team_id: &TeamId) {
        let mut generation = lock(&self.generation);
        *generation += 1;
        self.members
            .retain(|(member, _), (access, _)| !(member == sub && access.team_id == *team_id));
    }

    /// Forget everything remembered about `team_id`: its members and its
    /// status.
    pub fn forget_team(&self, team_id: &TeamId) {
        let mut generation = lock(&self.generation);
        *generation += 1;
        self.members
            .retain(|_, (access, _)| access.team_id != *team_id);
        self.colonies
            .retain(|_, (status, _)| !matches!(status, Some((id, _)) if id == team_id));
    }

    pub fn forget_all(&self) {
        let mut generation = lock(&self.generation);
        *generation += 1;
        self.members.clear();
        self.colonies.clear();
        self.open_tenants.clear();
    }
}

/// Forget what a team event changes, on whichever node it happened (ADR-152
/// D3: a cluster-wide subscriber), until the bus closes. When events may
/// have been missed (this receiver lagged, or the relay saw a gap, a dropped
/// stream or a peer it cannot reach) everything is forgotten.
pub fn forget_on_team_events(
    bus: &EventBus,
    tiers: Option<Arc<CachedPersonTiers>>,
    access: Arc<TeamAccessCache>,
) -> impl std::future::Future<Output = ()> + Send + 'static {
    let events = bus.subscribe_cluster_wide();
    let resync = bus.subscribe_resync_marked();
    forget_on(events, resync, tiers, access)
}

async fn forget_on(
    mut events: EventReceiver,
    mut resync: tokio::sync::watch::Receiver<u64>,
    tiers: Option<Arc<CachedPersonTiers>>,
    access: Arc<TeamAccessCache>,
) {
    loop {
        tokio::select! {
            event = events.recv() => match event {
                Ok(DomainEvent::Team(event)) => forget(&event, tiers.as_deref(), &access),
                Ok(DomainEvent::Tenant(
                    TenantEvent::TenantSuspended { tenant_slug, .. }
                    | TenantEvent::TenantSoftDeleted { tenant_slug, .. },
                )) => {
                    match TenantId::from_string(&tenant_slug) {
                        Ok(tenant) => access.forget_tenant(&tenant),
                        Err(_) => access.forget_all(),
                    }
                }
                Ok(_) => {}
                Err(EventBusError::Lagged(_)) => forget_everything(tiers.as_deref(), &access),
                Err(_) => return,
            },
            changed = resync.changed() => {
                if changed.is_err() {
                    return;
                }
                forget_everything(tiers.as_deref(), &access);
            }
        }
    }
}

fn forget_everything(tiers: Option<&CachedPersonTiers>, access: &TeamAccessCache) {
    access.forget_all();
    if let Some(tiers) = tiers {
        tiers.forget_all();
    }
}

fn lock(generation: &Mutex<u64>) -> std::sync::MutexGuard<'_, u64> {
    generation
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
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

/// Why a call of a SEAL session acting in a team its person switched to is
/// refused now (ADR-111).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeamSessionRefusal {
    /// The team is a suspended colony.
    Suspended,
    /// The session's person is not an active member of the team, or the
    /// team is gone.
    NotAMember,
    /// The team or the membership could not be read.
    Unavailable,
}

/// A team as a SEAL session's call reads it (ADR-111; ADR-081, Update of
/// 2026-12-13): whether the session's person is still an active member and
/// the colony is not suspended. The answers are the request path's own,
/// remembered for [`REQUEST_CONTEXT_TTL`] and forgotten on the same events
/// ([`forget_on_team_events`]), so a session attested into a team stops
/// acting there no later than a request with the same header would.
#[async_trait]
pub trait TeamSessionAccess: Send + Sync {
    /// `None` when `user_sub` may act in the team tenant `tenant_id` now.
    async fn session_refusal(
        &self,
        user_sub: &str,
        tenant_id: &TenantId,
    ) -> Option<TeamSessionRefusal>;

    /// `None` when a session with no person's switch into the team tenant
    /// `tenant_id` may act there now: a user of the team's own realm, a
    /// service account, a workload. It has no membership to read, so the
    /// colony's status is the whole answer, and
    /// [`TeamSessionRefusal::NotAMember`] is never one.
    async fn status_refusal(&self, tenant_id: &TenantId) -> Option<TeamSessionRefusal>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::event_bus::{EventBus, EventOrigin};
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
        cache.remember_member("u1", "t-a", access(team), cache.generation());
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
        cache.remember_member("u1", "t-a", access(team), cache.generation());
        cache.remember_colony(
            &tenant,
            Some((team, TeamStatus::Active)),
            cache.generation(),
        );
        cache.forget_team(&team);
        assert_eq!(cache.member("u1", "t-a"), None);
        assert_eq!(cache.colony(&tenant), None);
    }

    #[test]
    fn nothing_is_remembered_past_the_ttl() {
        let cache = TeamAccessCache::new(Duration::ZERO);
        let team = TeamId::new();
        cache.remember_member("u1", "t-a", access(team), cache.generation());
        cache.remember_colony(&access(team).tenant_id, None, cache.generation());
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
        cache.remember_member("u1", "t-a", access(team), cache.generation());
        cache.remember_colony(
            &access(other).tenant_id,
            Some((other, TeamStatus::Active)),
            cache.generation(),
        );
        tiers.tier_of("u1").await.unwrap();
        tokio::spawn(forget_on_team_events(
            &bus,
            Some(tiers.clone()),
            cache.clone(),
        ));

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

    /// Wait until `done` holds, for at most a second.
    async fn eventually(done: impl Fn() -> bool) {
        for _ in 0..100 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn a_revocation_relayed_from_a_peer_is_forgotten_at_once() {
        let bus = EventBus::new(16);
        let source = table(Some(ZaruTier::Business));
        let tiers = Arc::new(CachedPersonTiers::new(
            source.clone(),
            Duration::from_secs(30),
        ));
        let cache = Arc::new(TeamAccessCache::new(Duration::from_secs(30)));
        let team = TeamId::new();
        let other = TeamId::new();
        cache.remember_member("u1", "t-a", access(team), cache.generation());
        cache.remember_colony(
            &access(other).tenant_id,
            Some((other, TeamStatus::Active)),
            cache.generation(),
        );
        tiers.tier_of("u1").await.unwrap();
        tokio::spawn(forget_on_team_events(
            &bus,
            Some(tiers.clone()),
            cache.clone(),
        ));

        let peer = |seq| EventOrigin {
            node_id: uuid::Uuid::new_v4(),
            incarnation: 1,
            seq,
        };
        bus.publish_relayed(
            DomainEvent::Team(TeamEvent::MembershipRevoked {
                team_id: team,
                user_id: "u1".into(),
                revoked_by: "owner".into(),
                revoked_at: Utc::now(),
            }),
            peer(1),
        );
        bus.publish_relayed(
            DomainEvent::Team(TeamEvent::StatusChanged {
                team_id: other,
                previous: TeamStatus::Active,
                current: TeamStatus::Suspended,
                changed_at: Utc::now(),
            }),
            peer(2),
        );
        eventually(|| {
            cache.member("u1", "t-a").is_none() && cache.colony(&access(other).tenant_id).is_none()
        })
        .await;
        assert_eq!(
            cache.member("u1", "t-a"),
            None,
            "a membership revoked on a peer is still let through on this node"
        );
        assert_eq!(
            cache.colony(&access(other).tenant_id),
            None,
            "a team suspended on a peer still reads active on this node"
        );
        tiers.tier_of("u1").await.unwrap();
        assert_eq!(
            source.reads.load(Ordering::SeqCst),
            2,
            "a tier forgotten on a peer is still remembered on this node"
        );
    }

    /// A tenant suspended on a peer is read again here at once, and no other
    /// tenant is; a read that began before is not remembered.
    #[tokio::test]
    async fn a_tenant_suspended_on_a_peer_is_forgotten_at_once() {
        let bus = EventBus::new(16);
        let cache = Arc::new(TeamAccessCache::new(Duration::from_secs(30)));
        let acme = TenantId::from_realm_slug("acme").unwrap();
        let other = TenantId::from_realm_slug("other").unwrap();
        let read_at = cache.generation();
        cache.remember_open_tenant(&acme, read_at);
        cache.remember_open_tenant(&other, read_at);
        tokio::spawn(forget_on_team_events(&bus, None, cache.clone()));
        bus.publish_relayed(
            DomainEvent::Tenant(crate::domain::events::TenantEvent::TenantSuspended {
                tenant_slug: "acme".into(),
                reason: "operator".into(),
                suspended_at: Utc::now(),
            }),
            EventOrigin {
                node_id: uuid::Uuid::new_v4(),
                incarnation: 1,
                seq: 1,
            },
        );
        eventually(|| !cache.tenant_is_open(&acme)).await;
        assert!(!cache.tenant_is_open(&acme));
        assert!(cache.tenant_is_open(&other));
        cache.remember_open_tenant(&acme, read_at);
        assert!(!cache.tenant_is_open(&acme), "an older read was remembered");
    }

    /// A tenant deleted on a peer is read again here at once, as a suspended
    /// one is.
    #[tokio::test]
    async fn a_tenant_deleted_on_a_peer_is_forgotten_at_once() {
        let bus = EventBus::new(16);
        let cache = Arc::new(TeamAccessCache::new(Duration::from_secs(30)));
        let acme = TenantId::from_realm_slug("acme").unwrap();
        cache.remember_open_tenant(&acme, cache.generation());
        tokio::spawn(forget_on_team_events(&bus, None, cache.clone()));
        bus.publish_relayed(
            DomainEvent::Tenant(crate::domain::events::TenantEvent::TenantSoftDeleted {
                tenant_slug: "acme".into(),
                deleted_at: Utc::now(),
            }),
            EventOrigin {
                node_id: uuid::Uuid::new_v4(),
                incarnation: 1,
                seq: 1,
            },
        );
        eventually(|| !cache.tenant_is_open(&acme)).await;
        assert!(!cache.tenant_is_open(&acme));
    }

    #[tokio::test]
    async fn a_relay_resync_forgets_everything() {
        let bus = EventBus::new(16);
        let source = table(Some(ZaruTier::Business));
        let tiers = Arc::new(CachedPersonTiers::new(
            source.clone(),
            Duration::from_secs(30),
        ));
        let cache = Arc::new(TeamAccessCache::new(Duration::from_secs(30)));
        let team = TeamId::new();
        cache.remember_member("u1", "t-a", access(team), cache.generation());
        tiers.tier_of("u1").await.unwrap();
        tokio::spawn(forget_on_team_events(
            &bus,
            Some(tiers.clone()),
            cache.clone(),
        ));

        // Relayed events may have been missed (a gap, a dropped stream).
        bus.request_resync();
        eventually(|| cache.member("u1", "t-a").is_none()).await;
        assert_eq!(
            cache.member("u1", "t-a"),
            None,
            "after a relay gap a membership is still remembered"
        );
        tiers.tier_of("u1").await.unwrap();
        assert_eq!(
            source.reads.load(Ordering::SeqCst),
            2,
            "after a relay gap a tier is still remembered"
        );
    }

    #[test]
    fn a_team_lookup_that_began_before_a_forget_is_not_remembered() {
        let cache = TeamAccessCache::new(Duration::from_secs(30));
        let team = TeamId::new();
        let tenant = access(team).tenant_id;

        // Start a read, forget, finish the read.
        let read_at = cache.generation();
        cache.forget_member("u1", &team);
        cache.remember_member("u1", "t-a", access(team), read_at);
        assert_eq!(
            cache.member("u1", "t-a"),
            None,
            "a membership read before its revocation was remembered after it"
        );

        let read_at = cache.generation();
        cache.forget_team(&team);
        cache.remember_colony(&tenant, Some((team, TeamStatus::Active)), read_at);
        assert_eq!(
            cache.colony(&tenant),
            None,
            "a status read before its change was remembered after it"
        );

        // A read that began after the forget is remembered.
        cache.remember_member("u1", "t-a", access(team), cache.generation());
        assert_eq!(cache.member("u1", "t-a"), Some(access(team)));
    }

    /// A tier table whose read waits until it is let go.
    struct Gate {
        started: tokio::sync::Notify,
        release: tokio::sync::Notify,
        reads: AtomicU32,
    }

    #[async_trait]
    impl PersonTiers for Gate {
        async fn tier_of(&self, _: &str) -> Result<ZaruTier, PersonTierError> {
            let n = self.reads.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                self.started.notify_one();
                self.release.notified().await;
            }
            Ok(ZaruTier::Business)
        }
    }

    #[tokio::test]
    async fn a_tier_read_that_began_before_a_forget_is_not_remembered() {
        let gate = Arc::new(Gate {
            started: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
            reads: AtomicU32::new(0),
        });
        let tiers = Arc::new(CachedPersonTiers::new(
            gate.clone(),
            Duration::from_secs(30),
        ));

        // Start a read, forget, finish the read.
        let read = tokio::spawn({
            let tiers = tiers.clone();
            async move { tiers.tier_of("u1").await }
        });
        gate.started.notified().await;
        tiers.forget("u1");
        gate.release.notify_one();
        read.await.unwrap().unwrap();

        tiers.tier_of("u1").await.unwrap();
        assert_eq!(
            gate.reads.load(Ordering::SeqCst),
            2,
            "a tier read before it was forgotten was remembered after"
        );
    }
}

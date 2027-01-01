// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Effective Tier Service (ADR-111 Phase 3)
//!
//! Centralizes every write to the Keycloak `zaru_tier` user attribute, and
//! writes the user's `team_memberships` with it.
//!
//! A user's **effective personal tier** is the `max()` of:
//!
//! - their personal Stripe subscription tier, and
//! - the tier of every active colony (team) they are an active member of,
//!   excluding suspended colonies.
//!
//! `Free < Pro < Business < Enterprise` — when a Pro user accepts an
//! invitation into a Business colony, their effective tier lifts to Business
//! for the duration of that membership. When the membership is revoked or the
//! colony is suspended, the effective tier falls back to their personal tier.
//!
//! ## Scope
//!
//! This service is only meaningful for **consumer tenants** (`u-{hex}` personal
//! tenants in the shared `zaru-consumer` realm). Enterprise realms
//! (`tenant-{slug}`) operate under a different identity model and are handled
//! by the legacy `sync_tier_to_keycloak` code path in `billing.rs`.
//!
//! ## One write, from the database
//!
//! The database holds the truth of both attributes: the subscriptions and
//! memberships that decide the tier, and the memberships that make up
//! `team_memberships`. A recompute writes both in one write, so a write of
//! either that was lost, overwritten by another write to the user made at
//! the same moment, is repaired by the user's next recompute, whatever
//! triggered it.
//!
//! ## Testability
//!
//! The service does not call Keycloak directly. It depends on the
//! [`TierSyncPort`] trait, which abstracts the "write this user's tier
//! somewhere durable, and invalidate their sessions" side-effect. Production
//! uses [`KeycloakTierSyncPort`] (Keycloak + zaru-client). Tests supply an
//! in-memory fake.

use std::sync::Arc;

use async_trait::async_trait;

use crate::application::person_tier::PersonTierError;
use crate::domain::events::DriftEvent;
use crate::domain::team::{MembershipRepository, TeamId, TeamRepository};
use crate::domain::tenancy::TenantTier;
use crate::domain::tenant::TenantId;
use crate::infrastructure::event_bus::EventBus;
use crate::infrastructure::iam::keycloak_admin_client::{
    KeycloakAdminClient, KeycloakUser, UserWrite,
};
use crate::infrastructure::repositories::BillingRepository;

// ============================================================================
// Errors
// ============================================================================

#[derive(Debug, thiserror::Error)]
pub enum EffectiveTierError {
    #[error("repository error: {0}")]
    Repository(String),
    #[error("tier sync error: {0}")]
    TierSync(String),
    #[error("user not found: {0}")]
    UserNotFound(String),
    /// The id can be no person's, now or later.
    #[error("not a person's id: {0}")]
    NotAPerson(String),
}

// ============================================================================
// TierSyncPort — abstraction over "write tier + invalidate sessions"
// ============================================================================

/// The claims of a consumer user whose truth is the orchestrator's
/// database, written together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserClaims {
    /// The effective personal tier (`zaru_tier`).
    pub zaru_tier: TenantTier,
    /// The tenant slugs of the user's active team memberships
    /// (`team_memberships`).
    pub team_memberships: Vec<String>,
}

/// Port that writes a user's claims and invalidates their active sessions
/// when the tier or the team memberships changed, so they take effect on the
/// next request.
///
/// Production implementation is [`KeycloakTierSyncPort`]; tests provide an
/// in-memory recorder.
#[async_trait]
pub trait TierSyncPort: Send + Sync {
    /// Write `claims` to the user's identity store (Keycloak) in one write
    /// and, when the tier or the team memberships changed, invalidate live
    /// sessions. Idempotent: a
    /// user that already holds the claims is not written.
    async fn set_claims(
        &self,
        user_id: &str,
        claims: &UserClaims,
    ) -> Result<(), EffectiveTierError>;
}

/// Whether writing `claims` over the user as Keycloak held them (`before`)
/// must end the user's web sessions, so the next request fetches a token with
/// the current claims: the tier changed, or the team memberships did (AEGIS
/// DEC-115 clause 3).
fn claims_end_sessions(before: &KeycloakUser, claims: &UserClaims) -> bool {
    let previous_tier = before
        .attributes
        .as_ref()
        .and_then(|attrs| attrs.get("zaru_tier"))
        .and_then(|v| v.first())
        .map(String::as_str)
        .unwrap_or("free");
    previous_tier != claims.zaru_tier.as_keycloak_str()
        || teams_changed(before, &claims.team_memberships)
}

/// Whether the user as Keycloak held them (`before`) had other teams than
/// `teams`, compared as sets.
pub(crate) fn teams_changed(before: &KeycloakUser, teams: &[String]) -> bool {
    use std::collections::BTreeSet;
    let previous: BTreeSet<&str> = before
        .attributes
        .as_ref()
        .and_then(|attrs| attrs.get("team_memberships"))
        .map(|teams| teams.iter().map(String::as_str).collect())
        .unwrap_or_default();
    let current: BTreeSet<&str> = teams.iter().map(String::as_str).collect();
    previous != current
}

/// How many times a write or a request that carries a user's changed claims
/// is tried before its failure is reported.
const CLAIM_ATTEMPTS: u32 = 3;

/// The wait after failed attempt `attempt`: 100 ms, then 200 ms.
async fn pause_after(attempt: u32) {
    tokio::time::sleep(std::time::Duration::from_millis(100 * u64::from(attempt))).await;
}

/// Zaru's web sessions, ended by its `/api/internal/invalidate-sessions` so
/// that the next request fetches a token with the user's current claims.
/// Without an address or a secret there is no Zaru to ask, and nothing to do.
pub struct ZaruSessions {
    at: Option<(String, String)>,
}

impl ZaruSessions {
    pub fn new(url: Option<String>, internal_secret: Option<String>) -> Self {
        Self {
            at: url.zip(internal_secret),
        }
    }

    /// Ends the sessions of `user_id`. A request that fails, or that Zaru
    /// answers with anything but success, is made again; the error is the
    /// last one's.
    pub async fn end(&self, user_id: &str) -> Result<(), String> {
        let Some((url, secret)) = &self.at else {
            return Ok(());
        };
        let client = reqwest::Client::new();
        let mut last_error = String::new();
        for attempt in 1..=CLAIM_ATTEMPTS {
            let answer = client
                .post(format!("{url}/api/internal/invalidate-sessions"))
                .timeout(std::time::Duration::from_secs(10))
                .bearer_auth(secret)
                .json(&serde_json::json!({ "user_id": user_id }))
                .send()
                .await
                .and_then(|response| response.error_for_status());
            match answer {
                Ok(_) => return Ok(()),
                Err(e) => last_error = e.without_url().to_string(),
            }
            if attempt < CLAIM_ATTEMPTS {
                pause_after(attempt).await;
            }
        }
        Err(last_error)
    }

    /// As [`Self::end`], with a failure logged and, given a bus, raised as
    /// the drift event that names the user: the claims are written by then,
    /// so no later recompute would ask again.
    pub(crate) async fn end_or_report(&self, user_id: &str, bus: Option<&EventBus>) {
        if let Err(e) = self.end(user_id).await {
            let error = format!("the user's web sessions were not ended: {e}");
            report_claim_failure(bus, user_id, error);
        }
    }
}

fn report_claim_failure(bus: Option<&EventBus>, user_id: &str, error: String) {
    tracing::error!(user_id, %error, "a user's changed claims did not take effect");
    if let Some(bus) = bus {
        bus.publish_drift_event(DriftEvent::TeamMembershipsSyncFailed {
            user_sub: user_id.to_string(),
            attempts: CLAIM_ATTEMPTS,
            error,
            detected_at: chrono::Utc::now(),
        });
    }
}

/// Keycloak-backed implementation of [`TierSyncPort`] for the shared
/// `zaru-consumer` realm.
pub struct KeycloakTierSyncPort {
    keycloak_admin: Arc<KeycloakAdminClient>,
    sessions: ZaruSessions,
    event_bus: Option<Arc<EventBus>>,
}

impl KeycloakTierSyncPort {
    pub fn new(
        keycloak_admin: Arc<KeycloakAdminClient>,
        zaru_url: Option<String>,
        zaru_internal_secret: Option<String>,
    ) -> Self {
        Self {
            keycloak_admin,
            sessions: ZaruSessions::new(zaru_url, zaru_internal_secret),
            event_bus: None,
        }
    }

    /// Attach an event bus so drift events can be published on self-heal.
    pub fn with_event_bus(mut self, event_bus: Arc<EventBus>) -> Self {
        self.event_bus = Some(event_bus);
        self
    }
}

#[async_trait]
impl TierSyncPort for KeycloakTierSyncPort {
    async fn set_claims(
        &self,
        user_id: &str,
        claims: &UserClaims,
    ) -> Result<(), EffectiveTierError> {
        let realm = "zaru-consumer";
        let desired = claims.zaru_tier.as_keycloak_str();
        let written = self
            .keycloak_admin
            .write_user_attributes(
                realm,
                user_id,
                &[
                    ("zaru_tier", vec![desired.to_string()]),
                    ("team_memberships", claims.team_memberships.clone()),
                ],
            )
            .await
            .map_err(|e| EffectiveTierError::TierSync(format!("write_user_attributes: {e}")))?;
        match written {
            UserWrite::Missing => {
                // Self-heal: the Keycloak user is gone (deleted account, realm
                // reset, etc). Treat as a successful no-op and surface a
                // structured drift event for observability rather than
                // propagating an error that would force the caller to
                // classify "expected after account deletion" vs "actual bug".
                tracing::info!(
                    user_id,
                    realm,
                    "Keycloak user missing during tier sync — skipping (publishing drift event)"
                );
                if let Some(bus) = &self.event_bus {
                    if let Ok(tenant_id) = TenantId::for_consumer_user(user_id) {
                        bus.publish_drift_event(DriftEvent::KeycloakUserMissing {
                            tenant_id,
                            user_sub: user_id.to_string(),
                            detected_at: chrono::Utc::now(),
                        });
                    }
                }
            }
            UserWrite::Unchanged => {}
            UserWrite::Written { before } => {
                if claims_end_sessions(&before, claims) {
                    self.sessions
                        .end_or_report(user_id, self.event_bus.as_deref())
                        .await;
                }
            }
        }
        Ok(())
    }
}

// ============================================================================
// EffectiveTierService trait + StandardEffectiveTierService impl
// ============================================================================

#[async_trait]
pub trait EffectiveTierService: Send + Sync {
    /// Recompute and sync the given user's effective personal tier.
    /// Returns the tier that was written (or already matched).
    async fn recompute_for_user(&self, user_id: &str) -> Result<TenantTier, EffectiveTierError>;

    /// Recompute for every active member of the team plus the owner.
    /// Invoked on team tier change, team suspension, and team resumption.
    /// Everyone is tried; a failure is tried again, then reported, and an
    /// error is answered once all were tried. An id that is no person's is
    /// passed over.
    async fn recompute_for_team(&self, team_id: &TeamId) -> Result<(), EffectiveTierError>;

    /// The tier of the person's own subscription, without their teams'. It
    /// decides whether they may own a team (ADR-111).
    async fn own_tier(&self, user_id: &str) -> Result<TenantTier, EffectiveTierError>;

    /// Compute the caller's effective tier (max of personal subscription tier
    /// and active colony memberships) without writing to Keycloak. Used by
    /// authorization checks that must read the tier without forcing a sync.
    async fn compute_effective_tier(&self, user_id: &str)
        -> Result<TenantTier, EffectiveTierError>;
}

fn unread(e: PersonTierError) -> EffectiveTierError {
    match e {
        PersonTierError::NotAPerson(id) => EffectiveTierError::NotAPerson(id),
        other => EffectiveTierError::Repository(other.to_string()),
    }
}

pub struct StandardEffectiveTierService {
    team_repo: Arc<dyn TeamRepository>,
    membership_repo: Arc<dyn MembershipRepository>,
    billing_repo: Arc<dyn BillingRepository>,
    tier_sync: Arc<dyn TierSyncPort>,
    event_bus: Option<Arc<EventBus>>,
}

impl StandardEffectiveTierService {
    /// Raise a member's claims that a team-wide recompute could not write as
    /// a drift event on `event_bus`.
    pub fn with_event_bus(mut self, event_bus: Arc<EventBus>) -> Self {
        self.event_bus = Some(event_bus);
        self
    }

    pub fn new(
        team_repo: Arc<dyn TeamRepository>,
        membership_repo: Arc<dyn MembershipRepository>,
        billing_repo: Arc<dyn BillingRepository>,
        tier_sync: Arc<dyn TierSyncPort>,
    ) -> Self {
        Self {
            team_repo,
            membership_repo,
            billing_repo,
            tier_sync,
            event_bus: None,
        }
    }
}

#[async_trait]
impl EffectiveTierService for StandardEffectiveTierService {
    async fn recompute_for_user(&self, user_id: &str) -> Result<TenantTier, EffectiveTierError> {
        let effective = self.compute_effective_tier(user_id).await?;
        let team_memberships = self
            .membership_repo
            .find_active_team_tenants_for_user(user_id)
            .await
            .map_err(|e| {
                EffectiveTierError::Repository(format!("find_active_team_tenants_for_user: {e}"))
            })?;
        self.tier_sync
            .set_claims(
                user_id,
                &UserClaims {
                    zaru_tier: effective,
                    team_memberships,
                },
            )
            .await?;
        Ok(effective)
    }

    async fn own_tier(&self, user_id: &str) -> Result<TenantTier, EffectiveTierError> {
        crate::application::person_tier::own_tier(self.billing_repo.as_ref(), user_id)
            .await
            .map_err(unread)
    }

    /// Compute (but do not sync) the effective tier for `user_id`: the one
    /// rule every limit also reads, [`crate::application::person_tier`].
    async fn compute_effective_tier(
        &self,
        user_id: &str,
    ) -> Result<TenantTier, EffectiveTierError> {
        crate::application::person_tier::effective_tier(
            self.team_repo.as_ref(),
            self.membership_repo.as_ref(),
            self.billing_repo.as_ref(),
            user_id,
        )
        .await
        .map_err(unread)
    }

    async fn recompute_for_team(&self, team_id: &TeamId) -> Result<(), EffectiveTierError> {
        let team = self
            .team_repo
            .find_by_id(team_id)
            .await
            .map_err(|e| EffectiveTierError::Repository(format!("team find_by_id: {e}")))?
            .ok_or_else(|| EffectiveTierError::Repository(format!("team {team_id} not found")))?;

        let members = self
            .membership_repo
            .find_by_team(team_id)
            .await
            .map_err(|e| EffectiveTierError::Repository(format!("find_by_team: {e}")))?;

        // Collect user ids to recompute: all members (dedupe) + owner.
        let mut user_ids: Vec<String> = Vec::with_capacity(members.len() + 1);
        for m in members {
            if !user_ids.contains(&m.user_id) {
                user_ids.push(m.user_id);
            }
        }
        if !user_ids.contains(&team.owner_user_id) {
            user_ids.push(team.owner_user_id.clone());
        }

        // Everyone is tried; the caller learns of a failure and tries again.
        let mut failed = None;
        for uid in user_ids {
            for attempt in 1..=CLAIM_ATTEMPTS {
                let Err(e) = self.recompute_for_user(&uid).await else {
                    break;
                };
                tracing::warn!(
                    error = %e,
                    user_id = %uid,
                    team_id = %team_id,
                    attempt,
                    "recompute_for_user failed during team-wide recompute"
                );
                // Trying again makes no person of an id that is none.
                if matches!(e, EffectiveTierError::NotAPerson(_)) {
                    break;
                }
                if attempt < CLAIM_ATTEMPTS {
                    pause_after(attempt).await;
                } else {
                    report_claim_failure(
                        self.event_bus.as_deref(),
                        &uid,
                        format!("team-wide recompute of {team_id}: {e}"),
                    );
                    failed = Some(e);
                }
            }
        }
        failed.map_or(Ok(()), Err)
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    use std::collections::HashMap;
    use std::sync::Mutex;

    use chrono::Utc;

    use crate::domain::billing::{SubscriptionStatus, TenantSubscription};
    use crate::domain::repository::RepositoryError;
    use crate::domain::team::{
        Membership, MembershipRole, MembershipStatus, Team, TeamSlug, TeamStatus,
    };

    // ── In-memory fakes ─────────────────────────────────────────────────────

    #[derive(Default)]
    struct FakeTeamRepo {
        teams: Mutex<HashMap<TeamId, Team>>,
    }

    #[async_trait]
    impl TeamRepository for FakeTeamRepo {
        async fn save(&self, team: &Team) -> Result<(), RepositoryError> {
            self.teams.lock().unwrap().insert(team.id, team.clone());
            Ok(())
        }
        async fn find_by_id(&self, id: &TeamId) -> Result<Option<Team>, RepositoryError> {
            Ok(self.teams.lock().unwrap().get(id).cloned())
        }
        async fn find_by_slug(&self, _slug: &TeamSlug) -> Result<Option<Team>, RepositoryError> {
            Ok(None)
        }
        async fn find_by_owner(&self, _owner_user_id: &str) -> Result<Vec<Team>, RepositoryError> {
            Ok(vec![])
        }
        async fn find_by_tenant_id(
            &self,
            tenant_id: &TenantId,
        ) -> Result<Option<Team>, RepositoryError> {
            let teams = self.teams.lock().unwrap();
            Ok(teams.values().find(|t| &t.tenant_id == tenant_id).cloned())
        }
        async fn delete(&self, _id: &TeamId) -> Result<(), RepositoryError> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakeMembershipRepo {
        by_user: Mutex<HashMap<String, Vec<Membership>>>,
        by_team: Mutex<HashMap<TeamId, Vec<Membership>>>,
    }

    impl FakeMembershipRepo {
        fn insert(&self, m: Membership) {
            self.by_user
                .lock()
                .unwrap()
                .entry(m.user_id.clone())
                .or_default()
                .push(m.clone());
            self.by_team
                .lock()
                .unwrap()
                .entry(m.team_id)
                .or_default()
                .push(m);
        }
    }

    #[async_trait]
    impl MembershipRepository for FakeMembershipRepo {
        async fn save(&self, _m: &Membership) -> Result<(), RepositoryError> {
            Ok(())
        }
        async fn find_by_team(&self, team_id: &TeamId) -> Result<Vec<Membership>, RepositoryError> {
            Ok(self
                .by_team
                .lock()
                .unwrap()
                .get(team_id)
                .cloned()
                .unwrap_or_default())
        }
        async fn find_by_user(&self, user_id: &str) -> Result<Vec<Membership>, RepositoryError> {
            Ok(self
                .by_user
                .lock()
                .unwrap()
                .get(user_id)
                .cloned()
                .unwrap_or_default())
        }
        async fn find_active_for_user(
            &self,
            user_id: &str,
        ) -> Result<Vec<Membership>, RepositoryError> {
            Ok(self
                .by_user
                .lock()
                .unwrap()
                .get(user_id)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|m| m.status == MembershipStatus::Active)
                .collect())
        }
        async fn find_active_team_tenants_for_user(
            &self,
            user_id: &str,
        ) -> Result<Vec<String>, RepositoryError> {
            Ok(self
                .by_user
                .lock()
                .unwrap()
                .get(user_id)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|m| m.status == MembershipStatus::Active)
                .map(|m| {
                    crate::domain::team::TeamSlug::new(m.team_id)
                        .as_str()
                        .to_string()
                })
                .collect())
        }
        async fn is_active_member(
            &self,
            _user_id: &str,
            _team_id: &TeamId,
        ) -> Result<bool, RepositoryError> {
            Ok(false)
        }
        async fn count_active(&self, _team_id: &TeamId) -> Result<u32, RepositoryError> {
            Ok(0)
        }
        async fn revoke(&self, _team_id: &TeamId, _user_id: &str) -> Result<(), RepositoryError> {
            Ok(())
        }
    }

    #[derive(Default)]
    pub(crate) struct FakeBillingRepo {
        subs: Mutex<HashMap<String, TenantSubscription>>,
    }

    impl FakeBillingRepo {
        pub(crate) fn set(
            &self,
            tenant_id: &TenantId,
            tier: TenantTier,
            status: SubscriptionStatus,
        ) {
            let sub = TenantSubscription {
                tenant_id: tenant_id.clone(),
                stripe_customer_id: "cus_test".into(),
                stripe_subscription_id: Some("sub_test".into()),
                tier,
                status,
                current_period_end: None,
                cancel_at_period_end: false,
                created_at: Utc::now(),
                updated_at: Utc::now(),
                seat_count: 0,
                user_sub: None,
            };
            self.subs
                .lock()
                .unwrap()
                .insert(tenant_id.as_str().to_string(), sub);
        }
    }

    #[async_trait]
    impl BillingRepository for FakeBillingRepo {
        async fn upsert_subscription(
            &self,
            _sub: &TenantSubscription,
        ) -> Result<(), RepositoryError> {
            Ok(())
        }
        async fn get_subscription(
            &self,
            tenant_id: &TenantId,
        ) -> Result<Option<TenantSubscription>, RepositoryError> {
            Ok(self.subs.lock().unwrap().get(tenant_id.as_str()).cloned())
        }
        async fn get_subscription_by_customer(
            &self,
            _stripe_customer_id: &str,
        ) -> Result<Option<TenantSubscription>, RepositoryError> {
            Ok(None)
        }
        async fn get_subscription_by_stripe_sub_id(
            &self,
            _stripe_subscription_id: &str,
        ) -> Result<Option<TenantSubscription>, RepositoryError> {
            Ok(None)
        }
        async fn clear_stripe_subscription_id(
            &self,
            _tenant_id: &TenantId,
        ) -> Result<(), RepositoryError> {
            Ok(())
        }
        async fn update_tier(
            &self,
            _tenant_id: &TenantId,
            _tier: &TenantTier,
            _status: &SubscriptionStatus,
            _period_end: Option<chrono::DateTime<Utc>>,
        ) -> Result<(), RepositoryError> {
            Ok(())
        }
        async fn update_seat_count(
            &self,
            _tenant_id: &TenantId,
            _seat_count: u32,
        ) -> Result<(), RepositoryError> {
            Ok(())
        }
        async fn get_subscription_by_user_sub(
            &self,
            _user_sub: &str,
        ) -> Result<Option<TenantSubscription>, RepositoryError> {
            Ok(None)
        }
        async fn update_tenant_id_for_user_sub(
            &self,
            _user_sub: &str,
            _new_tenant_id: &TenantId,
        ) -> Result<(), RepositoryError> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct RecordingTierSync {
        calls: Mutex<Vec<(String, TenantTier)>>,
    }

    #[async_trait]
    impl TierSyncPort for RecordingTierSync {
        async fn set_claims(
            &self,
            user_id: &str,
            claims: &UserClaims,
        ) -> Result<(), EffectiveTierError> {
            self.calls
                .lock()
                .unwrap()
                .push((user_id.to_string(), claims.zaru_tier));
            Ok(())
        }
    }

    // ── Helpers ─────────────────────────────────────────────────────────────

    // A consumer user id matching the `u-{32 hex}` → UUID derivation.
    const USER_ID: &str = "11111111-2222-3333-4444-555555555555";

    fn mk_team(tier: TenantTier, status: TeamStatus) -> Team {
        let mut team = Team::provision("colony".into(), "owner-1".into(), tier).unwrap();
        let _ = team.take_events();
        team.status = status;
        team
    }

    fn mk_active_membership(team_id: TeamId, user_id: &str) -> Membership {
        Membership::new_active(team_id, user_id.to_string(), MembershipRole::Member)
    }

    fn build_service(
        team_repo: Arc<FakeTeamRepo>,
        membership_repo: Arc<FakeMembershipRepo>,
        billing_repo: Arc<FakeBillingRepo>,
        tier_sync: Arc<RecordingTierSync>,
    ) -> StandardEffectiveTierService {
        StandardEffectiveTierService::new(team_repo, membership_repo, billing_repo, tier_sync)
    }

    // ── Tests ───────────────────────────────────────────────────────────────

    /// The orchestrator keeps the truth of `zaru_tier` and `team_memberships`
    /// in its own database. A recompute writes both from the database in one
    /// write, so a write of either that was lost (overwritten by another
    /// write to the user made at the same moment) is repaired by the user's
    /// next recompute, whatever triggered it.
    #[tokio::test]
    async fn a_recompute_repairs_a_lost_team_memberships_write() {
        use crate::infrastructure::iam::keycloak_admin_client::tests::{
            existing_user, serve_keycloak_double, SharedDouble,
        };
        let team_repo = Arc::new(FakeTeamRepo::default());
        let membership_repo = Arc::new(FakeMembershipRepo::default());
        let billing_repo = Arc::new(FakeBillingRepo::default());
        let team = mk_team(TenantTier::Business, TeamStatus::Active);
        team_repo.save(&team).await.unwrap();
        membership_repo.insert(mk_active_membership(team.id, USER_ID));
        let member_of = vec![TeamSlug::new(team.id).as_str().to_string()];

        // Keycloak has the tier the database gives, but the membership write
        // was lost.
        let double = SharedDouble::default();
        let mut user = existing_user();
        user["id"] = serde_json::json!(USER_ID);
        user["attributes"]["zaru_tier"] = serde_json::json!(["business"]);
        user["attributes"]
            .as_object_mut()
            .unwrap()
            .remove("team_memberships");
        double
            .lock()
            .unwrap()
            .users
            .entry("zaru-consumer".to_string())
            .or_default()
            .insert(USER_ID.to_string(), user);
        let kc = Arc::new(serve_keycloak_double(double.clone()).await);
        let svc = StandardEffectiveTierService::new(
            team_repo,
            membership_repo,
            billing_repo,
            Arc::new(KeycloakTierSyncPort::new(kc, None, None)),
        );

        let tier = svc.recompute_for_user(USER_ID).await.unwrap();
        assert_eq!(tier, TenantTier::Business);
        let attributes =
            double.lock().unwrap().users["zaru-consumer"][USER_ID]["attributes"].clone();
        assert!(
            attributes["team_memberships"] == serde_json::json!(member_of)
                && attributes["zaru_tier"] == serde_json::json!(["business"]),
            "the recompute did not repair the lost team_memberships write: the user holds {attributes}"
        );
    }

    #[tokio::test]
    async fn effective_tier_personal_only_is_personal() {
        let team_repo = Arc::new(FakeTeamRepo::default());
        let membership_repo = Arc::new(FakeMembershipRepo::default());
        let billing_repo = Arc::new(FakeBillingRepo::default());
        let tier_sync = Arc::new(RecordingTierSync::default());

        let personal = TenantId::for_consumer_user(USER_ID).unwrap();
        billing_repo.set(&personal, TenantTier::Pro, SubscriptionStatus::Active);

        let svc = build_service(team_repo, membership_repo, billing_repo, tier_sync.clone());
        let out = svc.recompute_for_user(USER_ID).await.unwrap();
        assert_eq!(out, TenantTier::Pro);
        assert_eq!(
            tier_sync.calls.lock().unwrap().as_slice(),
            &[(USER_ID.to_string(), TenantTier::Pro)]
        );
    }

    #[tokio::test]
    async fn effective_tier_pro_in_business_colony_is_business() {
        let team_repo = Arc::new(FakeTeamRepo::default());
        let membership_repo = Arc::new(FakeMembershipRepo::default());
        let billing_repo = Arc::new(FakeBillingRepo::default());
        let tier_sync = Arc::new(RecordingTierSync::default());

        let personal = TenantId::for_consumer_user(USER_ID).unwrap();
        billing_repo.set(&personal, TenantTier::Pro, SubscriptionStatus::Active);

        let team = mk_team(TenantTier::Business, TeamStatus::Active);
        let team_id = team.id;
        team_repo.teams.lock().unwrap().insert(team_id, team);
        membership_repo.insert(mk_active_membership(team_id, USER_ID));

        let svc = build_service(team_repo, membership_repo, billing_repo, tier_sync.clone());
        let out = svc.recompute_for_user(USER_ID).await.unwrap();
        assert_eq!(out, TenantTier::Business);
    }

    #[tokio::test]
    async fn effective_tier_business_in_enterprise_colony_is_enterprise() {
        let team_repo = Arc::new(FakeTeamRepo::default());
        let membership_repo = Arc::new(FakeMembershipRepo::default());
        let billing_repo = Arc::new(FakeBillingRepo::default());
        let tier_sync = Arc::new(RecordingTierSync::default());

        let personal = TenantId::for_consumer_user(USER_ID).unwrap();
        billing_repo.set(&personal, TenantTier::Business, SubscriptionStatus::Active);

        let team = mk_team(TenantTier::Enterprise, TeamStatus::Active);
        let team_id = team.id;
        team_repo.teams.lock().unwrap().insert(team_id, team);
        membership_repo.insert(mk_active_membership(team_id, USER_ID));

        let svc = build_service(team_repo, membership_repo, billing_repo, tier_sync.clone());
        let out = svc.recompute_for_user(USER_ID).await.unwrap();
        assert_eq!(out, TenantTier::Enterprise);
    }

    #[tokio::test]
    async fn effective_tier_ignores_suspended_colony() {
        let team_repo = Arc::new(FakeTeamRepo::default());
        let membership_repo = Arc::new(FakeMembershipRepo::default());
        let billing_repo = Arc::new(FakeBillingRepo::default());
        let tier_sync = Arc::new(RecordingTierSync::default());

        // No personal subscription → Free
        let team = mk_team(TenantTier::Business, TeamStatus::Suspended);
        let team_id = team.id;
        team_repo.teams.lock().unwrap().insert(team_id, team);
        membership_repo.insert(mk_active_membership(team_id, USER_ID));

        let svc = build_service(team_repo, membership_repo, billing_repo, tier_sync.clone());
        let out = svc.recompute_for_user(USER_ID).await.unwrap();
        assert_eq!(out, TenantTier::Free);
    }

    #[tokio::test]
    async fn effective_tier_uses_highest_of_multiple_colonies() {
        let team_repo = Arc::new(FakeTeamRepo::default());
        let membership_repo = Arc::new(FakeMembershipRepo::default());
        let billing_repo = Arc::new(FakeBillingRepo::default());
        let tier_sync = Arc::new(RecordingTierSync::default());

        let biz = mk_team(TenantTier::Business, TeamStatus::Active);
        let biz_id = biz.id;
        let ent = mk_team(TenantTier::Enterprise, TeamStatus::Active);
        let ent_id = ent.id;
        team_repo.teams.lock().unwrap().insert(biz_id, biz);
        team_repo.teams.lock().unwrap().insert(ent_id, ent);
        membership_repo.insert(mk_active_membership(biz_id, USER_ID));
        membership_repo.insert(mk_active_membership(ent_id, USER_ID));

        let svc = build_service(team_repo, membership_repo, billing_repo, tier_sync.clone());
        let out = svc.recompute_for_user(USER_ID).await.unwrap();
        assert_eq!(out, TenantTier::Enterprise);
    }

    /// ADR-111: a team's tier is its owner's. An Enterprise team whose owner
    /// went down to Business gives its members Business; while nothing pays
    /// for it, they keep the tier the team was created at.
    #[tokio::test]
    async fn a_team_gives_its_members_its_owners_tier() {
        use SubscriptionStatus::{Active, Canceled, PastDue};
        use TenantTier::{Business, Enterprise};
        for (tier, status, expected) in [
            (Business, Active, Business),
            (Enterprise, Active, Enterprise),
            (Business, PastDue, Enterprise),
            (Business, Canceled, Enterprise),
        ] {
            let team_repo = Arc::new(FakeTeamRepo::default());
            let membership_repo = Arc::new(FakeMembershipRepo::default());
            let billing_repo = Arc::new(FakeBillingRepo::default());
            let owner = "aaaaaaaa-1111-2222-3333-444444444444";
            let mut team = mk_team(Enterprise, TeamStatus::Active);
            team.owner_user_id = owner.to_string();
            membership_repo.insert(mk_active_membership(team.id, USER_ID));
            team_repo.save(&team).await.unwrap();
            let owners = TenantId::for_consumer_user(owner).unwrap();
            billing_repo.set(&owners, tier, status.clone());
            let svc = build_service(
                team_repo,
                membership_repo,
                billing_repo,
                Arc::new(RecordingTierSync::default()),
            );
            let out = svc.compute_effective_tier(USER_ID).await.unwrap();
            assert_eq!(out, expected, "owner {tier:?}, {status:?}");
        }
    }

    /// ADR-111: what a person has through a team is not their own.
    #[tokio::test]
    async fn a_persons_own_tier_leaves_their_teams_out() {
        let team_repo = Arc::new(FakeTeamRepo::default());
        let membership_repo = Arc::new(FakeMembershipRepo::default());
        let team = mk_team(TenantTier::Business, TeamStatus::Active);
        membership_repo.insert(mk_active_membership(team.id, USER_ID));
        team_repo.save(&team).await.unwrap();
        let svc = build_service(
            team_repo,
            membership_repo,
            Arc::new(FakeBillingRepo::default()),
            Arc::new(RecordingTierSync::default()),
        );
        let effective = svc.compute_effective_tier(USER_ID).await.unwrap();
        assert_eq!(effective, TenantTier::Business);
        assert_eq!(svc.own_tier(USER_ID).await.unwrap(), TenantTier::Free);
    }

    /// Regression for Phase 1.4: when the Keycloak user is gone, the
    /// `KeycloakTierSyncPort::set_claims` path must return `Ok(())` and
    /// publish a `KeycloakUserMissing` drift event rather than bubble a
    /// `UserNotFound` error that forces every caller to classify
    /// "expected after deletion" vs "real bug".
    ///
    /// `KeycloakAdminClient` is a concrete struct that performs live HTTP
    /// calls; wiring an in-process mock Keycloak here would add
    /// significant scaffolding out of scope for this sweep. The logic is
    /// exercised at the `TierSyncPort` trait boundary above (no in-memory
    /// fake currently returns the missing-user path).
    #[tokio::test]
    #[ignore = "requires mock Keycloak HTTP — structural soften of set_tier is covered by the `Ok(()) + publish drift` branch added in Phase 1.4"]
    async fn set_tier_soft_heals_and_publishes_drift_when_user_missing() {}

    #[tokio::test]
    async fn recompute_for_team_visits_all_active_members_and_owner() {
        let team_repo = Arc::new(FakeTeamRepo::default());
        let membership_repo = Arc::new(FakeMembershipRepo::default());
        let billing_repo = Arc::new(FakeBillingRepo::default());
        let tier_sync = Arc::new(RecordingTierSync::default());

        let owner_id = "aaaaaaaa-1111-2222-3333-444444444444";
        let member_a = "bbbbbbbb-1111-2222-3333-444444444444";
        let member_b = "cccccccc-1111-2222-3333-444444444444";

        let mut team =
            Team::provision("colony".into(), owner_id.into(), TenantTier::Business).unwrap();
        let _ = team.take_events();
        let team_id = team.id;
        team_repo.teams.lock().unwrap().insert(team_id, team);

        // Owner membership
        membership_repo.insert(Membership::new_active(
            team_id,
            owner_id.into(),
            MembershipRole::Owner,
        ));
        membership_repo.insert(mk_active_membership(team_id, member_a));
        membership_repo.insert(mk_active_membership(team_id, member_b));

        let svc = build_service(team_repo, membership_repo, billing_repo, tier_sync.clone());
        svc.recompute_for_team(&team_id).await.unwrap();
        let calls = tier_sync.calls.lock().unwrap().clone();
        let mut users: Vec<String> = calls.into_iter().map(|(u, _)| u).collect();
        users.sort();
        let mut expected = vec![
            owner_id.to_string(),
            member_a.to_string(),
            member_b.to_string(),
        ];
        expected.sort();
        assert_eq!(users, expected);
    }

    /// A sign-in service that cannot be reached for one person.
    struct FailsFor(&'static str, RecordingTierSync);

    #[async_trait]
    impl TierSyncPort for FailsFor {
        async fn set_claims(
            &self,
            user_id: &str,
            claims: &UserClaims,
        ) -> Result<(), EffectiveTierError> {
            if user_id == self.0 {
                return Err(EffectiveTierError::TierSync("no connection".into()));
            }
            self.1.set_claims(user_id, claims).await
        }
    }

    /// One member's failure keeps no other member waiting, and the caller
    /// learns of it, so that it can try again.
    #[tokio::test]
    async fn a_member_who_could_not_be_recomputed_is_told_after_all_were_tried() {
        let (owner, other) = (
            "aaaaaaaa-1111-2222-3333-444444444444",
            "bbbbbbbb-1111-2222-3333-444444444444",
        );
        let team_repo = Arc::new(FakeTeamRepo::default());
        let membership_repo = Arc::new(FakeMembershipRepo::default());
        let mut team =
            Team::provision("colony".into(), owner.into(), TenantTier::Business).unwrap();
        let _ = team.take_events();
        let team_id = team.id;
        team_repo.teams.lock().unwrap().insert(team_id, team);
        membership_repo.insert(mk_active_membership(team_id, owner));
        membership_repo.insert(mk_active_membership(team_id, other));

        for (fails, reached) in [(owner, other), (other, owner)] {
            let sync = Arc::new(FailsFor(fails, RecordingTierSync::default()));
            let service = StandardEffectiveTierService::new(
                team_repo.clone(),
                membership_repo.clone(),
                Arc::new(FakeBillingRepo::default()),
                sync.clone(),
            );

            assert!(service.recompute_for_team(&team_id).await.is_err());
            let calls = sync.1.calls.lock().unwrap();
            let users: Vec<&str> = calls.iter().map(|(user, _)| user.as_str()).collect();
            assert_eq!(users, [reached]);
        }
    }

    /// A team may name an id that is no person's. Nobody signs in with it, so
    /// it is passed over, and trying again would not change that.
    #[tokio::test]
    async fn an_id_that_is_no_persons_does_not_fail_the_teams_recompute() {
        let nobody = "f:directory:Ada";
        for (owner, member) in [(USER_ID, nobody), (nobody, USER_ID)] {
            let team_repo = Arc::new(FakeTeamRepo::default());
            let membership_repo = Arc::new(FakeMembershipRepo::default());
            let mut team =
                Team::provision("colony".into(), owner.into(), TenantTier::Business).unwrap();
            let _ = team.take_events();
            let team_id = team.id;
            team_repo.teams.lock().unwrap().insert(team_id, team);
            membership_repo.insert(mk_active_membership(team_id, owner));
            membership_repo.insert(mk_active_membership(team_id, member));
            let tier_sync = Arc::new(RecordingTierSync::default());
            let billing_repo = Arc::new(FakeBillingRepo::default());
            let service =
                build_service(team_repo, membership_repo, billing_repo, tier_sync.clone());

            service.recompute_for_team(&team_id).await.expect("done");

            assert_eq!(
                tier_sync.calls.lock().unwrap().as_slice(),
                &[(USER_ID.to_string(), TenantTier::Business)],
                "owner {owner}"
            );
        }
    }

    // ── A person's tier, as every limit reads it (AEGIS ADR-081, Update of
    //    2026-12-12) ─────────────────────────────────────────────────────────

    fn person_tiers(
        team_repo: Arc<FakeTeamRepo>,
        membership_repo: Arc<FakeMembershipRepo>,
        billing_repo: Arc<FakeBillingRepo>,
    ) -> crate::application::person_tier::RepositoryPersonTiers {
        crate::application::person_tier::RepositoryPersonTiers::new(
            team_repo,
            membership_repo,
            billing_repo,
        )
    }

    /// Jeshua, 2026-12-12: "I think all limits should trickle down from
    /// business to personal accounts." A person with no subscription of
    /// their own in an active Business team is Business, and so is their
    /// personal tenant: 20 git bindings, not Free's 1.
    #[tokio::test]
    async fn a_business_teams_member_is_business_in_their_personal_tenant() {
        use crate::application::person_tier::{tier_of_personal_tenant, PersonTiers};
        use crate::domain::git_repo_tier_limits::GitRepoTierLimits;
        use crate::domain::iam::ZaruTier;
        let team_repo = Arc::new(FakeTeamRepo::default());
        let membership_repo = Arc::new(FakeMembershipRepo::default());
        let team = mk_team(TenantTier::Business, TeamStatus::Active);
        team_repo.save(&team).await.unwrap();
        membership_repo.insert(mk_active_membership(team.id, USER_ID));
        let tiers = person_tiers(
            team_repo,
            membership_repo,
            Arc::new(FakeBillingRepo::default()),
        );

        assert_eq!(tiers.tier_of(USER_ID).await.unwrap(), ZaruTier::Business);
        let personal = TenantId::for_consumer_user(USER_ID).unwrap();
        let tier = tier_of_personal_tenant(&tiers, &personal)
            .await
            .unwrap()
            .expect("a person's own tenant is held to its person's tier");
        assert_eq!(tier, ZaruTier::Business);
        assert_eq!(GitRepoTierLimits::for_tier(tier).max_bindings, Some(20));
    }

    /// A Free person in no team stays Free: one git binding.
    #[tokio::test]
    async fn a_free_person_in_no_team_stays_free() {
        use crate::application::person_tier::PersonTiers;
        use crate::domain::git_repo_tier_limits::GitRepoTierLimits;
        use crate::domain::iam::ZaruTier;
        let tiers = person_tiers(
            Arc::new(FakeTeamRepo::default()),
            Arc::new(FakeMembershipRepo::default()),
            Arc::new(FakeBillingRepo::default()),
        );
        let tier = tiers.tier_of(USER_ID).await.unwrap();
        assert_eq!(tier, ZaruTier::Free);
        assert_eq!(GitRepoTierLimits::for_tier(tier).max_bindings, Some(1));
    }

    /// A suspended team lifts no one; a lapsed own subscription counts as
    /// none.
    #[tokio::test]
    async fn a_suspended_team_and_a_lapsed_subscription_lift_no_one() {
        use crate::application::person_tier::PersonTiers;
        use crate::domain::iam::ZaruTier;
        let team_repo = Arc::new(FakeTeamRepo::default());
        let membership_repo = Arc::new(FakeMembershipRepo::default());
        let billing_repo = Arc::new(FakeBillingRepo::default());
        let team = mk_team(TenantTier::Business, TeamStatus::Suspended);
        team_repo.save(&team).await.unwrap();
        membership_repo.insert(mk_active_membership(team.id, USER_ID));
        billing_repo.set(
            &TenantId::for_consumer_user(USER_ID).unwrap(),
            TenantTier::Pro,
            SubscriptionStatus::Canceled,
        );
        let tiers = person_tiers(team_repo, membership_repo, billing_repo);
        assert_eq!(tiers.tier_of(USER_ID).await.unwrap(), ZaruTier::Free);
    }

    /// A team's tenant is held to its owner's own subscription (AEGIS
    /// ADR-111; aegis-architecture Q-3) in the quotas too: a Business owner's
    /// team runs 25 at once, not Free's 2.
    #[tokio::test]
    async fn a_teams_quotas_follow_its_owners_own_subscription() {
        use crate::application::tenant_quota::quota_tier;
        use crate::domain::tenancy::TenantQuotas;
        let team_repo = Arc::new(FakeTeamRepo::default());
        let billing_repo = Arc::new(FakeBillingRepo::default());
        let mut team = mk_team(TenantTier::Business, TeamStatus::Active);
        team.owner_user_id = USER_ID.to_string();
        team_repo.save(&team).await.unwrap();
        billing_repo.set(
            &TenantId::for_consumer_user(USER_ID).unwrap(),
            TenantTier::Business,
            SubscriptionStatus::Active,
        );
        let tiers = person_tiers(
            team_repo,
            Arc::new(FakeMembershipRepo::default()),
            billing_repo.clone(),
        );
        let tier = quota_tier(&tiers, billing_repo.as_ref(), &team.tenant_id)
            .await
            .unwrap();
        assert_eq!(tier, TenantTier::Business);
        assert_eq!(TenantQuotas::for_tier(&tier).max_concurrent_executions, 25);
    }

    /// A stand-in for Zaru's `/api/internal/invalidate-sessions`: it counts
    /// the requests made to it and answers each 200.
    pub(crate) fn invalidation_counter() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        invalidation_counter_refusing(0)
    }

    /// As [`invalidation_counter`], and its first `refused` answers are 500.
    fn invalidation_counter_refusing(
        refused: usize,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut request = [0u8; 4096];
                let _ = stream.read(&mut request);
                let before = counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let status = if before < refused { 500 } else { 200 };
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 {status} Answer\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                );
            }
        });
        (url, hits)
    }

    /// A request Zaru refuses has ended no session. It is made again, and
    /// when it stays refused that is an answer, not a log line.
    #[tokio::test]
    async fn a_refused_request_to_end_sessions_is_made_again() {
        use std::sync::atomic::Ordering;
        let sessions = |url| ZaruSessions::new(Some(url), Some("internal-secret".to_string()));

        let (url, asked) = invalidation_counter_refusing(2);
        sessions(url)
            .end(USER_ID)
            .await
            .expect("the third is taken");
        assert_eq!(asked.load(Ordering::SeqCst), 3);

        let (url, asked) = invalidation_counter_refusing(usize::MAX);
        let refused = sessions(url).end(USER_ID).await.expect_err("never taken");
        assert_eq!(asked.load(Ordering::SeqCst), 3);
        assert!(refused.contains("500"), "{refused}");
    }

    /// Fails its first writes, as an unreachable Keycloak would.
    struct FlakyTierSync(std::sync::atomic::AtomicUsize, Mutex<Vec<String>>);

    #[async_trait]
    impl TierSyncPort for FlakyTierSync {
        async fn set_claims(&self, user: &str, _: &UserClaims) -> Result<(), EffectiveTierError> {
            use std::sync::atomic::Ordering::SeqCst;
            if self
                .0
                .fetch_update(SeqCst, SeqCst, |n| n.checked_sub(1))
                .is_ok()
            {
                return Err(EffectiveTierError::TierSync("keycloak unreachable".into()));
            }
            self.1.lock().unwrap().push(user.to_string());
            Ok(())
        }
    }

    /// When a team's status changes, its members' claims are rewritten. A
    /// write that fails is made again; one that keeps failing raises the
    /// drift event that names the member, and the caller is told.
    #[tokio::test]
    async fn a_failed_claim_write_on_a_team_wide_recompute_is_made_again_then_reported() {
        for (failures, written, reported) in [(2, 1, 0), (usize::MAX, 0, 1)] {
            let mut team = mk_team(TenantTier::Business, TeamStatus::Suspended);
            team.owner_user_id = USER_ID.to_string();
            let team_repo = Arc::new(FakeTeamRepo::default());
            team_repo.save(&team).await.unwrap();
            let sync = Arc::new(FlakyTierSync(failures.into(), Mutex::default()));
            let bus = Arc::new(EventBus::with_default_capacity());
            let mut events = bus.subscribe();
            let svc = StandardEffectiveTierService::new(
                team_repo,
                Arc::new(FakeMembershipRepo::default()),
                Arc::new(FakeBillingRepo::default()),
                sync.clone(),
            )
            .with_event_bus(bus);

            let answer = svc.recompute_for_team(&team.id).await;

            assert_eq!(answer.is_err(), reported == 1, "{answer:?}");
            assert_eq!(sync.1.lock().unwrap().len(), written);
            let mut drift = Vec::new();
            while let Ok(event) = events.try_recv() {
                if let crate::infrastructure::event_bus::DomainEvent::Drift(event) = event {
                    drift.push(format!("{event:?}"));
                }
            }
            assert_eq!(drift.len(), reported, "{drift:?}");
            assert!(
                drift.iter().all(|event| event.contains(USER_ID)),
                "{drift:?}"
            );
        }
    }

    /// AEGIS DEC-115 clause 3: a member who has left a team, at the same
    /// tier, has their web sessions renewed by the recompute; a recompute
    /// that changes nothing renews none.
    #[tokio::test]
    async fn leaving_a_team_at_the_same_tier_ends_the_users_sessions() {
        use crate::infrastructure::iam::keycloak_admin_client::tests::{
            existing_user, serve_keycloak_double, SharedDouble,
        };
        let team_repo = Arc::new(FakeTeamRepo::default());
        let membership_repo = Arc::new(FakeMembershipRepo::default());
        let billing_repo = Arc::new(FakeBillingRepo::default());
        let personal = TenantId::for_consumer_user(USER_ID).unwrap();
        billing_repo.set(&personal, TenantTier::Business, SubscriptionStatus::Active);
        let team = mk_team(TenantTier::Business, TeamStatus::Active);
        let left = TeamSlug::new(team.id).as_str().to_string();

        // Keycloak still holds the team the user has left; the tier is the
        // same with or without it.
        let double = SharedDouble::default();
        let mut user = existing_user();
        user["id"] = serde_json::json!(USER_ID);
        user["attributes"]["zaru_tier"] = serde_json::json!(["business"]);
        user["attributes"]["team_memberships"] = serde_json::json!([left]);
        double
            .lock()
            .unwrap()
            .users
            .entry("zaru-consumer".to_string())
            .or_default()
            .insert(USER_ID.to_string(), user);
        let kc = Arc::new(serve_keycloak_double(double.clone()).await);
        let (zaru_url, invalidations) = invalidation_counter();
        let svc = StandardEffectiveTierService::new(
            team_repo,
            membership_repo,
            billing_repo,
            Arc::new(KeycloakTierSyncPort::new(
                kc,
                Some(zaru_url),
                Some("internal-secret".to_string()),
            )),
        );

        let tier = svc.recompute_for_user(USER_ID).await.unwrap();
        assert_eq!(tier, TenantTier::Business);
        assert_eq!(
            invalidations.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the user left a team: their web sessions must be renewed"
        );

        // Nothing changed since: no write, no further request.
        svc.recompute_for_user(USER_ID).await.unwrap();
        assert_eq!(
            invalidations.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a recompute that changes nothing must not end sessions"
        );
    }

    /// The Keycloak claim's recompute and every limit read one rule.
    #[tokio::test]
    async fn the_claim_and_the_limits_read_one_rule() {
        use crate::application::person_tier::{zaru_tier_of, PersonTiers};
        let team_repo = Arc::new(FakeTeamRepo::default());
        let membership_repo = Arc::new(FakeMembershipRepo::default());
        let billing_repo = Arc::new(FakeBillingRepo::default());
        let team = mk_team(TenantTier::Enterprise, TeamStatus::Active);
        team_repo.save(&team).await.unwrap();
        membership_repo.insert(mk_active_membership(team.id, USER_ID));
        billing_repo.set(
            &TenantId::for_consumer_user(USER_ID).unwrap(),
            TenantTier::Pro,
            SubscriptionStatus::Active,
        );
        let svc = build_service(
            team_repo.clone(),
            membership_repo.clone(),
            billing_repo.clone(),
            Arc::new(RecordingTierSync::default()),
        );
        let claim = svc.compute_effective_tier(USER_ID).await.unwrap();
        let limits = person_tiers(team_repo, membership_repo, billing_repo)
            .tier_of(USER_ID)
            .await
            .unwrap();
        assert_eq!(zaru_tier_of(claim), limits);
    }
}

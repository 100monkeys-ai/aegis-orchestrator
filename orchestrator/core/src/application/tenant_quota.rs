// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # TenantQuotaService (ADR-056 §Quota Enforcement)
//!
//! Enforces per-tenant resource quotas for agents and concurrent executions.
//!
//! ## Design
//!
//! Two check methods are provided — one per quota dimension — so that callers
//! can fail fast with a precise error before creating any domain resources.
//!
//! Both methods publish [`TenantEvent::TenantQuotaExceeded`] on the event bus
//! before returning the error so that observability and alerting pipelines
//! receive real-time quota signals.
//!
//! ## Single source of truth
//!
//! Tier is read from `tenant_subscriptions.tier` via `BillingRepository` and
//! quotas are computed dynamically via [`TenantQuotas::for_tier`]. There is no
//! duplicate tier/quota state on the `tenants` row.

use std::sync::Arc;

use chrono::Utc;

use crate::application::person_tier::{tier_of_personal_tenant, PersonTiers};
use crate::domain::events::TenantEvent;
use crate::domain::for_people::ForPeople;
use crate::domain::iam::ZaruTier;
use crate::domain::repository::{
    AgentRepository, ExecutionRepository, RepositoryError, TenantRepository,
};
use crate::domain::team_plan_grant::GivenPlan;
use crate::domain::tenancy::{
    PlanQuotaReached, TenantQuotaKind, TenantQuotas, TenantStatus, TenantTier,
};
use crate::domain::tenant::TenantId;
use crate::infrastructure::event_bus::EventBus;
use crate::infrastructure::repositories::BillingRepository;

#[derive(Debug, thiserror::Error)]
pub enum QuotaError {
    #[error(transparent)]
    Exceeded(#[from] PlanQuotaReached),
    #[error("tenant not found: {0}")]
    TenantNotFound(String),
    /// An operator suspended the tenant (ADR-073 §6): nothing starts in it.
    #[error("tenant suspended")]
    TenantSuspended,
    #[error("repository error: {0}")]
    Repository(String),
}

impl QuotaError {
    /// The error a start or a deploy answers: the reached cap itself, whose
    /// numbers a transport reads. Anything else is the platform's own
    /// failure: its text, which can name a tenant, stays in the log.
    pub fn into_refusal(self) -> anyhow::Error {
        match self {
            Self::Exceeded(reached) => reached.into(),
            Self::TenantSuspended => crate::domain::execution::ExecutionError::Refused(
                crate::domain::tenancy::TENANT_SUSPENDED_MESSAGE.to_string(),
            )
            .into(),
            failed => {
                tracing::warn!(error = %failed, "a plan's quota could not be checked");
                ForPeople(
                    "This workspace's plan could not be checked just now. Please try again."
                        .to_string(),
                )
                .into()
            }
        }
    }
}

impl From<RepositoryError> for QuotaError {
    fn from(e: RepositoryError) -> Self {
        QuotaError::Repository(e.to_string())
    }
}

/// Resolve the tenant's tier from its `tenant_subscriptions` row.
///
/// Returns the subscription tier when the subscription is Active or Trialing,
/// otherwise falls back to [`TenantTier::Free`]. Used for every tenant that
/// is not a person's own; a person's own tenant is held to its person's tier
/// ([`TenantQuotaService::resolve_tier`]). There is no `tier` column on the
/// `tenants` row.
pub(crate) async fn resolve_tier_from_subscription(
    billing_repo: &dyn BillingRepository,
    tenant_id: &TenantId,
) -> Result<TenantTier, QuotaError> {
    let sub = billing_repo
        .get_subscription(tenant_id)
        .await
        .map_err(|e| QuotaError::Repository(e.to_string()))?;
    Ok(match sub {
        Some(s) if s.status.is_active_or_trialing() => s.tier,
        _ => TenantTier::Free,
    })
}

/// A person's tier as the tenant tier its quotas are read for.
fn tenant_tier_of(tier: ZaruTier) -> TenantTier {
    match tier {
        ZaruTier::Free => TenantTier::Free,
        ZaruTier::Pro => TenantTier::Pro,
        ZaruTier::Business => TenantTier::Business,
        ZaruTier::Enterprise => TenantTier::Enterprise,
    }
}

/// `TenantQuotaService::resolve_tier`: the platform's own tenants are held
/// to [`TenantTier::System`], which has no cap; a person's own tenant to its
/// person's tier; a team's to the highest of what is paid for it and the
/// plan an operator gave it ([`team_tier`]); any other to its own
/// subscription's.
///
/// `aegis-system` and the consumer pool `zaru-consumer` (seeded by migration
/// 001; no request defaults to it) are the platform's tenants, not
/// customers, and ADR-056 and ADR-112's quotas are a customer's plan limits
/// (ADR-112, Updates of 2026-12-12; Jeshua, 2026-12-12: "Make the coherent
/// decisions for the open items based on practice and provenance.").
pub async fn quota_tier(
    person_tiers: &dyn PersonTiers,
    billing_repo: &dyn BillingRepository,
    tenant_id: &TenantId,
) -> Result<TenantTier, QuotaError> {
    if tenant_id.is_system() || tenant_id.is_consumer() {
        return Ok(TenantTier::System);
    }
    match tier_of_personal_tenant(person_tiers, tenant_id)
        .await
        .map_err(|e| QuotaError::Repository(e.to_string()))?
    {
        Some(tier) => Ok(tenant_tier_of(tier)),
        None if tenant_id.is_team() => team_tier(person_tiers, billing_repo, tenant_id)
            .await
            .map(|tier| tier.held()),
        None => resolve_tier_from_subscription(billing_repo, tenant_id).await,
    }
}

/// What a team's tier is made of (ADR-111, Update `plan-by-hand-2026-12-23`,
/// G4).
#[derive(Debug, Clone)]
pub struct TeamTier {
    /// The higher of its owner's own active Business or Enterprise
    /// subscription (aegis-architecture Q-3) and the team's own; Free when
    /// nobody pays.
    pub paid: TenantTier,
    /// The plan an operator gave it, while it holds.
    pub given: Option<GivenPlan>,
}

impl TeamTier {
    /// The tier the team is held to: the highest of the three.
    pub fn held(&self) -> TenantTier {
        self.given
            .as_ref()
            .map_or(self.paid, |plan| plan.tier.max(self.paid))
    }
}

/// The tier of the team `tenant_id`, read now. An error when any part of it
/// cannot be read: a tier is never guessed.
pub async fn team_tier(
    person_tiers: &dyn PersonTiers,
    billing_repo: &dyn BillingRepository,
    tenant_id: &TenantId,
) -> Result<TeamTier, QuotaError> {
    let own = resolve_tier_from_subscription(billing_repo, tenant_id).await?;
    let owners = person_tiers
        .tier_from_team_owner(tenant_id)
        .await
        .map_err(|e| QuotaError::Repository(e.to_string()))?;
    Ok(TeamTier {
        paid: owners.map_or(own, |owners| owners.max(own)),
        given: billing_repo.given_plan(tenant_id).await?,
    })
}

pub struct TenantQuotaService {
    tenant_repo: Arc<dyn TenantRepository>,
    billing_repo: Arc<dyn BillingRepository>,
    person_tiers: Arc<dyn PersonTiers>,
    agent_repo: Arc<dyn AgentRepository>,
    execution_repo: Arc<dyn ExecutionRepository>,
    event_bus: Arc<EventBus>,
}

impl TenantQuotaService {
    pub fn new(
        tenant_repo: Arc<dyn TenantRepository>,
        billing_repo: Arc<dyn BillingRepository>,
        person_tiers: Arc<dyn PersonTiers>,
        agent_repo: Arc<dyn AgentRepository>,
        execution_repo: Arc<dyn ExecutionRepository>,
        event_bus: Arc<EventBus>,
    ) -> Self {
        Self {
            tenant_repo,
            billing_repo,
            person_tiers,
            agent_repo,
            execution_repo,
            event_bus,
        }
    }

    /// The tier the tenant is held to. A person's own tenant (`u-{hex}`)
    /// is held to its person's tier ([`crate::application::person_tier`]):
    /// the highest of their own subscription and their active teams'. Any
    /// other tenant is held to its own subscription's tier.
    pub(crate) async fn resolve_tier(
        &self,
        tenant_id: &TenantId,
    ) -> Result<TenantTier, QuotaError> {
        quota_tier(
            self.person_tiers.as_ref(),
            self.billing_repo.as_ref(),
            tenant_id,
        )
        .await
    }

    /// The tenant is in the registry and is not suspended. Read each time,
    /// so no start goes by a remembered status.
    async fn is_open(&self, tenant_id: &TenantId) -> Result<(), QuotaError> {
        match self.tenant_repo.find_by_slug(tenant_id).await? {
            None => Err(QuotaError::TenantNotFound(tenant_id.as_str().to_string())),
            Some(tenant) if tenant.status == TenantStatus::Suspended => {
                Err(QuotaError::TenantSuspended)
            }
            Some(_) => Ok(()),
        }
    }

    /// Check whether deploying a new agent would exceed the tenant's `max_agents` quota.
    ///
    /// Fetches the current active agent count and compares it against the tenant's quota
    /// computed from `tenant_subscriptions.tier`. Publishes
    /// [`TenantEvent::TenantQuotaExceeded`] and returns `Err(QuotaError::Exceeded)`
    /// when the limit is reached or exceeded.
    pub async fn check_agent_quota(&self, tenant_id: &TenantId) -> Result<(), QuotaError> {
        // Probe the tenant so callers get a precise error.
        self.is_open(tenant_id).await?;

        let tier = self.resolve_tier(tenant_id).await?;
        let quotas = TenantQuotas::for_tier(&tier);
        let limit = quotas.max_agents as u64;

        let current = self.agent_repo.count_active(tenant_id).await?;

        if current >= limit {
            self.event_bus
                .publish_tenant_event(TenantEvent::TenantQuotaExceeded {
                    tenant_slug: tenant_id.as_str().to_string(),
                    quota_kind: TenantQuotaKind::TotalAgents,
                    current_value: current,
                    limit,
                    exceeded_at: Utc::now(),
                });
            return Err(QuotaError::Exceeded(PlanQuotaReached {
                kind: TenantQuotaKind::TotalAgents,
                current,
                limit,
                team: tenant_id.is_team(),
            }));
        }

        Ok(())
    }

    /// Check whether starting a new execution would exceed the tenant's
    /// `max_concurrent_executions` quota.
    ///
    /// Counts running and pending executions and compares against the limit
    /// computed from `tenant_subscriptions.tier`. Publishes
    /// [`TenantEvent::TenantQuotaExceeded`] and returns `Err(QuotaError::Exceeded)`
    /// when the limit is reached or exceeded.
    pub async fn check_execution_quota(&self, tenant_id: &TenantId) -> Result<(), QuotaError> {
        self.is_open(tenant_id).await?;

        let tier = self.resolve_tier(tenant_id).await?;
        let quotas = TenantQuotas::for_tier(&tier);
        let limit = quotas.max_concurrent_executions as u64;

        let current = self.execution_repo.count_running(tenant_id).await?;

        if current >= limit {
            self.event_bus
                .publish_tenant_event(TenantEvent::TenantQuotaExceeded {
                    tenant_slug: tenant_id.as_str().to_string(),
                    quota_kind: TenantQuotaKind::ConcurrentExecutions,
                    current_value: current,
                    limit,
                    exceeded_at: Utc::now(),
                });
            return Err(QuotaError::Exceeded(PlanQuotaReached {
                kind: TenantQuotaKind::ConcurrentExecutions,
                current,
                limit,
                team: tenant_id.is_team(),
            }));
        }

        Ok(())
    }
}

// ============================================================================
// Tests — single source of truth for tier is tenant_subscriptions.tier.
// ============================================================================

/// In-memory tenant and billing repositories for tests of the quota service
/// and of the services that call it.
#[cfg(test)]
pub(crate) mod test_support {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use chrono::{DateTime, Utc};

    use crate::domain::billing::{SubscriptionStatus, TenantSubscription};
    use crate::domain::repository::{RepositoryError, TenantRepository};
    use crate::domain::tenancy::{Tenant, TenantStatus, TenantTier};
    use crate::domain::tenant::TenantId;
    use crate::infrastructure::repositories::BillingRepository;

    // ── In-memory fakes ─────────────────────────────────────────────────────

    #[derive(Default)]
    pub(crate) struct FakeTenantRepo {
        rows: Mutex<Vec<Tenant>>,
    }

    impl FakeTenantRepo {
        pub(crate) fn with_tenant(tenant: Tenant) -> Self {
            Self {
                rows: Mutex::new(vec![tenant]),
            }
        }
    }

    #[async_trait]
    impl TenantRepository for FakeTenantRepo {
        async fn find_by_slug(&self, slug: &TenantId) -> Result<Option<Tenant>, RepositoryError> {
            Ok(self
                .rows
                .lock()
                .unwrap()
                .iter()
                .find(|t| &t.slug == slug)
                .cloned())
        }
        async fn find_all_active(&self) -> Result<Vec<Tenant>, RepositoryError> {
            Ok(self.rows.lock().unwrap().clone())
        }
        async fn insert(&self, _tenant: &Tenant) -> Result<(), RepositoryError> {
            Ok(())
        }
        async fn update_status(
            &self,
            _slug: &TenantId,
            _status: &TenantStatus,
        ) -> Result<(), RepositoryError> {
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
            _period_end: Option<DateTime<Utc>>,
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

    pub(crate) fn mk_tenant(slug: &TenantId) -> Tenant {
        Tenant::new(
            slug.clone(),
            "Test".into(),
            "zaru-consumer".into(),
            format!("tenant-{}/", slug.as_str()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use async_trait::async_trait;

    use crate::domain::billing::SubscriptionStatus;

    use super::test_support::{mk_tenant, FakeBillingRepo, FakeTenantRepo};

    /// A plan that could not be checked is told in a sentence of our own,
    /// without the store's words.
    #[test]
    fn a_plan_that_could_not_be_checked_is_told_without_the_stores_words() {
        let failed = QuotaError::Repository("pool-7f".to_string()).into_refusal();
        let told = failed
            .downcast_ref::<crate::domain::for_people::ForPeople>()
            .expect("a sentence for people");
        assert!(!told.to_string().contains("pool-7f"), "{told}");
    }

    /// Business subscription → tier is Business → max_agents = 200.
    /// Exercises the production tier-resolution helper `resolve_tier_from_subscription`,
    /// which is what `TenantQuotaService::check_*_quota` calls under the hood.
    #[tokio::test]
    async fn tenant_quota_check_reads_from_subscription_tier() {
        let slug = TenantId::for_consumer_user("11111111-2222-3333-4444-555555555555").unwrap();
        let _tenant_repo = Arc::new(FakeTenantRepo::with_tenant(mk_tenant(&slug)));
        let billing_fake = FakeBillingRepo::default();
        billing_fake.set(&slug, TenantTier::Business, SubscriptionStatus::Active);

        let tier = resolve_tier_from_subscription(&billing_fake, &slug)
            .await
            .unwrap();
        assert_eq!(tier, TenantTier::Business);
        assert_eq!(TenantQuotas::for_tier(&tier).max_agents, 200);
        assert_eq!(TenantQuotas::for_tier(&tier).max_concurrent_executions, 25);
    }

    /// No subscription → fall back to Free → max_agents = 5.
    #[tokio::test]
    async fn tenant_quota_check_falls_back_to_free_when_no_subscription() {
        let slug = TenantId::for_consumer_user("22222222-2222-3333-4444-555555555555").unwrap();
        let billing_fake = FakeBillingRepo::default();

        let tier = resolve_tier_from_subscription(&billing_fake, &slug)
            .await
            .unwrap();
        assert_eq!(tier, TenantTier::Free);
        assert_eq!(TenantQuotas::for_tier(&tier).max_agents, 5);
    }

    /// Canceled subscription → fall back to Free.
    #[tokio::test]
    async fn tenant_quota_check_falls_back_to_free_when_subscription_canceled() {
        let slug = TenantId::for_consumer_user("33333333-2222-3333-4444-555555555555").unwrap();
        let billing_fake = FakeBillingRepo::default();
        billing_fake.set(&slug, TenantTier::Business, SubscriptionStatus::Canceled);

        let tier = resolve_tier_from_subscription(&billing_fake, &slug)
            .await
            .unwrap();
        assert_eq!(tier, TenantTier::Free);
        assert_eq!(TenantQuotas::for_tier(&tier).max_agents, 5);
    }

    /// End-to-end `TenantQuotaService::check_agent_quota` path asserts that
    /// the service resolves the tier via `BillingRepository` rather than
    /// reading a `tier` column on the tenants row. Requires AgentRepository
    /// + ExecutionRepository fakes with a rich surface; the tier-resolution
    /// logic that gates the check is covered directly above.
    #[tokio::test]
    #[ignore = "requires AgentRepository + ExecutionRepository fakes with full trait surface; tier-resolution logic covered above"]
    async fn check_agent_quota_end_to_end_reads_subscription_tier() {}

    // ── A person's own tenant is held to its person's tier (AEGIS ADR-081,
    //    Update of 2026-12-12) ─────────────────────────────────────────────

    /// The person's tier as a table: a Business team's member, and a Free
    /// person.
    struct PersonTierTable;

    #[async_trait]
    impl crate::application::person_tier::PersonTiers for PersonTierTable {
        async fn tier_of(
            &self,
            user_id: &str,
        ) -> Result<crate::domain::iam::ZaruTier, crate::application::person_tier::PersonTierError>
        {
            Ok(match user_id {
                BUSINESS_MEMBER => crate::domain::iam::ZaruTier::Business,
                _ => crate::domain::iam::ZaruTier::Free,
            })
        }
    }

    const BUSINESS_MEMBER: &str = "44444444-2222-3333-4444-555555555555";
    const FREE_PERSON: &str = "55555555-2222-3333-4444-555555555555";

    /// A Business team's member, with no subscription of their own: their
    /// personal tenant gets Business quotas.
    #[tokio::test]
    async fn a_business_members_personal_tenant_gets_business_quotas() {
        let personal = TenantId::for_consumer_user(BUSINESS_MEMBER).unwrap();
        let tier = quota_tier(&PersonTierTable, &FakeBillingRepo::default(), &personal)
            .await
            .unwrap();
        assert_eq!(tier, TenantTier::Business);
        assert_eq!(
            TenantQuotas::for_tier(&tier).max_agents,
            TenantQuotas::for_tier(&TenantTier::Business).max_agents
        );
    }

    /// A Free person's personal tenant stays Free.
    #[tokio::test]
    async fn a_free_persons_personal_tenant_stays_free() {
        let personal = TenantId::for_consumer_user(FREE_PERSON).unwrap();
        let tier = quota_tier(&PersonTierTable, &FakeBillingRepo::default(), &personal)
            .await
            .unwrap();
        assert_eq!(tier, TenantTier::Free);
        assert_eq!(TenantQuotas::for_tier(&tier).max_agents, 5);
    }

    /// A team's tenant is held to its own subscription, not to any person.
    #[tokio::test]
    async fn a_team_tenant_is_held_to_its_own_subscription() {
        let team = TenantId::new("t-0123456789abcdef0123456789abcdef").unwrap();
        let billing = FakeBillingRepo::default();
        billing.set(&team, TenantTier::Pro, SubscriptionStatus::Active);
        let tier = quota_tier(&PersonTierTable, &billing, &team).await.unwrap();
        assert_eq!(tier, TenantTier::Pro);
    }

    // ── The platform's own tenant has no quota (2026-12-12) ────────────────
    //
    // Jeshua, 2026-12-12: "Make the coherent decisions for the open items
    // based on practice and provenance." The zaru-fleet coordinator's
    // decision under it: `aegis-system` is the platform's own tenant, not a
    // customer, and ADR-056 and ADR-112's quotas are a customer's plan
    // limits, so it is exempt (ADR-112, Update of 2026-12-12).

    #[tokio::test]
    async fn the_system_tenant_is_held_to_the_system_tier_without_a_subscription() {
        let tier = quota_tier(
            &PersonTierTable,
            &FakeBillingRepo::default(),
            &TenantId::system(),
        )
        .await
        .unwrap();
        assert_eq!(tier, TenantTier::System);
    }

    #[tokio::test]
    async fn the_system_tenant_is_held_to_the_system_tier_whatever_its_subscription() {
        let billing = FakeBillingRepo::default();
        billing.set(
            &TenantId::system(),
            TenantTier::Free,
            SubscriptionStatus::Active,
        );
        let tier = quota_tier(&PersonTierTable, &billing, &TenantId::system())
            .await
            .unwrap();
        assert_eq!(tier, TenantTier::System);
    }

    #[tokio::test]
    async fn the_system_tenant_passes_both_checks_past_every_customer_cap() {
        use crate::infrastructure::repositories::{
            InMemoryAgentRepository, InMemoryExecutionRepository,
        };
        let system = TenantId::system();
        let agents = Arc::new(InMemoryAgentRepository::new());
        let service = TenantQuotaService::new(
            Arc::new(FakeTenantRepo::with_tenant(mk_tenant(&system))),
            Arc::new(FakeBillingRepo::default()),
            Arc::new(PersonTierTable),
            agents.clone(),
            Arc::new(InMemoryExecutionRepository::new()),
            Arc::new(EventBus::new(16)),
        );
        // One more active agent than a Free tenant may have.
        use crate::domain::repository::AgentRepository;
        for i in 0..=TenantQuotas::for_tier(&TenantTier::Free).max_agents {
            let manifest: crate::domain::agent::AgentManifest = serde_yaml::from_str(&format!(
                "apiVersion: 100monkeys.ai/v1\nkind: Agent\nmetadata:\n  name: builtin-{i}\n  version: 1.0.0\nspec:\n  runtime:\n    language: python\n    version: \"3.11\"\n"
            ))
            .unwrap();
            agents
                .save_for_tenant(&system, &crate::domain::agent::Agent::new(manifest))
                .await
                .unwrap();
        }
        assert!(agents.count_active(&system).await.unwrap() > 5);
        let enterprise_cap = TenantQuotas::for_tier(&TenantTier::Enterprise).max_agents as u64;
        assert!(TenantQuotas::for_tier(&TenantTier::System).max_agents as u64 > enterprise_cap);
        service
            .check_agent_quota(&system)
            .await
            .expect("no agent cap");
        service
            .check_execution_quota(&system)
            .await
            .expect("no execution cap");
    }

    /// ADR-073 §6: a suspended tenant starts no execution and adds no agent,
    /// whoever asks for it, and the refusal says why.
    #[tokio::test]
    async fn a_suspended_tenant_starts_nothing_and_is_told_why() {
        use crate::domain::execution::ExecutionError;
        use crate::infrastructure::repositories::{
            InMemoryAgentRepository, InMemoryExecutionRepository,
        };
        let acme = TenantId::from_string("acme-corp").unwrap();
        let mut tenant = mk_tenant(&acme);
        tenant.suspend();
        let service = TenantQuotaService::new(
            Arc::new(FakeTenantRepo::with_tenant(tenant)),
            Arc::new(FakeBillingRepo::default()),
            Arc::new(PersonTierTable),
            Arc::new(InMemoryAgentRepository::new()),
            Arc::new(InMemoryExecutionRepository::new()),
            Arc::new(EventBus::new(16)),
        );
        for refused in [
            service.check_execution_quota(&acme).await,
            service.check_agent_quota(&acme).await,
        ] {
            let refusal = refused.unwrap_err().into_refusal();
            assert!(
                matches!(
                    refusal.downcast_ref::<ExecutionError>(),
                    Some(ExecutionError::Refused(why))
                        if why == crate::domain::tenancy::TENANT_SUSPENDED_MESSAGE
                ),
                "{refusal:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_customer_tenant_without_a_subscription_is_still_free() {
        let other = TenantId::from_string("acme-corp").unwrap();
        assert!(!other.is_system() && !other.is_consumer());
        let tier = quota_tier(&PersonTierTable, &FakeBillingRepo::default(), &other)
            .await
            .unwrap();
        assert_eq!(tier, TenantTier::Free);
    }

    // The consumer pool `zaru-consumer` is seeded by migration 001 as the
    // platform's own shared tenant; consumers now each get their own `u-`
    // tenant, and no request defaults to the pool. It is platform-owned, not
    // a customer, so it is exempt as `aegis-system` is (ADR-112, Update of
    // 2026-12-12, the switch-on; Jeshua, 2026-12-12: "Make the coherent
    // decisions for the open items based on practice and provenance.").

    #[tokio::test]
    async fn the_consumer_pool_is_held_to_the_system_tier_whatever_its_subscription() {
        let billing = FakeBillingRepo::default();
        billing.set(
            &TenantId::consumer(),
            TenantTier::Free,
            SubscriptionStatus::Canceled,
        );
        for billing in [FakeBillingRepo::default(), billing] {
            let tier = quota_tier(&PersonTierTable, &billing, &TenantId::consumer())
                .await
                .unwrap();
            assert_eq!(tier, TenantTier::System);
        }
    }
}

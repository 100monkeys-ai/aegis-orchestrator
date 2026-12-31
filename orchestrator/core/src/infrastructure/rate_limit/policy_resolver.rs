// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Hierarchical Policy Resolver (ADR-072)
//!
//! Resolves the effective [`RateLimitPolicy`] for a request, window by
//! window (ADR-072 §4), from the three-level override hierarchy:
//!
//! 1. **User override** — `rate_limit_overrides WHERE user_id = ?`
//! 2. **Tenant override** — `rate_limit_overrides WHERE tenant_id = ?`
//! 3. **Tier default** — [`tier_defaults`] for the resolved [`ZaruTier`]
//!
//! The first level that names a window wins for that window. An override of
//! one window leaves every other window at the level below, so a window is
//! without a limit only when no level names it.
//!
//! A consumer user's tier is read from the store the `zaru_tier` claim is
//! written from ([`EffectiveTierService::compute_effective_tier`]), through
//! the [`ConsumerTierSource`] port, because the writers rebuild the
//! identity they pass (an execution's initiating user, a schedule's stored
//! owner) and the claim it carries is not the subscriber's live tier.
//!
//! A tenant user, a service account or a workload is held to the tier of
//! the tenant it acts in, read through the [`TenantTierSource`] port: the
//! tier that tenant's quotas are held to (`quota_tier`). That is how the
//! tenant-scope checks (`ExecutionService::start_execution`,
//! `StartWorkflowExecutionUseCase::start_execution_for_tenant`) and the
//! Temporal worker's agent states reach here, so a Free person's own tenant
//! is held to Free's executions, not Enterprise's (aegis-architecture W95).
//! Only an operator is held to Enterprise without reading a tier.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use sqlx::{PgPool, Row};

use crate::application::effective_tier_service::{
    EffectiveTierError, EffectiveTierService, StandardEffectiveTierService, TierSyncPort,
    UserClaims,
};
use crate::application::person_tier::{PersonTiers, RepositoryPersonTiers};
use crate::application::tenant_quota::quota_tier;
use crate::domain::iam::{IdentityKind, UserIdentity, ZaruTier};
use crate::domain::rate_limit::{
    tier_defaults, ConsumerTierSource, RateLimitBucket, RateLimitError, RateLimitPolicy,
    RateLimitPolicyResolver, RateLimitResourceType, RateLimitWindow, TenantTierSource,
};
use crate::domain::team::MembershipRepository;
use crate::domain::tenancy::TenantTier;
use crate::domain::tenant::TenantId;
use crate::infrastructure::repositories::{
    BillingRepository, PgMembershipRepository, PgTeamRepository, PostgresBillingRepository,
};

/// Every window a policy can name.
const ALL_BUCKETS: [RateLimitBucket; 5] = [
    RateLimitBucket::PerMinute,
    RateLimitBucket::Hourly,
    RateLimitBucket::Daily,
    RateLimitBucket::Weekly,
    RateLimitBucket::Monthly,
];

/// A consumer's tier from the orchestrator's database: the effective tier
/// [`EffectiveTierService::compute_effective_tier`] computes, the value the
/// Keycloak `zaru_tier` claim is written from. A user the store holds
/// nothing for (no subscription row, no active membership) answers `None`.
pub struct EffectiveTierSource {
    tiers: Arc<dyn EffectiveTierService>,
    billing: Arc<dyn BillingRepository>,
    memberships: Arc<dyn MembershipRepository>,
}

impl EffectiveTierSource {
    /// The store in `pool`, read only.
    pub fn from_pool(pool: PgPool) -> Self {
        let billing: Arc<dyn BillingRepository> =
            Arc::new(PostgresBillingRepository::new(pool.clone()));
        let memberships: Arc<dyn MembershipRepository> =
            Arc::new(PgMembershipRepository::new(pool.clone()));
        let tiers = Arc::new(StandardEffectiveTierService::new(
            Arc::new(PgTeamRepository::new(pool)),
            memberships.clone(),
            billing.clone(),
            Arc::new(NoClaimWrites),
        ));
        Self {
            tiers,
            billing,
            memberships,
        }
    }
}

/// The resolver computes tiers and writes no claim: the tier service it
/// reads through is given a sync port that refuses every write.
struct NoClaimWrites;

#[async_trait]
impl TierSyncPort for NoClaimWrites {
    async fn set_claims(&self, _: &str, _: &UserClaims) -> Result<(), EffectiveTierError> {
        Err(EffectiveTierError::TierSync(
            "the rate-limit resolver reads tiers and writes no claim".into(),
        ))
    }
}

#[async_trait]
impl ConsumerTierSource for EffectiveTierSource {
    async fn consumer_tier(&self, sub: &str) -> Result<Option<ZaruTier>, RateLimitError> {
        let failed = |e: String| RateLimitError::PolicyResolutionFailed(e);
        let Ok(personal_tenant) = TenantId::for_consumer_user(sub) else {
            return Ok(None);
        };
        let subscribed = self
            .billing
            .get_subscription(&personal_tenant)
            .await
            .map_err(|e| failed(format!("get_subscription: {e}")))?
            .is_some();
        if !subscribed
            && self
                .memberships
                .find_active_for_user(sub)
                .await
                .map_err(|e| failed(format!("find_active_for_user: {e}")))?
                .is_empty()
        {
            return Ok(None);
        }
        let tier = self
            .tiers
            .compute_effective_tier(sub)
            .await
            .map_err(|e| failed(e.to_string()))?;
        Ok(ZaruTier::from_claim(tier.as_keycloak_str()))
    }
}

/// A tenant's tier from the orchestrator's database: the tier its quotas
/// are held to (`quota_tier`). A person's own tenant (`u-{hex}`) is held
/// to its person's tier (the highest of their own subscription and their
/// active, non-suspended teams', [`crate::application::person_tier`]); a
/// team's to the highest of its owner's own active Business or Enterprise
/// subscription, the team's own and the plan an operator gave it, else Free;
/// any other tenant to its
/// own active subscription's, else Free; the platform's own tenants to
/// Enterprise.
pub struct QuotaTierSource {
    person_tiers: Arc<dyn PersonTiers>,
    billing: Arc<dyn BillingRepository>,
}

impl QuotaTierSource {
    /// The store in `pool`, read only.
    pub fn from_pool(pool: PgPool) -> Self {
        let billing: Arc<dyn BillingRepository> =
            Arc::new(PostgresBillingRepository::new(pool.clone()));
        let person_tiers = Arc::new(RepositoryPersonTiers::new(
            Arc::new(PgTeamRepository::new(pool.clone())),
            Arc::new(PgMembershipRepository::new(pool)),
            billing.clone(),
        ));
        Self {
            person_tiers,
            billing,
        }
    }
}

#[async_trait]
impl TenantTierSource for QuotaTierSource {
    async fn tenant_tier(&self, tenant_id: &TenantId) -> Result<ZaruTier, RateLimitError> {
        let tier = quota_tier(self.person_tiers.as_ref(), self.billing.as_ref(), tenant_id)
            .await
            .map_err(|e| RateLimitError::PolicyResolutionFailed(format!("quota_tier: {e}")))?;
        Ok(match tier {
            TenantTier::Free => ZaruTier::Free,
            TenantTier::Pro => ZaruTier::Pro,
            TenantTier::Business => ZaruTier::Business,
            TenantTier::Enterprise | TenantTier::System => ZaruTier::Enterprise,
        })
    }
}

/// Resolves rate-limit policies using the override hierarchy:
/// user → tenant → tier defaults.
pub struct HierarchicalPolicyResolver {
    pool: PgPool,
    consumer_tiers: Arc<dyn ConsumerTierSource>,
    tenant_tiers: Arc<dyn TenantTierSource>,
}

impl HierarchicalPolicyResolver {
    /// Overrides from `pool`, and a consumer's tier from the effective tier
    /// the same database holds ([`EffectiveTierSource`]).
    pub fn new(pool: PgPool) -> Self {
        let consumer_tiers = Arc::new(EffectiveTierSource::from_pool(pool.clone()));
        let tenant_tiers = Arc::new(QuotaTierSource::from_pool(pool.clone()));
        Self {
            pool,
            consumer_tiers,
            tenant_tiers,
        }
    }

    /// Read a consumer's tier from `source` instead.
    pub fn with_consumer_tiers(mut self, source: Arc<dyn ConsumerTierSource>) -> Self {
        self.consumer_tiers = source;
        self
    }

    /// Read a tenant's tier from `source` instead.
    pub fn with_tenant_tiers(mut self, source: Arc<dyn TenantTierSource>) -> Self {
        self.tenant_tiers = source;
        self
    }

    /// The tier a policy's defaults are taken from (ADR-072 §3): for a
    /// consumer user the effective tier the store holds, or the identity's
    /// claim when the store holds nothing for the user or cannot be read;
    /// for an operator Enterprise; for a tenant user, a service account or
    /// a workload the tier `tenant_id` is held to ([`TenantTierSource`]). A
    /// tenant tier that cannot be read fails the resolution: it is never
    /// guessed, least of all as Enterprise.
    async fn tier_for(
        &self,
        identity: &UserIdentity,
        tenant_id: &TenantId,
    ) -> Result<ZaruTier, RateLimitError> {
        let Some(claimed) = Self::claimed_tier(identity) else {
            return self.tenant_tiers.tenant_tier(tenant_id).await;
        };
        if !matches!(identity.identity_kind, IdentityKind::ConsumerUser { .. }) {
            return Ok(claimed);
        }
        match self.consumer_tiers.consumer_tier(&identity.sub).await {
            Ok(Some(tier)) => Ok(tier),
            Ok(None) => Ok(claimed),
            Err(e) => {
                tracing::warn!(
                    user_id = %identity.sub,
                    error = %e,
                    "effective tier unreadable; the identity's claim stands"
                );
                Ok(claimed)
            }
        }
    }

    /// The tier the identity itself names: a consumer user's JWT claim, and
    /// Enterprise for an operator. `None` for a tenant user, a service
    /// account or a workload, which name no tier of their own and are held
    /// to their tenant's ([`Self::tier_for`]).
    fn claimed_tier(identity: &UserIdentity) -> Option<ZaruTier> {
        match &identity.identity_kind {
            IdentityKind::ConsumerUser { zaru_tier, .. } => Some(zaru_tier.clone()),
            IdentityKind::Operator { .. } => Some(ZaruTier::Enterprise),
            IdentityKind::TenantUser { .. }
            | IdentityKind::ServiceAccount { .. }
            | IdentityKind::Workload { .. } => None,
        }
    }

    /// Serialize a [`RateLimitResourceType`] to the string representation
    /// stored in the `rate_limit_overrides.resource_type` column.
    fn resource_type_to_db(resource_type: &RateLimitResourceType) -> String {
        match resource_type {
            RateLimitResourceType::SealToolCall { tool_pattern } => {
                format!("seal_tool:{tool_pattern}")
            }
            RateLimitResourceType::AgentExecution => "agent_execution".into(),
            RateLimitResourceType::WorkflowExecution => "workflow_execution".into(),
            RateLimitResourceType::LlmCall => "llm_call".into(),
            RateLimitResourceType::LlmToken => "llm_token".into(),
        }
    }

    /// Parse a `rate_limit_overrides.bucket` column value into a
    /// [`RateLimitBucket`].
    fn bucket_from_db(s: &str) -> Option<RateLimitBucket> {
        match s {
            "per_minute" => Some(RateLimitBucket::PerMinute),
            "hourly" => Some(RateLimitBucket::Hourly),
            "daily" => Some(RateLimitBucket::Daily),
            "weekly" => Some(RateLimitBucket::Weekly),
            "monthly" => Some(RateLimitBucket::Monthly),
            _ => None,
        }
    }

    /// The windows a user's override rows name for a resource.
    async fn load_user_overrides(
        &self,
        user_id: &str,
        resource_type_str: &str,
    ) -> Result<HashMap<RateLimitBucket, RateLimitWindow>, RateLimitError> {
        let rows = sqlx::query(
            r#"
            SELECT bucket, limit_value, burst_value
            FROM rate_limit_overrides
            WHERE user_id = $1 AND resource_type = $2
            "#,
        )
        .bind(user_id)
        .bind(resource_type_str)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RateLimitError::PolicyResolutionFailed(e.to_string()))?;

        Ok(Self::rows_to_windows(&rows))
    }

    /// The windows a tenant's override rows name for a resource.
    async fn load_tenant_overrides(
        &self,
        tenant_id: &str,
        resource_type_str: &str,
    ) -> Result<HashMap<RateLimitBucket, RateLimitWindow>, RateLimitError> {
        let rows = sqlx::query(
            r#"
            SELECT bucket, limit_value, burst_value
            FROM rate_limit_overrides
            WHERE tenant_id = $1 AND resource_type = $2
            "#,
        )
        .bind(tenant_id)
        .bind(resource_type_str)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RateLimitError::PolicyResolutionFailed(e.to_string()))?;

        Ok(Self::rows_to_windows(&rows))
    }

    /// Convert database rows into a bucket→window map. A row whose bucket is
    /// not one of ours names no window.
    fn rows_to_windows(
        rows: &[sqlx::postgres::PgRow],
    ) -> HashMap<RateLimitBucket, RateLimitWindow> {
        let mut windows = HashMap::new();
        for row in rows {
            let bucket_str: String = row.get("bucket");
            let limit_value: i64 = row.get("limit_value");
            let burst_value: Option<i64> = row.get("burst_value");

            if let Some(bucket) = Self::bucket_from_db(&bucket_str) {
                windows.insert(
                    bucket,
                    RateLimitWindow {
                        limit: limit_value as u64,
                        window_seconds: bucket.window_seconds(),
                        burst: burst_value.map(|v| v as u64),
                    },
                );
            }
        }

        windows
    }
}

#[async_trait]
impl RateLimitPolicyResolver for HierarchicalPolicyResolver {
    async fn resolve_policy(
        &self,
        identity: &UserIdentity,
        tenant_id: &TenantId,
        resource_type: &RateLimitResourceType,
    ) -> Result<RateLimitPolicy, RateLimitError> {
        let resource_str = Self::resource_type_to_db(resource_type);

        // The tenant's windows, with the user's laid over them.
        let mut windows = self
            .load_tenant_overrides(tenant_id.as_str(), &resource_str)
            .await?;
        windows.extend(
            self.load_user_overrides(&identity.sub, &resource_str)
                .await?,
        );

        // A window neither names is the tier's. Overrides that name every
        // window need no tier read.
        if !ALL_BUCKETS.iter().all(|b| windows.contains_key(b)) {
            let tier = self.tier_for(identity, tenant_id).await?;
            let defaults = tier_defaults(&tier)
                .into_iter()
                .find(|p| p.resource_type == *resource_type);
            for (bucket, window) in defaults.into_iter().flat_map(|p| p.windows) {
                windows.entry(bucket).or_insert(window);
            }
        }

        Ok(RateLimitPolicy {
            resource_type: resource_type.clone(),
            windows,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::rate_limit::override_repository::{
        CreateOverrideRequest, RateLimitOverrideRepository,
    };
    use crate::infrastructure::repositories::test_db::TestDb;

    #[test]
    fn claimed_tier_consumer_free() {
        let identity = UserIdentity {
            sub: "u-1".into(),
            realm_slug: "zaru-consumer".into(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::ConsumerUser {
                zaru_tier: ZaruTier::Free,
                tenant_id: crate::domain::tenant::TenantId::consumer(),
            },
        };
        assert_eq!(
            HierarchicalPolicyResolver::claimed_tier(&identity),
            Some(ZaruTier::Free)
        );
    }

    #[test]
    fn claimed_tier_consumer_pro() {
        let identity = UserIdentity {
            sub: "u-2".into(),
            realm_slug: "zaru-consumer".into(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::ConsumerUser {
                zaru_tier: ZaruTier::Pro,
                tenant_id: crate::domain::tenant::TenantId::consumer(),
            },
        };
        assert_eq!(
            HierarchicalPolicyResolver::claimed_tier(&identity),
            Some(ZaruTier::Pro)
        );
    }

    #[test]
    fn claimed_tier_tenant_user_names_none() {
        let identity = UserIdentity {
            sub: "u-3".into(),
            realm_slug: "tenant-acme".into(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::TenantUser {
                tenant_slug: "acme".into(),
            },
        };
        assert_eq!(HierarchicalPolicyResolver::claimed_tier(&identity), None);
    }

    #[test]
    fn claimed_tier_operator_is_enterprise() {
        let identity = UserIdentity {
            sub: "u-4".into(),
            realm_slug: "aegis-system".into(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::Operator {
                aegis_role: crate::domain::iam::AegisRole::Admin,
            },
        };
        assert_eq!(
            HierarchicalPolicyResolver::claimed_tier(&identity),
            Some(ZaruTier::Enterprise)
        );
    }

    #[test]
    fn claimed_tier_service_account_names_none() {
        let identity = UserIdentity {
            sub: "sa-1".into(),
            realm_slug: "aegis-system".into(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::ServiceAccount {
                client_id: "aegis-sdk".into(),
            },
        };
        assert_eq!(HierarchicalPolicyResolver::claimed_tier(&identity), None);
    }

    /// A tier store answering one value for every user.
    struct FixedTiers(Result<Option<ZaruTier>, ()>);

    #[async_trait]
    impl ConsumerTierSource for FixedTiers {
        async fn consumer_tier(&self, _: &str) -> Result<Option<ZaruTier>, RateLimitError> {
            self.0
                .clone()
                .map_err(|_| RateLimitError::PolicyResolutionFailed("unreachable".into()))
        }
    }

    /// A tenant tier store answering one value for every tenant.
    struct FixedTenantTiers(Result<ZaruTier, ()>);

    #[async_trait]
    impl TenantTierSource for FixedTenantTiers {
        async fn tenant_tier(&self, _: &TenantId) -> Result<ZaruTier, RateLimitError> {
            self.0
                .clone()
                .map_err(|_| RateLimitError::PolicyResolutionFailed("unreachable".into()))
        }
    }

    /// A resolver whose pool is never connected: `tier_for` reads only the
    /// tier stores.
    fn resolver_over(tiers: FixedTiers) -> HierarchicalPolicyResolver {
        resolver_with(tiers, FixedTenantTiers(Err(())))
    }

    fn resolver_with(tiers: FixedTiers, tenants: FixedTenantTiers) -> HierarchicalPolicyResolver {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused@127.0.0.1:1/unused")
            .unwrap();
        HierarchicalPolicyResolver::new(pool)
            .with_consumer_tiers(Arc::new(tiers))
            .with_tenant_tiers(Arc::new(tenants))
    }

    /// The tenant-scope checks' identity (`execution.rs`,
    /// `start_workflow_execution.rs`) and the Temporal worker.
    fn tenant_scoped_identities() -> [UserIdentity; 2] {
        [
            UserIdentity {
                sub: "tenant-scope".into(),
                realm_slug: "aegis-system".into(),
                email: None,
                email_verified: false,
                name: None,
                identity_kind: IdentityKind::TenantUser {
                    tenant_slug: "u-7".into(),
                },
            },
            UserIdentity {
                sub: "service-account-aegis-temporal-worker".into(),
                realm_slug: "aegis-system".into(),
                email: None,
                email_verified: false,
                name: None,
                identity_kind: IdentityKind::ServiceAccount {
                    client_id: "aegis-temporal-worker".into(),
                },
            },
        ]
    }

    /// W95: a tenant user and a service account are held to their tenant's
    /// tier, Free for a Free tenant and Enterprise for an Enterprise one.
    #[tokio::test]
    async fn tenant_scoped_identities_are_held_to_the_tenants_tier() {
        for tier in [ZaruTier::Free, ZaruTier::Enterprise] {
            let resolver = resolver_with(FixedTiers(Ok(None)), FixedTenantTiers(Ok(tier.clone())));
            for identity in tenant_scoped_identities() {
                assert_eq!(
                    resolver
                        .tier_for(&identity, &TenantId::consumer())
                        .await
                        .unwrap(),
                    tier,
                    "{} was not held to its tenant's tier",
                    identity.sub
                );
            }
        }
    }

    /// W95: an unreadable tenant tier fails the resolution; it is never
    /// guessed as Enterprise.
    #[tokio::test]
    async fn an_unreadable_tenant_tier_is_a_resolution_failure() {
        let resolver = resolver_with(FixedTiers(Ok(None)), FixedTenantTiers(Err(())));
        for identity in tenant_scoped_identities() {
            assert!(matches!(
                resolver.tier_for(&identity, &TenantId::consumer()).await,
                Err(RateLimitError::PolicyResolutionFailed(_))
            ));
        }
    }

    fn consumer_claiming(zaru_tier: ZaruTier) -> UserIdentity {
        UserIdentity {
            sub: "u-5".into(),
            realm_slug: "zaru-consumer".into(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::ConsumerUser {
                zaru_tier,
                tenant_id: crate::domain::tenant::TenantId::consumer(),
            },
        }
    }

    /// A consumer rebuilt at Free whose stored tier is Pro resolves Pro.
    #[tokio::test]
    async fn a_consumers_stored_tier_replaces_the_rebuilt_claim() {
        let resolver = resolver_over(FixedTiers(Ok(Some(ZaruTier::Pro))));
        assert_eq!(
            resolver
                .tier_for(&consumer_claiming(ZaruTier::Free), &TenantId::consumer())
                .await
                .unwrap(),
            ZaruTier::Pro
        );
    }

    /// With nothing stored, or the store unreadable, the claim stands.
    #[tokio::test]
    async fn a_consumer_with_no_stored_tier_or_an_unreadable_store_keeps_the_claim() {
        for tiers in [FixedTiers(Ok(None)), FixedTiers(Err(()))] {
            let resolver = resolver_over(tiers);
            assert_eq!(
                resolver
                    .tier_for(&consumer_claiming(ZaruTier::Pro), &TenantId::consumer())
                    .await
                    .unwrap(),
                ZaruTier::Pro
            );
        }
    }

    /// Neither store is read for an operator: it stays Enterprise.
    #[tokio::test]
    async fn an_operator_is_not_read_from_the_tier_store() {
        let resolver = resolver_with(
            FixedTiers(Ok(Some(ZaruTier::Free))),
            FixedTenantTiers(Ok(ZaruTier::Free)),
        );
        let operator = UserIdentity {
            sub: "u-6".into(),
            realm_slug: "aegis-system".into(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::Operator {
                aegis_role: crate::domain::iam::AegisRole::Admin,
            },
        };
        assert_eq!(
            resolver
                .tier_for(&operator, &TenantId::consumer())
                .await
                .unwrap(),
            ZaruTier::Enterprise
        );
    }

    async fn save(db: &TestDb, tenant: Option<&str>, user: Option<&str>, limits: &[(&str, i64)]) {
        let repo = RateLimitOverrideRepository::new(db.pool.clone());
        for (bucket, limit) in limits {
            let request = CreateOverrideRequest {
                tenant_id: tenant.map(str::to_owned),
                user_id: user.map(str::to_owned),
                resource_type: "agent_execution".into(),
                bucket: (*bucket).into(),
                limit_value: *limit,
                burst_value: None,
            };
            repo.upsert(&request, "op-1")
                .await
                .expect("save the override");
        }
    }

    /// The limits of an agent execution, minute to month, in a tenant of
    /// `tier` (an unreadable one for `Err`).
    async fn limits(
        db: &TestDb,
        identity: &UserIdentity,
        tier: Result<ZaruTier, ()>,
    ) -> Vec<Option<u64>> {
        let policy = HierarchicalPolicyResolver::new(db.pool.clone())
            .with_tenant_tiers(Arc::new(FixedTenantTiers(tier)))
            .resolve_policy(
                identity,
                &TenantId::consumer(),
                &RateLimitResourceType::AgentExecution,
            )
            .await
            .expect("resolve the policy");
        [
            RateLimitBucket::PerMinute,
            RateLimitBucket::Hourly,
            RateLimitBucket::Daily,
            RateLimitBucket::Weekly,
            RateLimitBucket::Monthly,
        ]
        .iter()
        .map(|bucket| policy.windows.get(bucket).map(|w| w.limit))
        .collect()
    }

    /// Each window is the user's override, else the tenant's, else the
    /// tier's (ADR-072 §4, DEC-72 clause 2; aegis-architecture ITEM-320).
    #[tokio::test]
    async fn an_override_changes_only_the_window_it_names() {
        let Some(db) = TestDb::migrated().await else {
            return;
        };
        let [identity, _] = tenant_scoped_identities();
        assert_eq!(
            limits(&db, &identity, Ok(ZaruTier::Free)).await,
            [Some(3), Some(5), Some(20), Some(80), Some(100)],
            "no override: the tier's windows"
        );

        save(&db, Some("zaru-consumer"), None, &[("monthly", 9_000)]).await;
        assert_eq!(
            limits(&db, &identity, Ok(ZaruTier::Free)).await,
            [Some(3), Some(5), Some(20), Some(80), Some(9_000)],
            "a tenant's monthly override keeps the tier's other windows"
        );

        save(&db, None, Some(&identity.sub), &[("daily", 700)]).await;
        assert_eq!(
            limits(&db, &identity, Ok(ZaruTier::Free)).await,
            [Some(3), Some(5), Some(700), Some(80), Some(9_000)],
            "a user's daily override keeps the tenant's month and the tier's rest"
        );
        db.drop().await;
    }

    /// Overrides that name every window resolve with no tier to read.
    #[tokio::test]
    async fn overrides_of_every_window_need_no_tier() {
        let Some(db) = TestDb::migrated().await else {
            return;
        };
        let [identity, _] = tenant_scoped_identities();
        save(
            &db,
            Some("zaru-consumer"),
            None,
            &[
                ("per_minute", 1),
                ("hourly", 2),
                ("daily", 3),
                ("weekly", 4),
                ("monthly", 5),
            ],
        )
        .await;
        assert_eq!(
            limits(&db, &identity, Err(())).await,
            [Some(1), Some(2), Some(3), Some(4), Some(5)]
        );
        db.drop().await;
    }

    #[test]
    fn resource_type_to_db_variants() {
        assert_eq!(
            HierarchicalPolicyResolver::resource_type_to_db(&RateLimitResourceType::AgentExecution),
            "agent_execution"
        );
        assert_eq!(
            HierarchicalPolicyResolver::resource_type_to_db(
                &RateLimitResourceType::WorkflowExecution
            ),
            "workflow_execution"
        );
        assert_eq!(
            HierarchicalPolicyResolver::resource_type_to_db(&RateLimitResourceType::LlmCall),
            "llm_call"
        );
        assert_eq!(
            HierarchicalPolicyResolver::resource_type_to_db(&RateLimitResourceType::LlmToken),
            "llm_token"
        );
        assert_eq!(
            HierarchicalPolicyResolver::resource_type_to_db(&RateLimitResourceType::SealToolCall {
                tool_pattern: "fs_*".into()
            }),
            "seal_tool:fs_*"
        );
    }

    #[test]
    fn bucket_from_db_roundtrip() {
        assert_eq!(
            HierarchicalPolicyResolver::bucket_from_db("per_minute"),
            Some(RateLimitBucket::PerMinute)
        );
        assert_eq!(
            HierarchicalPolicyResolver::bucket_from_db("hourly"),
            Some(RateLimitBucket::Hourly)
        );
        assert_eq!(
            HierarchicalPolicyResolver::bucket_from_db("daily"),
            Some(RateLimitBucket::Daily)
        );
        assert_eq!(
            HierarchicalPolicyResolver::bucket_from_db("weekly"),
            Some(RateLimitBucket::Weekly)
        );
        assert_eq!(
            HierarchicalPolicyResolver::bucket_from_db("monthly"),
            Some(RateLimitBucket::Monthly)
        );
        assert_eq!(HierarchicalPolicyResolver::bucket_from_db("unknown"), None);
    }
}

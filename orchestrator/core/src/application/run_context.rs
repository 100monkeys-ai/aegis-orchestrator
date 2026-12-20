// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The security context a workflow run is recorded under (AEGIS ADR-169 D2
//! and its Update of 2026-12-19 on the run's context).
//!
//! A run's context is its starter's, never a caller's choice:
//!
//! - a person (a consumer, an operator, a tenant's user) starts it under
//!   their own context;
//! - a run with no person (a webhook's service account, an attested
//!   workload such as Carbon's pipeline issuer, a schedule) takes its
//!   tenant's own tier context: a person's own tenant its person's tier, a
//!   team's or a realm's its subscription's tier, the system tenant the
//!   system operator's.
//!
//! A tenant with no tier of its own (the consumer pool) has no context, and
//! a run on it with no person is refused, naming the tenant. The start
//! request's `security_context_name` is the SEAL context of the run's child
//! agents and is never read here.

use std::sync::Arc;

use async_trait::async_trait;

use crate::application::person_tier::PersonTiers;
use crate::application::tenant_quota::quota_tier;
use crate::domain::iam::{IdentityKind, UserIdentity, ZaruTier};
use crate::domain::tenancy::TenantTier;
use crate::domain::tenant::TenantId;
use crate::infrastructure::repositories::BillingRepository;

/// The system operator's context: a system run's, and an operator's.
pub const SYSTEM_OPERATOR_CONTEXT: &str = "aegis-system-operator";

/// The source of a tenant's own tier context.
#[async_trait]
pub trait TenantRunContexts: Send + Sync {
    /// The context a run of `tenant_id` that no person started runs under,
    /// or why the tenant has none.
    async fn tenant_context(&self, tenant_id: &TenantId) -> Result<String, String>;
}

/// The tier context a tenant tier is held to.
pub fn context_of_tenant_tier(tier: &TenantTier) -> &'static str {
    match tier {
        TenantTier::System => SYSTEM_OPERATOR_CONTEXT,
        TenantTier::Free => ZaruTier::Free.to_security_context_name(),
        TenantTier::Pro => ZaruTier::Pro.to_security_context_name(),
        TenantTier::Business => ZaruTier::Business.to_security_context_name(),
        TenantTier::Enterprise => ZaruTier::Enterprise.to_security_context_name(),
    }
}

/// The database's answer: the tier every quota reads
/// ([`quota_tier`]), the consumer pool excepted.
pub struct TierTenantRunContexts {
    person_tiers: Arc<dyn PersonTiers>,
    billing: Arc<dyn BillingRepository>,
}

impl TierTenantRunContexts {
    pub fn new(person_tiers: Arc<dyn PersonTiers>, billing: Arc<dyn BillingRepository>) -> Self {
        Self {
            person_tiers,
            billing,
        }
    }
}

#[async_trait]
impl TenantRunContexts for TierTenantRunContexts {
    async fn tenant_context(&self, tenant_id: &TenantId) -> Result<String, String> {
        if tenant_id.is_consumer() {
            return Err(format!(
                "tenant {} is the consumer pool, which has no tier of its own",
                tenant_id.as_str()
            ));
        }
        let tier = quota_tier(self.person_tiers.as_ref(), self.billing.as_ref(), tenant_id)
            .await
            .map_err(|e| {
                format!(
                    "tenant {}'s tier could not be read: {e}",
                    tenant_id.as_str()
                )
            })?;
        Ok(context_of_tenant_tier(&tier).to_string())
    }
}

/// The person `identity` names, when a person started the run: a run a
/// service account or a workload starts has none.
pub fn starting_person(identity: Option<&UserIdentity>) -> Option<&UserIdentity> {
    identity.filter(|identity| {
        matches!(
            identity.identity_kind,
            IdentityKind::ConsumerUser { .. }
                | IdentityKind::Operator { .. }
                | IdentityKind::TenantUser { .. }
        )
    })
}

/// The context a run of `tenant_id` started by `identity` is recorded
/// under. `tenants` is `None` where no tenant tiers are wired; a run that
/// needs them is then refused.
pub async fn run_context(
    tenant_id: &TenantId,
    identity: Option<&UserIdentity>,
    tenants: Option<&dyn TenantRunContexts>,
) -> Result<String, String> {
    if let Some(person) = starting_person(identity) {
        return Ok(person.to_security_context_name());
    }
    if tenant_id.is_system() {
        return Ok(SYSTEM_OPERATOR_CONTEXT.to_string());
    }
    match tenants {
        Some(tenants) => tenants.tenant_context(tenant_id).await,
        None => Err(format!(
            "no person started it and tenant {}'s tier cannot be read on this node",
            tenant_id.as_str()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tiers(Result<String, String>);

    #[async_trait]
    impl TenantRunContexts for Tiers {
        async fn tenant_context(&self, _: &TenantId) -> Result<String, String> {
            self.0.clone()
        }
    }

    fn identity(kind: IdentityKind) -> UserIdentity {
        UserIdentity {
            sub: "someone".to_string(),
            realm_slug: "zaru-consumer".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: kind,
        }
    }

    fn team() -> TenantId {
        TenantId::new("t-team".to_string()).unwrap()
    }

    #[tokio::test]
    async fn a_person_starts_a_run_under_their_own_context() {
        let person = identity(IdentityKind::ConsumerUser {
            zaru_tier: ZaruTier::Pro,
            tenant_id: team(),
        });
        let tenants = Tiers(Ok("zaru-business".to_string()));
        assert_eq!(
            run_context(&team(), Some(&person), Some(&tenants)).await,
            Ok("zaru-pro".to_string())
        );
    }

    #[tokio::test]
    async fn a_run_no_person_started_takes_its_tenants_tier_context() {
        let tenants = Tiers(Ok("zaru-business".to_string()));
        let service = UserIdentity::internal_service("webhook");
        assert_eq!(
            run_context(&team(), Some(&service), Some(&tenants)).await,
            Ok("zaru-business".to_string())
        );
        assert_eq!(
            run_context(&team(), None, Some(&tenants)).await,
            Ok("zaru-business".to_string())
        );
    }

    #[tokio::test]
    async fn a_system_run_with_no_person_is_the_system_operators() {
        assert_eq!(
            run_context(&TenantId::system(), None, None).await,
            Ok(SYSTEM_OPERATOR_CONTEXT.to_string())
        );
    }

    #[tokio::test]
    async fn a_run_whose_tenant_has_no_tier_is_refused_naming_the_tenant() {
        let tenants = Tiers(Err("tenant t-team has no tier".to_string()));
        let refused = run_context(&team(), None, Some(&tenants))
            .await
            .unwrap_err();
        assert!(refused.contains("t-team"), "{refused}");
        let unwired = run_context(&team(), None, None).await.unwrap_err();
        assert!(unwired.contains("t-team"), "{unwired}");
    }

    #[test]
    fn every_tenant_tier_has_its_context() {
        assert_eq!(
            context_of_tenant_tier(&TenantTier::System),
            "aegis-system-operator"
        );
        assert_eq!(
            context_of_tenant_tier(&TenantTier::Business),
            "zaru-business"
        );
        assert_eq!(context_of_tenant_tier(&TenantTier::Free), "zaru-free");
    }
}

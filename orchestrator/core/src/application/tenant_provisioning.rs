// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Tenant Provisioning Application Service (ADR-097, Phases 3 & 6)
//!
//! Provisions per-user tenants for consumer users. Called at each login by
//! `POST /v1/consumer/ensure-provisioned`; nothing else is told of a
//! registration.
//!
//! ## Idempotency
//!
//! If a tenant already exists for the given user `sub`, the service returns
//! the existing tenant without side effects.
//!
//! ## zaru_tier ownership
//!
//! This service writes the `tenant_id` Keycloak user attribute (it is the
//! orchestrator's responsibility to stamp the tenant binding). The
//! `zaru_tier` attribute is owned by
//! [`crate::application::effective_tier_service::EffectiveTierService`]
//! — which is the single writer for that attribute across the platform. This
//! service delegates the `zaru_tier` write by calling `recompute_for_user`
//! at the end of provisioning.

use std::sync::Arc;

use chrono::Utc;

use crate::application::effective_tier_service::EffectiveTierService;
use crate::domain::events::TenantEvent;
use crate::domain::iam::ZaruTier;
use crate::domain::repository::{RepositoryError, TenantRepository};
use crate::domain::shared_kernel::TenantId;
use crate::domain::tenancy::{Tenant, TenantStatus, TenantTier};
use crate::infrastructure::event_bus::EventBus;
use crate::infrastructure::iam::keycloak_admin_client::{KeycloakAdminClient, KeycloakAdminError};

#[derive(Debug, thiserror::Error)]
pub enum ProvisioningError {
    #[error("invalid user sub for tenant slug: {0}")]
    InvalidSub(String),
    #[error("repository error: {0}")]
    Repository(#[from] RepositoryError),
    #[error("keycloak admin error: {0}")]
    Keycloak(#[from] KeycloakAdminError),
    /// Keycloak has not yet materialised the user we're trying to
    /// provision a tenant for.
    /// Callers should retry on the next login rather than surface as a
    /// hard 500 — the user record will appear shortly.
    #[error("keycloak user not ready yet (retry on next login): {0}")]
    KeycloakUserNotReady(String),
    /// The person's own tenant is deleted: their account is closed, and no
    /// second tenant is made for them.
    #[error("the account is closed")]
    AccountClosed,
}

/// The tenant `slug` if there is one. [`ProvisioningError::AccountClosed`]
/// when it is deleted: its row still holds the slug.
async fn held_tenant(
    tenants: &dyn TenantRepository,
    slug: &TenantId,
) -> Result<Option<Tenant>, ProvisioningError> {
    let held = tenants.find_by_slug(slug).await?;
    if let Some(tenant) = held.filter(|tenant| tenant.status != TenantStatus::Deleted) {
        return Ok(Some(tenant));
    }
    match tenants.status_of(slug).await? {
        Some(TenantStatus::Deleted) => Err(ProvisioningError::AccountClosed),
        _ => Ok(None),
    }
}

pub struct TenantProvisioningService {
    tenant_repo: Arc<dyn TenantRepository>,
    keycloak_admin: Arc<KeycloakAdminClient>,
    event_bus: Arc<EventBus>,
    effective_tier_service: Option<Arc<dyn EffectiveTierService>>,
}

impl TenantProvisioningService {
    pub fn new(
        tenant_repo: Arc<dyn TenantRepository>,
        keycloak_admin: Arc<KeycloakAdminClient>,
        event_bus: Arc<EventBus>,
        effective_tier_service: Option<Arc<dyn EffectiveTierService>>,
    ) -> Self {
        Self {
            tenant_repo,
            keycloak_admin,
            event_bus,
            effective_tier_service,
        }
    }

    /// Provision a per-user tenant for a consumer user at signup (ADR-097).
    ///
    /// Idempotent by construction. The DB row and the Keycloak attributes are
    /// two separate side-effects — a previous partial run may have inserted
    /// one but not the other. Every call reconciles BOTH: insert the tenants
    /// row if missing, and write the Keycloak `tenant_id` attribute if it
    /// doesn't match. The `zaru_tier` attribute is owned exclusively by
    /// [`EffectiveTierService`] — we delegate the write to it so billing
    /// state (the single source of truth) drives the Keycloak claim.
    ///
    /// Any caller that sees `Ok(_)` can assume the tenants row is present
    /// and the Keycloak `tenant_id` attribute matches the resolved tenant.
    /// The `zaru_tier` attribute will also be in sync if the EffectiveTierService
    /// is wired — if the best-effort recompute call fails it is logged and
    /// provisioning still succeeds.
    pub async fn provision_user_tenant(
        &self,
        user_sub: &str,
        zaru_tier: &ZaruTier,
    ) -> Result<Tenant, ProvisioningError> {
        let tenant_id = TenantId::for_consumer_user(user_sub)
            .map_err(|e| ProvisioningError::InvalidSub(e.to_string()))?;
        let slug = tenant_id.as_str().to_string();
        let keycloak_realm = "zaru-consumer".to_string();

        // Fetch the Keycloak user first: we must fail fast with a retryable
        // error if the user record hasn't materialised yet. The write below
        // reads the user again under the per-user write lock.
        let kc_user = match self
            .keycloak_admin
            .get_user("zaru-consumer", user_sub)
            .await?
        {
            Some(u) => u,
            None => {
                tracing::info!(
                    user_sub,
                    "Keycloak user not ready yet for tenant provisioning — retry on next login"
                );
                return Err(ProvisioningError::KeycloakUserNotReady(
                    user_sub.to_string(),
                ));
            }
        };

        // Resolve the tenant: keep the existing row if present, insert otherwise.
        // Either way we drop through to the Keycloak attribute reconciliation
        // below so previously-partial provisioning state self-heals.
        let tenant = match held_tenant(self.tenant_repo.as_ref(), &tenant_id).await? {
            Some(existing) => existing,
            None => {
                let tier = Self::map_zaru_tier(zaru_tier);
                let openbao_namespace = format!("tenant-{}/", slug);
                let tenant = Tenant::new(
                    tenant_id.clone(),
                    format!("User {}", &user_sub[..8.min(user_sub.len())]),
                    keycloak_realm.clone(),
                    openbao_namespace,
                );
                self.tenant_repo.insert(&tenant).await?;
                self.event_bus
                    .publish_tenant_event(TenantEvent::UserTenantProvisioned {
                        tenant_slug: slug.clone(),
                        user_sub: user_sub.to_string(),
                        tier: tier.as_keycloak_str().to_string(),
                        keycloak_realm: keycloak_realm.clone(),
                        provisioned_at: Utc::now(),
                    });
                tenant
            }
        };

        // Reconcile Keycloak `tenant_id` attribute against the resolved tenant.
        // If the attribute already matches, skip the PUT (cheap early return).
        // Otherwise write it now — this self-heals any prior partial-provisioning
        // state where the DB row was inserted but Keycloak writes silently failed.
        let tenant_id_attr = kc_user
            .attributes
            .as_ref()
            .and_then(|a| a.get("tenant_id"))
            .and_then(|v| v.first())
            .map(|s| s.as_str());
        if tenant_id_attr != Some(slug.as_str()) {
            self.keycloak_admin
                .set_user_attribute("zaru-consumer", &kc_user.id, "tenant_id", &slug)
                .await?;
        }

        // Delegate the `zaru_tier` attribute write to EffectiveTierService —
        // which is the single source of truth writer that reads from
        // tenant_subscriptions.tier. A failure here is non-fatal: the tenant
        // has been provisioned, and the next login or periodic
        // reconciliation will converge the claim.
        if let Some(svc) = &self.effective_tier_service {
            if let Err(e) = svc.recompute_for_user(user_sub).await {
                tracing::warn!(
                    error = %e,
                    user_sub,
                    "EffectiveTierService::recompute_for_user failed during tenant provisioning; zaru_tier claim may be stale until next recompute"
                );
            }
        } else {
            tracing::debug!(
                user_sub,
                "EffectiveTierService not wired — skipping zaru_tier recompute during provisioning"
            );
        }

        Ok(tenant)
    }

    fn map_zaru_tier(zaru_tier: &ZaruTier) -> TenantTier {
        match zaru_tier {
            ZaruTier::Free => TenantTier::Free,
            ZaruTier::Pro => TenantTier::Pro,
            ZaruTier::Business => TenantTier::Business,
            ZaruTier::Enterprise => TenantTier::Enterprise,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::tenant_quota::test_support::{mk_tenant, FakeTenantRepo};

    /// A person whose account is closed gets no second tenant at their next
    /// sign-in: the first one is there, and can be kept or is erased.
    #[tokio::test]
    async fn a_deleted_tenant_is_neither_answered_nor_made_again() {
        let own = TenantId::for_consumer_user("0b1e2c3d-0000-4000-8000-000000000001").unwrap();
        for (status, found) in [(TenantStatus::Active, true), (TenantStatus::Deleted, false)] {
            let mut tenant = mk_tenant(&own);
            tenant.status = status;
            let held = held_tenant(&FakeTenantRepo::with_tenant(tenant), &own).await;
            match held {
                Ok(Some(tenant)) => assert!(found && tenant.slug == own),
                Err(ProvisioningError::AccountClosed) => assert!(!found),
                other => panic!("{other:?}"),
            }
        }
        let other = TenantId::for_consumer_user("0b1e2c3d-0000-4000-8000-000000000002").unwrap();
        let held = held_tenant(&FakeTenantRepo::with_tenant(mk_tenant(&own)), &other).await;
        assert!(matches!(held, Ok(None)), "{held:?}");
    }

    /// Pure construction test — the `KeycloakUserNotReady` variant is part
    /// of the public error surface and its `Display` impl must clearly
    /// communicate the retryable nature of the failure to its caller
    /// (`POST /v1/consumer/ensure-provisioned`, answered 503).
    #[test]
    fn keycloak_user_not_ready_variant_surfaces_retryable_message() {
        let err = ProvisioningError::KeycloakUserNotReady("abcd-1234".to_string());
        let msg = format!("{err}");
        assert!(
            msg.contains("retry"),
            "error must indicate retryability, got: {msg}"
        );
        assert!(msg.contains("abcd-1234"));
    }
}

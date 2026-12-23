// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Stripe-backed Billing Service (ADR-111)
//!
//! Production implementation of
//! [`BillingService`]
//! wired to the `async-stripe` client and the `BillingRepository`. Lives in
//! the CLI crate to keep the Stripe SDK dependency confined to the binary.

use std::sync::Arc;

use aegis_orchestrator_core::application::billing_service::{BillingService, BillingServiceError};
use aegis_orchestrator_core::domain::billing::{SubscriptionStatus, TenantSubscription};
use aegis_orchestrator_core::domain::node_config::{resolve_env_value, BillingConfig};
use aegis_orchestrator_core::domain::team::TeamId;
use aegis_orchestrator_core::domain::tenancy::TenantTier;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::repositories::BillingRepository;
use async_trait::async_trait;
use chrono::Utc;
use stripe_billing::subscription::{CancelSubscription, RetrieveSubscription, UpdateSubscription};
use stripe_core::customer::CreateCustomer;
use tracing::{info, warn};

use crate::daemon::handlers::billing_time_limit::STRIPE_TIME_LIMIT;

use crate::daemon::handlers::billing::{
    find_seat_price_id, plan_lines_from_typed, seat_update_for_members, PlanLine,
};

/// Stripe-backed implementation of
/// [`BillingService`]
/// (ADR-111).
pub struct StripeBillingService {
    config: BillingConfig,
    subscription_repo: Arc<dyn BillingRepository>,
}

impl StripeBillingService {
    pub fn new(config: BillingConfig, subscription_repo: Arc<dyn BillingRepository>) -> Self {
        Self {
            config,
            subscription_repo,
        }
    }

    fn stripe_client(&self) -> Result<stripe::Client, BillingServiceError> {
        let key = resolve_env_value(self.config.stripe_secret_key.expose())
            .map_err(|_| BillingServiceError::NotConfigured)?;
        if key.is_empty() {
            return Err(BillingServiceError::NotConfigured);
        }
        Ok(stripe::Client::new(key))
    }

    /// Bill the members a team has beyond its plan's included seats, on the
    /// subscription's seat line (DEC-111 clause 4).
    async fn bill_seats(
        &self,
        stripe_sub_id: &str,
        members: u32,
    ) -> Result<(), BillingServiceError> {
        let stripe_client = self.stripe_client()?;
        let parsed_sub_id: stripe_billing::SubscriptionId = stripe_sub_id
            .parse()
            .expect("SubscriptionId parse is infallible");
        let remote = RetrieveSubscription::new(parsed_sub_id.clone())
            .send(&stripe_client)
            .await
            .map_err(|e| BillingServiceError::Stripe(e.to_string()))?;
        let lines: Vec<(String, PlanLine)> = remote
            .items
            .data
            .iter()
            .map(|item| item.id.to_string())
            .zip(plan_lines_from_typed(&remote))
            .collect();

        let seat_price = match plan_to_price(&lines) {
            Some((tier, interval)) => find_seat_price_id(&stripe_client, tier, interval).await,
            None => None,
        };
        let items = seat_update_for_members(&lines, members, seat_price.as_deref())
            .map_err(|reason| BillingServiceError::Stripe(reason.to_string()))?
            .into_items();
        if items.is_empty() {
            return Ok(());
        }
        UpdateSubscription::new(parsed_sub_id)
            .items(items)
            .send(&stripe_client)
            .await
            .map_err(|e| BillingServiceError::Stripe(e.to_string()))?;
        Ok(())
    }
}

/// The base plan's tier and interval when a seat price may be needed: the
/// subscription has no seat line yet.
fn plan_to_price(lines: &[(String, PlanLine)]) -> Option<(&str, &str)> {
    let of_kind = |kind: &str| {
        lines
            .iter()
            .map(|(_, line)| line)
            .find(|line| line.kind.as_deref() == Some(kind))
    };
    if of_kind("seat").is_some() {
        return None;
    }
    let base = of_kind("base")?;
    Some((base.tier.as_deref()?, base.interval.as_deref()?))
}

#[async_trait]
impl BillingService for StripeBillingService {
    async fn sync_seats(
        &self,
        _team_id: TeamId,
        tenant_id: &TenantId,
        active_member_count: u32,
    ) -> Result<u32, BillingServiceError> {
        let mut sub = self
            .subscription_repo
            .get_subscription(tenant_id)
            .await
            .map_err(|e| BillingServiceError::Repository(e.to_string()))?
            .ok_or_else(|| BillingServiceError::NoSubscription(tenant_id.as_str().to_string()))?;

        let previous_count = sub.seat_count;

        // A team that has not paid at Stripe, or no longer does, has no
        // seats to bill.
        let billed = sub
            .stripe_subscription_id
            .as_deref()
            .filter(|_| sub.status != SubscriptionStatus::Canceled);
        if let Some(stripe_sub_id) = billed {
            self.bill_seats(stripe_sub_id, active_member_count).await?;
        }

        sub.seat_count = active_member_count;
        sub.updated_at = Utc::now();
        self.subscription_repo
            .upsert_subscription(&sub)
            .await
            .map_err(|e| BillingServiceError::Repository(e.to_string()))?;

        info!(
            tenant_id = %tenant_id,
            previous_count,
            new_count = active_member_count,
            "Team seat count synchronized"
        );

        Ok(previous_count)
    }

    async fn provision_team_customer(
        &self,
        team_id: TeamId,
        owner_email: String,
        tenant_id: &TenantId,
        tier: TenantTier,
    ) -> Result<String, BillingServiceError> {
        let stripe_client = self.stripe_client()?;

        let metadata: std::collections::HashMap<String, String> = [
            ("tenant_id".to_string(), tenant_id.as_str().to_string()),
            ("team_id".to_string(), team_id.to_string()),
            ("tenant_kind".to_string(), "team".to_string()),
        ]
        .into_iter()
        .collect();

        let request = CreateCustomer::new().email(owner_email).metadata(metadata);
        let customer = tokio::time::timeout(STRIPE_TIME_LIMIT, request.send(&stripe_client))
            .await
            .map_err(|_| BillingServiceError::Stripe("no answer in time".to_string()))?
            .map_err(|e| BillingServiceError::Stripe(e.to_string()))?;
        let customer_id = customer.id.to_string();

        let now = Utc::now();
        let sub = TenantSubscription {
            tenant_id: tenant_id.clone(),
            stripe_customer_id: customer_id.clone(),
            stripe_subscription_id: None,
            tier,
            status: SubscriptionStatus::None,
            current_period_end: None,
            cancel_at_period_end: false,
            created_at: now,
            updated_at: now,
            seat_count: 1,
            user_sub: None,
        };
        self.subscription_repo
            .upsert_subscription(&sub)
            .await
            .map_err(|e| BillingServiceError::Repository(e.to_string()))?;

        info!(
            tenant_id = %tenant_id,
            team_id = %team_id,
            stripe_customer_id = %customer_id,
            "Provisioned team Stripe customer"
        );

        Ok(customer_id)
    }

    async fn cancel_team_subscription(
        &self,
        tenant_id: &TenantId,
    ) -> Result<(), BillingServiceError> {
        let stripe_client = self.stripe_client()?;

        let mut sub = match self
            .subscription_repo
            .get_subscription(tenant_id)
            .await
            .map_err(|e| BillingServiceError::Repository(e.to_string()))?
        {
            Some(s) => s,
            None => return Ok(()),
        };

        if let Some(stripe_sub_id) = sub.stripe_subscription_id.clone() {
            let parsed: stripe_billing::SubscriptionId = stripe_sub_id
                .parse()
                .expect("SubscriptionId parse is infallible");
            if let Err(e) = CancelSubscription::new(parsed).send(&stripe_client).await {
                warn!(error = %e, "Failed to cancel Stripe subscription");
                return Err(BillingServiceError::Stripe(e.to_string()));
            }
        }

        sub.status = SubscriptionStatus::Canceled;
        sub.updated_at = Utc::now();
        self.subscription_repo
            .upsert_subscription(&sub)
            .await
            .map_err(|e| BillingServiceError::Repository(e.to_string()))?;
        Ok(())
    }
}

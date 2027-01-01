// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Stripe-backed Billing Service (ADR-111)
//!
//! Production implementation of
//! [`BillingService`]
//! wired to the `async-stripe` client and the `BillingRepository`. Lives in
//! the CLI crate to keep the Stripe SDK dependency confined to the binary.

use std::sync::Arc;

use aegis_orchestrator_core::application::billing_service::{
    teams_their_owner_pays_for, BillingService, BillingServiceError,
};
use aegis_orchestrator_core::domain::billing::{SubscriptionStatus, TenantSubscription};
use aegis_orchestrator_core::domain::node_config::{resolve_env_value, BillingConfig};
use aegis_orchestrator_core::domain::team::TeamId;
use aegis_orchestrator_core::domain::tenancy::TenantTier;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::repositories::BillingRepository;
use async_trait::async_trait;
use chrono::Utc;
use stripe::{IdempotencyKey, RequestStrategy, StripeRequest};
use stripe_billing::subscription::{
    CancelSubscription, RetrieveSubscription, UpdateSubscription,
    UpdateSubscriptionProrationBehavior,
};
use stripe_core::customer::CreateCustomer;
use tracing::info;
use uuid::Uuid;

use crate::daemon::handlers::billing_time_limit::STRIPE_TIME_LIMIT;

use crate::daemon::handlers::billing::{
    find_seat_price_id, plan_lines_from_typed, seat_update_for_teams, seat_update_to_lower,
    PlanLine, SeatUpdate,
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

    /// The stored subscription of `tenant_id` with its id at Stripe, while it
    /// runs there. Stripe is not needed to know that there is none.
    async fn running(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Option<(TenantSubscription, String)>, BillingServiceError> {
        let sub = self
            .subscription_repo
            .get_subscription(tenant_id)
            .await
            .map_err(|e| BillingServiceError::Repository(e.to_string()))?;
        Ok(sub
            .filter(|sub| sub.status != SubscriptionStatus::Canceled)
            .and_then(|sub| {
                let id = sub.stripe_subscription_id.clone()?;
                Some((sub, id))
            }))
    }
}

/// The subscription as Stripe has it now, and its lines with their ids.
async fn read_lines(
    stripe_client: &stripe::Client,
    id: &stripe_billing::SubscriptionId,
) -> Result<(stripe_billing::SubscriptionStatus, Vec<(String, PlanLine)>), BillingServiceError> {
    let remote = RetrieveSubscription::new(id.clone())
        .send(stripe_client)
        .await
        .map_err(|e| BillingServiceError::Stripe(e.to_string()))?;
    let lines = remote
        .items
        .data
        .iter()
        .map(|item| item.id.to_string())
        .zip(plan_lines_from_typed(&remote))
        .collect();
    Ok((remote.status, lines))
}

/// Lower the extra seats of a subscription to `needed`, with the unused days
/// credited on its next invoice (DEC-111 clause 1). The line is read first,
/// so doing this twice changes it once.
async fn lower_seat_line(
    stripe_client: &stripe::Client,
    stripe_sub_id: &str,
    needed: u32,
) -> Result<(), BillingServiceError> {
    let id: stripe_billing::SubscriptionId = stripe_sub_id
        .parse()
        .expect("SubscriptionId parse is infallible");
    let (status, lines) = read_lines(stripe_client, &id).await?;
    if matches!(status, stripe_billing::SubscriptionStatus::Canceled) {
        return Ok(());
    }
    let items = seat_update_to_lower(&lines, needed).into_items();
    if items.is_empty() {
        return Ok(());
    }
    UpdateSubscription::new(id)
        .items(items)
        .proration_behavior(UpdateSubscriptionProrationBehavior::CreateProrations)
        .send(stripe_client)
        .await
        .map_err(|e| BillingServiceError::Stripe(e.to_string()))?;
    Ok(())
}

/// Cancel a subscription now, unless Stripe says it is canceled already.
/// Neither a credit nor a last invoice is asked for, and Stripe makes none by
/// itself: the time paid for is not refunded (DEC-111 clause 1).
async fn cancel_at_once(
    stripe_client: &stripe::Client,
    stripe_sub_id: &str,
) -> Result<(), BillingServiceError> {
    let id: stripe_billing::SubscriptionId = stripe_sub_id
        .parse()
        .expect("SubscriptionId parse is infallible");
    let (status, _) = read_lines(stripe_client, &id).await?;
    if matches!(status, stripe_billing::SubscriptionStatus::Canceled) {
        return Ok(());
    }
    CancelSubscription::new(id)
        .send(stripe_client)
        .await
        .map_err(|e| BillingServiceError::Stripe(e.to_string()))?;
    Ok(())
}

/// Bill the members a team has beyond its plan's included seats, on the
/// subscription's seat line (DEC-111 clause 4). The line is read first and
/// its quantity set, never raised, so doing this twice bills once. Adding
/// the line is the one step that could be done twice, when Stripe did it
/// and its answer was lost: it carries a key of the bill `owed`, for which
/// Stripe repeats its answer.
async fn set_seat_line(
    stripe_client: &stripe::Client,
    stripe_sub_id: &str,
    members: u32,
    owed: Uuid,
) -> Result<(), BillingServiceError> {
    set_seats_of_teams(stripe_client, stripe_sub_id, &[members], owed).await
}

/// As [`set_seat_line`], for a subscription that pays for several teams:
/// `teams` holds the members of each.
async fn set_seats_of_teams(
    stripe_client: &stripe::Client,
    stripe_sub_id: &str,
    teams: &[u32],
    owed: Uuid,
) -> Result<(), BillingServiceError> {
    let parsed_sub_id: stripe_billing::SubscriptionId = stripe_sub_id
        .parse()
        .expect("SubscriptionId parse is infallible");
    let (_, lines) = read_lines(stripe_client, &parsed_sub_id).await?;

    let seat_price = match plan_to_price(&lines) {
        Some((tier, interval)) => find_seat_price_id(stripe_client, tier, interval).await,
        None => None,
    };
    let update = seat_update_for_teams(&lines, teams, seat_price.as_deref())
        .map_err(|reason| BillingServiceError::Stripe(reason.to_string()))?;
    let adds_a_line = matches!(update, SeatUpdate::Add { .. });
    let items = update.into_items();
    if items.is_empty() {
        return Ok(());
    }
    let request = UpdateSubscription::new(parsed_sub_id).items(items);
    let sent = if adds_a_line {
        let members: Vec<String> = teams.iter().map(u32::to_string).collect();
        let key = IdempotencyKey::new(format!("seat-bill-{owed}-{}", members.join("+")))
            .map_err(|e| BillingServiceError::Stripe(e.to_string()))?;
        request
            .customize()
            .request_strategy(RequestStrategy::Idempotent(key))
            .send(stripe_client)
            .await
    } else {
        request.send(stripe_client).await
    };
    sent.map_err(|e| BillingServiceError::Stripe(e.to_string()))?;
    Ok(())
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
    async fn bill_seats(
        &self,
        tenant_id: &TenantId,
        members: u32,
        owed: Uuid,
    ) -> Result<(), BillingServiceError> {
        // A team that has not paid at Stripe, or no longer does, has no
        // seats to bill.
        let Some((_, stripe_sub_id)) = self.running(tenant_id).await? else {
            return Ok(());
        };
        set_seat_line(&self.stripe_client()?, &stripe_sub_id, members, owed).await?;
        info!(tenant_id = %tenant_id, members, "Team seats billed");
        Ok(())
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
        let Some((mut sub, stripe_sub_id)) = self.running(tenant_id).await? else {
            return Ok(());
        };
        cancel_at_once(&self.stripe_client()?, &stripe_sub_id).await?;

        sub.status = SubscriptionStatus::Canceled;
        sub.updated_at = Utc::now();
        self.subscription_repo
            .upsert_subscription(&sub)
            .await
            .map_err(|e| BillingServiceError::Repository(e.to_string()))?;
        info!(tenant_id = %tenant_id, "The subscription of a deleted or handed-over team is cancelled");
        Ok(())
    }

    async fn lower_owner_seats(
        &self,
        owner: &TenantId,
        needed: u32,
    ) -> Result<(), BillingServiceError> {
        let Some((_, stripe_sub_id)) = self.running(owner).await? else {
            return Ok(());
        };
        lower_seat_line(&self.stripe_client()?, &stripe_sub_id, needed).await?;
        info!(tenant_id = %owner, needed, "An owner's seats follow a team they no longer have");
        Ok(())
    }

    async fn bill_owner_seats(
        &self,
        owner: &TenantId,
        teams: &[(TenantId, u32)],
        owed: Uuid,
    ) -> Result<(), BillingServiceError> {
        let Some((_, stripe_sub_id)) = self.running(owner).await? else {
            return Ok(());
        };
        let theirs = teams_their_owner_pays_for(self.subscription_repo.as_ref(), teams)
            .await
            .map_err(|e| BillingServiceError::Repository(e.to_string()))?;
        set_seats_of_teams(&self.stripe_client()?, &stripe_sub_id, &theirs, owed).await?;
        info!(tenant_id = %owner, teams = theirs.len(), "An owner's seats follow a team handed to them");
        Ok(())
    }
}

#[cfg(test)]
#[path = "billing_service_stripe_tests.rs"]
mod stripe_tests;

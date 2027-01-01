// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Billing Application Service (ADR-111)
//!
//! Trait boundary for Stripe-integrated billing operations used by the
//! team-tenancy workflow (see [`team_service`](super::team_service)) to keep
//! the Stripe subscription quantity aligned with the active membership count.
//!
//! ## Layering
//!
//! The trait lives in `aegis-orchestrator-core` so `team_service` can depend
//! on it without pulling the Stripe SDK into core. The concrete
//! `StripeBillingService` implementation lives in the CLI crate alongside the
//! existing handler-level Stripe integration, keeping the `async-stripe`
//! dependency confined to the binary.
//!
//! ## Scope
//!
//! This service is **additive** — the existing `cli/src/daemon/handlers/billing.rs`
//! handlers remain the consumer-facing Stripe entry point for checkout,
//! portal, and self-service seat adjustments. [`BillingService`] is the
//! internal primitive that team orchestration calls to create a team
//! Customer, persist the `TenantSubscription` row, and reprorate seats when
//! membership changes.

use async_trait::async_trait;
use uuid::Uuid;

use crate::domain::billing::SubscriptionStatus;
use crate::domain::repository::RepositoryError;
use crate::domain::team::TeamId;
use crate::domain::tenancy::TenantTier;
use crate::domain::tenant::TenantId;
use crate::infrastructure::repositories::BillingRepository;

// ============================================================================
// Errors
// ============================================================================

/// Error type returned by [`BillingService`] methods (ADR-111 §Billing Model).
#[derive(Debug, thiserror::Error)]
pub enum BillingServiceError {
    /// Stripe integration is not configured on this node. Callers should map
    /// this to HTTP 501 Not Implemented to match the existing
    /// `cli/src/daemon/handlers/billing.rs` contract.
    #[error("billing is not configured")]
    NotConfigured,
    /// Stripe SDK returned an error.
    #[error("stripe error: {0}")]
    Stripe(String),
    /// Repository-layer error.
    #[error("repository error: {0}")]
    Repository(String),
    /// Invalid Stripe customer or subscription id encountered when talking to
    /// Stripe.
    #[error("invalid stripe id: {0}")]
    InvalidStripeId(String),
}

// ============================================================================
// Service Trait
// ============================================================================

/// Application service for Stripe-backed billing operations used by
/// team-tenancy orchestration (ADR-111 §Billing Model).
#[async_trait]
pub trait BillingService: Send + Sync {
    /// Bill the members beyond the plan's included seats on the seat line of
    /// a team's Stripe subscription. A team with no running Stripe
    /// subscription is billed nothing.
    ///
    /// `owed` names the bill: asked again with the same one, Stripe adds no
    /// second seat line.
    async fn bill_seats(
        &self,
        tenant_id: &TenantId,
        members: u32,
        owed: Uuid,
    ) -> Result<(), BillingServiceError>;

    /// Create a Stripe Customer for a new team tenant and insert a fresh
    /// [`TenantSubscription`](crate::domain::billing::TenantSubscription) row
    /// with `seat_count = 1`. Returns the newly minted `stripe_customer_id`.
    ///
    /// The subscription starts in
    /// [`SubscriptionStatus::None`](crate::domain::billing::SubscriptionStatus::None)
    /// with no `stripe_subscription_id` — the owner must complete the Stripe
    /// Checkout flow to attach a paid subscription to the Customer.
    async fn provision_team_customer(
        &self,
        team_id: TeamId,
        owner_email: String,
        tenant_id: &TenantId,
        tier: TenantTier,
    ) -> Result<String, BillingServiceError>;

    /// Cancel the Stripe subscription of a deleted team's own (if any) at
    /// once, with no refund, and store it as
    /// [`SubscriptionStatus::Canceled`](crate::domain::billing::SubscriptionStatus::Canceled).
    /// Done again, or for a team with no running subscription, it does
    /// nothing.
    async fn cancel_team_subscription(
        &self,
        tenant_id: &TenantId,
    ) -> Result<(), BillingServiceError>;

    /// Lower the extra seats on the subscription of `owner`, a person's own
    /// tenant, to `needed` when it has more, with the unused days credited on
    /// the next invoice. Seats are never raised here, and an owner with no
    /// running subscription is left alone.
    async fn lower_owner_seats(
        &self,
        owner: &TenantId,
        needed: u32,
    ) -> Result<(), BillingServiceError>;

    /// Set the extra seats on the subscription of `owner`, a person's own
    /// tenant, to what all their `teams`, each with its active members, use
    /// beyond the seats each includes. Asked after a team was handed to them
    /// (DEC-111 clause 11). A team with a running subscription of its own is
    /// billed there and not here. `owed` names the bill, as in
    /// [`bill_seats`](Self::bill_seats).
    async fn bill_owner_seats(
        &self,
        owner: &TenantId,
        teams: &[(TenantId, u32)],
        owed: Uuid,
    ) -> Result<(), BillingServiceError>;
}

/// The members of each of an owner's `teams` that the owner's own
/// subscription pays the seats of: every team without a running Stripe
/// subscription of its own.
pub async fn teams_their_owner_pays_for(
    billing: &dyn BillingRepository,
    teams: &[(TenantId, u32)],
) -> Result<Vec<u32>, RepositoryError> {
    let mut theirs = Vec::with_capacity(teams.len());
    for (tenant_id, members) in teams {
        let pays_itself = billing
            .get_subscription(tenant_id)
            .await?
            .is_some_and(|sub| {
                sub.stripe_subscription_id.is_some() && sub.status != SubscriptionStatus::Canceled
            });
        if !pays_itself {
            theirs.push(*members);
        }
    }
    Ok(theirs)
}

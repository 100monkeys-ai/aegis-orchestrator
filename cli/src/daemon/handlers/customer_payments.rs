// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What an operator sees of customers' payments (aegis-architecture
//! ITEM-379): what core keeps of each subscription beside what Stripe says of
//! it now, where the two differ, and the last refused payment.
//!
//! - `GET /v1/admin/customer-payments`: every customer, those with a
//!   difference first, for any operator.
//!
//! It reads only, here and at Stripe. A customer is named by tenant and
//! Stripe id; name and address stay at Stripe.

use std::collections::HashMap;

use async_trait::async_trait;
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use chrono::{DateTime, Utc};
use serde_json::Value;
use stripe_billing::subscription::ListSubscription;
use stripe_core::charge::ListCharge;

use super::*;

#[path = "billing_comparison.rs"]
mod billing_comparison;

pub(crate) use billing_comparison::{BillingComparison, INTERVAL as COMPARISON_INTERVAL};

/// All that is asked of Stripe for one answer takes no longer than this.
const STRIPE_LIMIT: std::time::Duration = std::time::Duration::from_secs(20);
/// Stripe's pages of 100 that are read, of subscriptions and of invoices.
const PAGES: usize = 20;
/// Of how many customers the refused payment itself is looked up.
const REFUSALS_LOOKED_UP: usize = 20;

/// A subscription, as core keeps it or as Stripe has it.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub(crate) struct Side {
    subscription: Option<String>,
    plan: String,
    state: String,
    seats: u32,
    period_end: Option<DateTime<Utc>>,
    cancelled: bool,
}

/// The last refused payment of an invoice that is still open.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub(crate) struct Refusal {
    /// In the smallest unit of `currency`.
    amount_due: i64,
    currency: String,
    tries: u64,
    /// When Stripe tries again; `None` when it does not.
    next_try: Option<DateTime<Utc>>,
    /// When the payment was refused, and why, in Stripe's words; `None` when
    /// it was not looked up or not found.
    at: Option<DateTime<Utc>>,
    reason: Option<String>,
}

/// What Stripe says now.
#[derive(Debug, Clone, Default)]
pub(crate) struct AtStripe {
    /// The customer, and a subscription of theirs that has not ended.
    subscriptions: Vec<(String, Side)>,
    /// By customer.
    refusals: HashMap<String, Refusal>,
    /// There was more than is read.
    cut_short: bool,
    test_mode: bool,
}

/// One line of the answer.
#[derive(Debug, PartialEq, serde::Serialize)]
struct CustomerPayment {
    tenant_id: Option<String>,
    customer: String,
    kept: Option<Side>,
    at_stripe: Option<Side>,
    /// `not_kept`, `second_subscription`, `not_at_stripe`, or the facts that
    /// differ: `plan`, `state`, `seats`, `period_end`, `cancelled`.
    differs: Vec<&'static str>,
    refusal: Option<Refusal>,
}

/// Where the two accounts of a payment are read.
#[async_trait]
pub(crate) trait PaymentBooks: Send + Sync {
    async fn kept(&self) -> Result<Vec<TenantSubscription>, String>;
    async fn at_stripe(&self) -> Result<AtStripe, String>;
}

fn kept_side(row: &TenantSubscription) -> Side {
    Side {
        subscription: row.stripe_subscription_id.clone(),
        plan: tier_to_str(&row.tier).to_string(),
        state: row.status.as_str().to_string(),
        seats: row.seat_count,
        period_end: row.current_period_end,
        cancelled: row.cancel_at_period_end,
    }
}

/// The facts in which what is kept differs from what Stripe says of the same
/// subscription.
fn differences(kept: &Side, held: &Side) -> Vec<&'static str> {
    // Stripe has more states than core keeps: compared as core reads them.
    let state = SubscriptionStatus::from_stripe(&held.state);
    let has_seats = included_seats_for_tier(&held.plan) > 0;
    // The two clocks may be apart while an event is on its way.
    let same_end = match (kept.period_end, held.period_end) {
        (Some(kept), Some(held)) => (kept - held).num_hours() == 0,
        (kept, held) => kept == held,
    };
    [
        ("plan", kept.plan != held.plan),
        ("state", kept.state != state.as_str()),
        ("seats", has_seats && kept.seats != held.seats),
        ("period_end", !same_end),
        ("cancelled", kept.cancelled != held.cancelled),
    ]
    .into_iter()
    .filter_map(|(fact, differs)| differs.then_some(fact))
    .collect()
}

/// Every customer who has, or by one of the two accounts should have, a
/// subscription, and everyone with a refused payment. With Stripe silent,
/// what is kept is told and nothing is called a difference.
fn compared(rows: &[TenantSubscription], stripe: Option<&AtStripe>) -> Vec<CustomerPayment> {
    let refusal_of = |customer: &str| stripe.and_then(|at| at.refusals.get(customer).cloned());
    let mut held: Vec<&(String, Side)> = stripe
        .map(|at| at.subscriptions.iter().collect())
        .unwrap_or_default();
    let mut payments = Vec::new();

    for row in rows {
        let id = row.stripe_subscription_id.as_deref();
        let place = held
            .iter()
            .position(|sub| id.is_some() && sub.1.subscription.as_deref() == id);
        let at_stripe = place.map(|place| held.remove(place).1.clone());
        let kept = kept_side(row);
        let has_plan = row.tier != TenantTier::Free;
        let refusal = refusal_of(&row.stripe_customer_id);
        if at_stripe.is_none() && refusal.is_none() && !has_plan {
            continue;
        }
        let differs = match &at_stripe {
            Some(at_stripe) => differences(&kept, at_stripe),
            None if has_plan && stripe.is_some_and(|at| !at.cut_short) => vec!["not_at_stripe"],
            None => Vec::new(),
        };
        payments.push(CustomerPayment {
            tenant_id: Some(row.tenant_id.as_str().to_string()),
            customer: row.stripe_customer_id.clone(),
            kept: Some(kept),
            at_stripe,
            differs,
            refusal,
        });
    }

    // What Stripe charges for and core does not keep.
    for (customer, side) in held {
        let row = rows.iter().find(|row| row.stripe_customer_id == *customer);
        let has_another = payments
            .iter()
            .any(|payment| payment.customer == *customer && payment.at_stripe.is_some());
        payments.push(CustomerPayment {
            tenant_id: row.map(|row| row.tenant_id.as_str().to_string()),
            customer: customer.clone(),
            kept: None,
            at_stripe: Some(side.clone()),
            differs: vec![if has_another {
                "second_subscription"
            } else {
                "not_kept"
            }],
            refusal: refusal_of(customer),
        });
    }

    payments.sort_by_key(|payment| (payment.differs.is_empty(), payment.refusal.is_none()));
    payments
}

/// Core's rows, and Stripe where this node has a key for it.
struct Books {
    kept: Option<Arc<dyn BillingRepository>>,
    stripe: Option<stripe::Client>,
}

#[async_trait]
impl PaymentBooks for Books {
    async fn kept(&self) -> Result<Vec<TenantSubscription>, String> {
        let rows = self.kept.as_ref().ok_or("This node has no database")?;
        rows.all_subscriptions().await.map_err(|e| e.to_string())
    }

    async fn at_stripe(&self) -> Result<AtStripe, String> {
        let stripe = self.stripe.as_ref().ok_or("This node has no Stripe key")?;
        tokio::time::timeout(STRIPE_LIMIT, read_stripe(stripe))
            .await
            .map_err(|_| "Stripe did not answer in time".to_string())?
            .map_err(|e| e.to_string())
    }
}

fn stripe_side(sub: &stripe_billing::Subscription) -> Side {
    let (plan, seats) = plan_from_lines(&plan_lines_from_typed(sub))
        .map(|(tier, seats)| (tier_to_str(&tier), seats))
        .unwrap_or(("none", 0));
    Side {
        subscription: Some(sub.id.to_string()),
        plan: plan.to_string(),
        state: sub.status.as_str().to_string(),
        seats,
        period_end: current_sub_items_from(sub)
            .current_period_end
            .and_then(unix_to_utc),
        cancelled: sub.cancel_at_period_end || sub.cancel_at.is_some(),
    }
}

/// Every subscription that has not ended, every open invoice whose payment
/// was tried, and of the first customers among those the refused charge.
async fn read_stripe(stripe: &stripe::Client) -> Result<AtStripe, stripe::StripeError> {
    let mut found = AtStripe::default();

    let mut after: Option<String> = None;
    for page in 1.. {
        let mut request = ListSubscription::new().limit(100);
        if let Some(after) = &after {
            request = request.starting_after(after.clone());
        }
        let subs = request.send(stripe).await?;
        after = subs.data.last().map(|sub| sub.id.to_string());
        for sub in &subs.data {
            found.test_mode |= !sub.livemode;
            // `incomplete`: a first checkout that is not paid yet.
            if !matches!(sub.status.as_str(), "incomplete" | "incomplete_expired") {
                let customer = sub.customer.id().to_string();
                found.subscriptions.push((customer, stripe_side(sub)));
            }
        }
        if !subs.has_more || page == PAGES {
            found.cut_short |= subs.has_more;
            break;
        }
    }

    let mut refused: Vec<String> = Vec::new();
    let mut after: Option<String> = None;
    for page in 1.. {
        let mut request = ListInvoice::new().status(InvoiceStatus::Open).limit(100);
        if let Some(after) = &after {
            request = request.starting_after(after.clone());
        }
        let invoices = request.send(stripe).await?;
        after = invoices
            .data
            .last()
            .and_then(|invoice| invoice.id.as_ref())
            .map(|id| id.to_string());
        for invoice in &invoices.data {
            let Some(customer) = invoice.customer.as_ref().map(|c| c.id().to_string()) else {
                continue;
            };
            // Newest first: the first of a customer is the last one refused.
            if invoice.attempt_count == 0 || found.refusals.contains_key(&customer) {
                continue;
            }
            let refusal = Refusal {
                amount_due: invoice.amount_remaining,
                currency: invoice.currency.to_string(),
                tries: invoice.attempt_count,
                next_try: invoice.next_payment_attempt.and_then(unix_to_utc),
                at: None,
                reason: None,
            };
            found.refusals.insert(customer.clone(), refusal);
            refused.push(customer);
        }
        if !invoices.has_more || after.is_none() || page == PAGES {
            break;
        }
    }

    refused.truncate(REFUSALS_LOOKED_UP);
    let charges = refused.iter().map(|customer| async move {
        ListCharge::new()
            .customer(customer.clone())
            .limit(10)
            .send(stripe)
            .await
    });
    for (customer, charges) in refused.iter().zip(futures::future::join_all(charges).await) {
        let charges = match charges {
            Ok(charges) => charges.data,
            Err(e) => {
                warn!(error = %e, "a refused charge could not be read from Stripe");
                continue;
            }
        };
        let last = charges
            .into_iter()
            .find(|charge| charge.status.as_str() == "failed");
        if let (Some(charge), Some(refusal)) = (last, found.refusals.get_mut(customer)) {
            refusal.at = unix_to_utc(charge.created);
            refusal.reason = charge.failure_message.or(charge.failure_code);
        }
    }
    Ok(found)
}

/// The daemon's own store and Stripe key.
fn books_of(state: &AppState) -> Books {
    Books {
        kept: state.billing_repo.clone(),
        stripe: state
            .billing_config
            .as_ref()
            .and_then(stripe_client_from_config),
    }
}

/// The operators' route.
pub(crate) fn routes(state: &AppState) -> Router {
    customer_payments_router(Arc::new(books_of(state)))
}

/// The daily comparison, where there is a store and a Stripe key to compare.
pub(crate) fn comparison(state: &AppState) -> Option<Arc<BillingComparison>> {
    comparison_over(books_of(state))
}

fn comparison_over(books: Books) -> Option<Arc<BillingComparison>> {
    (books.kept.is_some() && books.stripe.is_some())
        .then(|| Arc::new(BillingComparison::new(Arc::new(books))))
}

fn customer_payments_router(books: Arc<dyn PaymentBooks>) -> Router {
    Router::new()
        .route("/v1/admin/customer-payments", get(list_payments))
        .with_state(books)
}

async fn list_payments(
    State(books): State<Arc<dyn PaymentBooks>>,
    identity: Option<Extension<UserIdentity>>,
) -> Response {
    let refused = |status: StatusCode, message: &str| {
        (status, Json(json!({ "error": message }))).into_response()
    };
    let Some(Extension(identity)) = identity else {
        return refused(StatusCode::UNAUTHORIZED, "Authentication required");
    };
    if !matches!(identity.identity_kind, IdentityKind::Operator { .. }) {
        return refused(StatusCode::FORBIDDEN, "operator_required");
    }
    let rows = match books.kept().await {
        Ok(rows) => rows,
        Err(e) => {
            error!(error = %e, "customers' payments could not be read");
            return refused(
                StatusCode::SERVICE_UNAVAILABLE,
                "Customers' payments could not be read",
            );
        }
    };
    let (stripe, silent) = match books.at_stripe().await {
        Ok(stripe) => (Some(stripe), None),
        Err(e) => {
            warn!(error = %e, "Stripe did not say what customers pay");
            (None, Some(e))
        }
    };
    let answer: Value = json!({
        "payments": compared(&rows, stripe.as_ref()),
        // Why nothing is compared, when Stripe did not answer.
        "stripe_error": silent,
        "cut_short": stripe.as_ref().is_some_and(|at| at.cut_short),
        "test_mode": stripe.as_ref().is_some_and(|at| at.test_mode),
    });
    Json(answer).into_response()
}

#[cfg(test)]
#[path = "customer_payments_tests.rs"]
mod tests;

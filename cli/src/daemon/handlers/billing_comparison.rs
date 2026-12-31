// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The daily comparison of what core keeps of customers' subscriptions with
//! what Stripe says of them (aegis-architecture ITEM-665): the cluster duty
//! `billing-comparison`, whose figures an alert reads.
//!
//! - A difference counts once two readings running show it: an event of
//!   Stripe's may be on its way during the first.
//! - After a reading without a difference the duty rests for a day. While
//!   there is one, or Stripe is silent, it reads every [`INTERVAL`].
//! - A reading that is not whole changes no figure. The age of the last
//!   comparison tells of that, and never a difference.
//! - The figures of a member that lost the duty stay as they were, so a
//!   reader takes those of the member with the newest comparison.
//!
//! No figure names a tenant or a customer; `GET /v1/admin/customer-payments`
//! does.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use aegis_orchestrator_core::domain::cluster_membership::DutyFence;
use tokio::sync::Mutex;
use tokio::time::Instant;

use super::*;

/// How often the duty looks whether a reading is due.
pub(crate) const INTERVAL: Duration = Duration::from_secs(3600);
/// How long it rests after a reading without a difference.
const REST: Duration = Duration::from_secs(24 * 3600);

/// Every way in which the two can differ, as [`CustomerPayment::differs`]
/// names it: each has its figure, also at 0.
const KINDS: [&str; 8] = [
    "not_kept",
    "second_subscription",
    "not_at_stripe",
    "plan",
    "state",
    "seats",
    "period_end",
    "cancelled",
];

/// When a comparison was last told, in Unix seconds; 0 before the first of
/// this process.
const COMPARED_AT: &str = "aegis_billing_comparison_last_success_timestamp_seconds";

/// The kind, the customer and the subscription.
type Difference = (&'static str, String, Option<String>);

/// What one tenure of the duty has seen.
#[derive(Default)]
struct Seen {
    tenure: Option<DutyFence>,
    /// The differences of the last whole reading.
    last: Option<BTreeSet<Difference>>,
    /// When that reading began, where it showed no difference.
    agreed_at: Option<Instant>,
}

pub(crate) struct BillingComparison {
    books: Arc<dyn PaymentBooks>,
    seen: Mutex<Seen>,
}

impl BillingComparison {
    pub(super) fn new(books: Arc<dyn PaymentBooks>) -> Self {
        // Served from the start: a comparison that never succeeds is as old
        // as can be, and not absent.
        metrics::gauge!(COMPARED_AT).set(0.0);
        Self {
            books,
            seen: Mutex::default(),
        }
    }

    /// One look of the duty, under the tenure it was granted.
    pub(crate) async fn tick(&self, tenure: DutyFence) {
        let mut seen = self.seen.lock().await;
        if seen.tenure != Some(tenure) {
            // Another member may have compared in between.
            *seen = Seen {
                tenure: Some(tenure),
                ..Seen::default()
            };
        }
        let began = Instant::now();
        if seen
            .agreed_at
            .is_some_and(|at| began.duration_since(at) < REST)
        {
            return;
        }
        let (differences, refused) = match self.read().await {
            Ok(read) => read,
            Err(e) => {
                warn!(error = %e, "customers' payments were not compared with Stripe");
                return;
            }
        };
        seen.agreed_at = differences.is_empty().then_some(began);
        let standing = match seen.last.replace(differences.clone()) {
            Some(before) => differences.intersection(&before).cloned().collect(),
            None if differences.is_empty() => differences,
            // The next reading tells whether they stand; until then what the
            // member before said holds.
            None => return,
        };
        tell(&standing, refused);
    }

    /// The differences now, and how many customers have a refused payment.
    async fn read(&self) -> Result<(BTreeSet<Difference>, usize), String> {
        let rows = self.books.kept().await?;
        let stripe = self.books.at_stripe().await?;
        if stripe.cut_short {
            return Err("Stripe has more subscriptions than are read".to_string());
        }
        let differences = compared(&rows, Some(&stripe))
            .into_iter()
            .flat_map(|payment| {
                let CustomerPayment {
                    customer,
                    kept,
                    at_stripe,
                    differs,
                    ..
                } = payment;
                let subscription = at_stripe.or(kept).and_then(|side| side.subscription);
                differs
                    .into_iter()
                    .map(move |kind| (kind, customer.clone(), subscription.clone()))
            })
            .collect();
        Ok((differences, stripe.refusals.len()))
    }
}

/// Sets the figures of a comparison.
fn tell(standing: &BTreeSet<Difference>, refused: usize) {
    let mut counts: BTreeMap<&'static str, u32> = KINDS.iter().map(|kind| (*kind, 0)).collect();
    for (kind, _, _) in standing {
        *counts.entry(*kind).or_default() += 1;
    }
    for (kind, count) in counts {
        metrics::gauge!("aegis_billing_differences", "kind" => kind).set(f64::from(count));
    }
    metrics::gauge!("aegis_billing_refused_payments_open").set(refused as f64);
    metrics::gauge!(COMPARED_AT).set(Utc::now().timestamp() as f64);
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Billing Domain Model
//!
//! Represents a tenant's Stripe subscription state. This domain entity bridges
//! Stripe's subscription lifecycle with the AEGIS tenant tier system.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::domain::tenancy::TenantTier;
use crate::domain::tenant::TenantId;

/// Persistent record linking a tenant to their Stripe subscription.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TenantSubscription {
    pub tenant_id: TenantId,
    pub stripe_customer_id: String,
    pub stripe_subscription_id: Option<String>,
    pub tier: TenantTier,
    pub status: SubscriptionStatus,
    pub current_period_end: Option<DateTime<Utc>>,
    pub cancel_at_period_end: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Number of paid seats on this subscription (ADR-111).
    ///
    /// For consumer (per-user) subscriptions this is always `1`. For
    /// [`TenantKind::Team`](crate::domain::tenancy::TenantKind::Team)
    /// subscriptions, this is the active membership count, stored with each
    /// join and removal; Stripe is billed for it afterwards
    /// (`BillingService::bill_seats`).
    #[serde(default = "default_seat_count")]
    pub seat_count: u32,
    /// Immutable Keycloak `sub` UUID that anchors consumer billing identity.
    ///
    /// For consumer (per-user) subscriptions this is `Some(sub)` — the
    /// authoritative identity axis resilient to `tenant_id` drift. For team
    /// subscriptions this is `None`; team billing remains keyed on
    /// `tenant_id`.
    #[serde(default)]
    pub user_sub: Option<String>,
}

fn default_seat_count() -> u32 {
    1
}

/// Stripe subscription lifecycle status.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionStatus {
    Active,
    PastDue,
    Canceled,
    Incomplete,
    Trialing,
    /// No Stripe subscription exists (free tier).
    None,
}

impl SubscriptionStatus {
    /// Parse from Stripe's subscription status string.
    pub fn from_stripe(s: &str) -> Self {
        match s {
            "active" => Self::Active,
            // `unpaid`: Stripe has stopped retrying; the payment is still owed.
            "past_due" | "unpaid" => Self::PastDue,
            "canceled" => Self::Canceled,
            "incomplete" | "incomplete_expired" => Self::Incomplete,
            "trialing" => Self::Trialing,
            _ => Self::None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::PastDue => "past_due",
            Self::Canceled => "canceled",
            Self::Incomplete => "incomplete",
            Self::Trialing => "trialing",
            Self::None => "none",
        }
    }

    /// `true` iff the subscription is in a state that entitles the tenant to
    /// the paid tier's benefits — i.e. `Active` or `Trialing`. Used by
    /// `EffectiveTierService` (ADR-111 Phase 3) to decide whether the personal
    /// subscription's tier should contribute to the effective-tier `max()`.
    pub fn is_active_or_trialing(&self) -> bool {
        matches!(self, Self::Active | Self::Trialing)
    }
}

/// How a subscription is paid and when it ends or renews, as Stripe last said.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubscriptionTerms {
    /// `month` or `year`; `None` until Stripe has said it.
    pub billing_interval: Option<String>,
    /// The end of the time paid for.
    pub current_period_end: Option<DateTime<Utc>>,
    /// It was cancelled, and runs until [`Self::ends_at`].
    pub cancelled: bool,
    pub ends_at: Option<DateTime<Utc>>,
}

impl SubscriptionTerms {
    /// From a subscription in the form of a Stripe event. It is cancelled at
    /// the end of its period, or at a day of its own (`cancel_at`).
    pub fn from_stripe(sub: &serde_json::Value) -> Self {
        let time = |key: &str| {
            sub.get(key)
                .and_then(|unix| unix.as_i64())
                .and_then(|unix| DateTime::from_timestamp(unix, 0))
        };
        let items = sub
            .pointer("/items/data")
            .and_then(|items| items.as_array());
        let plan = items.and_then(|items| {
            let is_base = |item: &&serde_json::Value| {
                item.pointer("/price/metadata/kind") == Some(&"base".into())
            };
            items.iter().find(is_base).or(items.first())
        });
        let interval = plan
            .and_then(|item| item.pointer("/price/recurring/interval"))
            .and_then(|interval| interval.as_str())
            .filter(|interval| matches!(*interval, "month" | "year"));
        let at_period_end = sub.get("cancel_at_period_end") == Some(&true.into());
        let (current_period_end, cancel_at) = (time("current_period_end"), time("cancel_at"));
        Self {
            billing_interval: interval.map(str::to_string),
            current_period_end,
            cancelled: at_period_end || cancel_at.is_some(),
            ends_at: cancel_at.or(current_period_end.filter(|_| at_period_end)),
        }
    }
}

impl std::fmt::Display for SubscriptionStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subscription_status_from_stripe_active() {
        assert_eq!(
            SubscriptionStatus::from_stripe("active"),
            SubscriptionStatus::Active
        );
    }

    #[test]
    fn subscription_status_from_stripe_past_due() {
        assert_eq!(
            SubscriptionStatus::from_stripe("past_due"),
            SubscriptionStatus::PastDue
        );
    }

    #[test]
    fn subscription_status_from_stripe_canceled() {
        assert_eq!(
            SubscriptionStatus::from_stripe("canceled"),
            SubscriptionStatus::Canceled
        );
    }

    #[test]
    fn subscription_status_from_stripe_trialing() {
        assert_eq!(
            SubscriptionStatus::from_stripe("trialing"),
            SubscriptionStatus::Trialing
        );
    }

    #[test]
    fn subscription_status_from_stripe_incomplete() {
        assert_eq!(
            SubscriptionStatus::from_stripe("incomplete"),
            SubscriptionStatus::Incomplete
        );
    }

    #[test]
    fn subscription_status_from_stripe_incomplete_expired() {
        assert_eq!(
            SubscriptionStatus::from_stripe("incomplete_expired"),
            SubscriptionStatus::Incomplete
        );
    }

    #[test]
    fn subscription_status_from_stripe_unknown_defaults_to_none() {
        assert_eq!(
            SubscriptionStatus::from_stripe("bogus"),
            SubscriptionStatus::None
        );
    }

    /// A failed payment Stripe has stopped retrying is still owed.
    #[test]
    fn an_unpaid_subscription_is_past_due() {
        assert_eq!(
            SubscriptionStatus::from_stripe("unpaid"),
            SubscriptionStatus::PastDue
        );
    }

    /// Each of the two ways a subscription is cancelled is read, and the
    /// interval is the plan's, wherever Stripe lists its line.
    #[test]
    fn a_subscriptions_terms_say_how_it_is_paid_and_when_it_ends() {
        let day = |unix| DateTime::from_timestamp(unix, 0);
        let line = |kind: &str, interval: &str| {
            serde_json::json!({
                "price": {"metadata": {"kind": kind}, "recurring": {"interval": interval}},
            })
        };
        let (renewal, chosen) = (1_800_000_000, 1_790_000_000);
        for (sub, interval, period_end, ends_at) in [
            (
                serde_json::json!({
                    "current_period_end": renewal,
                    "cancel_at_period_end": false,
                    "cancel_at": null,
                    "items": {"data": [line("seat", "month"), line("base", "year")]},
                }),
                Some("year"),
                day(renewal),
                None,
            ),
            (
                serde_json::json!({
                    "current_period_end": renewal,
                    "cancel_at_period_end": true,
                    "items": {"data": [line("base", "month")]},
                }),
                Some("month"),
                day(renewal),
                day(renewal),
            ),
            (
                serde_json::json!({
                    "current_period_end": renewal,
                    "cancel_at_period_end": false,
                    "cancel_at": chosen,
                    "items": {"data": [line("base", "month")]},
                }),
                Some("month"),
                day(renewal),
                day(chosen),
            ),
            (serde_json::json!({}), None, None, None),
        ] {
            let terms = SubscriptionTerms::from_stripe(&sub);
            assert_eq!(terms.billing_interval.as_deref(), interval, "{sub}");
            assert_eq!(terms.current_period_end, period_end, "{sub}");
            assert_eq!(terms.ends_at, ends_at, "{sub}");
            assert_eq!(terms.cancelled, ends_at.is_some(), "{sub}");
        }
    }

    #[test]
    fn subscription_status_roundtrip() {
        let statuses = [
            SubscriptionStatus::Active,
            SubscriptionStatus::PastDue,
            SubscriptionStatus::Canceled,
            SubscriptionStatus::Incomplete,
            SubscriptionStatus::Trialing,
            SubscriptionStatus::None,
        ];
        for status in &statuses {
            assert_eq!(SubscriptionStatus::from_stripe(status.as_str()), *status);
        }
    }

    #[test]
    fn tenant_subscription_serialization_roundtrip() {
        let sub = TenantSubscription {
            tenant_id: TenantId::consumer(),
            stripe_customer_id: "cus_test123".into(),
            stripe_subscription_id: Some("sub_test456".into()),
            tier: TenantTier::Pro,
            status: SubscriptionStatus::Active,
            current_period_end: Some(Utc::now()),
            cancel_at_period_end: false,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            seat_count: 1,
            user_sub: Some("kc-sub-abc123".to_string()),
        };
        let json = serde_json::to_string(&sub).unwrap();
        let deserialized: TenantSubscription = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.stripe_customer_id, "cus_test123");
        assert_eq!(deserialized.status, SubscriptionStatus::Active);
    }
}

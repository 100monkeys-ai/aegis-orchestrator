// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Where core and Stripe differ on what a customer pays, and who may read it
//! (aegis-architecture ITEM-379).

use super::*;

use aegis_orchestrator_core::domain::iam::AegisRole;
use aegis_orchestrator_core::domain::tenant::TenantId;

use crate::daemon::handlers::test_support::{consumer, identity_provider, operator, send, serve};

const RENEWAL: i64 = 1_800_000_000;

fn row(tenant: &str, customer: &str, sub: Option<&str>) -> TenantSubscription {
    TenantSubscription {
        tenant_id: TenantId::from_string(tenant).unwrap(),
        stripe_customer_id: customer.to_string(),
        stripe_subscription_id: sub.map(str::to_string),
        tier: TenantTier::Business,
        status: SubscriptionStatus::Active,
        current_period_end: unix_to_utc(RENEWAL),
        cancel_at_period_end: false,
        created_at: Utc::now(),
        updated_at: Utc::now(),
        seat_count: 7,
        user_sub: None,
    }
}

fn held(sub: &str) -> Side {
    Side {
        subscription: Some(sub.to_string()),
        plan: "business".to_string(),
        state: "active".to_string(),
        seats: 7,
        period_end: unix_to_utc(RENEWAL),
        cancelled: false,
    }
}

fn refusal() -> Refusal {
    Refusal {
        amount_due: 9_900,
        currency: "usd".to_string(),
        tries: 2,
        next_try: unix_to_utc(RENEWAL),
        at: unix_to_utc(RENEWAL - 86_400),
        reason: Some("Your card has insufficient funds.".to_string()),
    }
}

fn stripe(subscriptions: Vec<(&str, Side)>) -> AtStripe {
    AtStripe {
        subscriptions: subscriptions
            .into_iter()
            .map(|(customer, side)| (customer.to_string(), side))
            .collect(),
        ..AtStripe::default()
    }
}

#[test]
fn each_fact_that_differs_is_named() {
    let kept = kept_side(&row("u-12345678", "cus_1", Some("sub_1")));
    let with = |change: fn(&mut Side)| {
        let mut side = held("sub_1");
        change(&mut side);
        side
    };
    for (side, expected) in [
        (with(|_| ()), vec![]),
        (with(|side| side.plan = "pro".into()), vec!["plan"]),
        (with(|side| side.state = "past_due".into()), vec!["state"]),
        (with(|side| side.seats = 9), vec!["seats"]),
        (with(|side| side.cancelled = true), vec!["cancelled"]),
        (
            with(|side| side.period_end = unix_to_utc(RENEWAL + 60)),
            vec![],
        ),
        (
            with(|side| side.period_end = unix_to_utc(RENEWAL + 86_400)),
            vec!["period_end"],
        ),
        (with(|side| side.period_end = None), vec!["period_end"]),
    ] {
        assert_eq!(differences(&kept, &side), expected, "{side:?}");
    }
}

/// A subscription only one of the two knows is a difference of its own; so
/// is a second one Stripe charges the same customer for.
#[test]
fn a_subscription_only_one_side_has_is_found() {
    let rows = [
        row("u-11111111", "cus_same", Some("sub_same")),
        row("u-22222222", "cus_gone", Some("sub_gone")),
        TenantSubscription {
            tier: TenantTier::Free,
            status: SubscriptionStatus::None,
            ..row("u-33333333", "cus_lost", None)
        },
        TenantSubscription {
            tier: TenantTier::Free,
            status: SubscriptionStatus::Canceled,
            ..row("u-44444444", "cus_ended", Some("sub_ended"))
        },
    ];
    let at = stripe(vec![
        ("cus_same", held("sub_same")),
        ("cus_same", held("sub_more")),
        ("cus_lost", held("sub_lost")),
        ("cus_strange", held("sub_strange")),
    ]);
    let mut found: Vec<_> = compared(&rows, Some(&at))
        .into_iter()
        .map(|p| (p.customer, p.tenant_id, p.differs))
        .collect();
    found.sort();
    let tenant = |id: &str| Some(id.to_string());
    let expected: Vec<(String, Option<String>, Vec<&'static str>)> = vec![
        (
            "cus_gone".into(),
            tenant("u-22222222"),
            vec!["not_at_stripe"],
        ),
        ("cus_lost".into(), tenant("u-33333333"), vec!["not_kept"]),
        ("cus_same".into(), tenant("u-11111111"), vec![]),
        (
            "cus_same".into(),
            tenant("u-11111111"),
            vec!["second_subscription"],
        ),
        ("cus_strange".into(), None, vec!["not_kept"]),
    ];
    assert_eq!(found, expected);
}

#[test]
fn differences_come_first_then_refused_payments() {
    let rows = [
        row("u-11111111", "cus_well", Some("sub_1")),
        row("u-22222222", "cus_refused", Some("sub_2")),
        row("u-33333333", "cus_differs", Some("sub_3")),
    ];
    let mut differs = held("sub_3");
    differs.seats = 9;
    let mut at = stripe(vec![
        ("cus_well", held("sub_1")),
        ("cus_refused", held("sub_2")),
        ("cus_differs", differs),
    ]);
    at.refusals.insert("cus_refused".to_string(), refusal());
    let order: Vec<_> = compared(&rows, Some(&at))
        .into_iter()
        .map(|p| (p.customer, p.refusal.is_some()))
        .collect();
    assert_eq!(
        order,
        [
            ("cus_differs".to_string(), false),
            ("cus_refused".to_string(), true),
            ("cus_well".to_string(), false),
        ]
    );
}

/// One paying customer; Stripe answers, or does not.
struct OneCustomer(Result<(), String>);

#[async_trait]
impl PaymentBooks for OneCustomer {
    async fn kept(&self) -> Result<Vec<TenantSubscription>, String> {
        Ok(vec![row("u-12345678", "cus_1", Some("sub_1"))])
    }
    async fn at_stripe(&self) -> Result<AtStripe, String> {
        self.0.clone().map(|()| stripe(vec![]))
    }
}

async fn read(stripe: Result<(), String>, who: Option<&str>) -> (u16, Value) {
    let iam = identity_provider(&[
        ("readonly", operator(AegisRole::Readonly), ""),
        ("consumer", consumer("consumer-sub"), ""),
    ]);
    let router = customer_payments_router(Arc::new(OneCustomer(stripe)));
    let base = serve(router, Some(iam), None).await;
    let path = "/v1/admin/customer-payments";
    send(&base, &reqwest::Method::GET, path, &None, who).await
}

#[tokio::test]
async fn operators_alone_read_customers_payments() {
    let (status, body) = read(Ok(()), Some("readonly")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["payments"][0]["tenant_id"], "u-12345678");
    assert_eq!(body["payments"][0]["differs"], json!(["not_at_stripe"]));
    assert_eq!(read(Ok(()), Some("consumer")).await.0, 403);
    assert_eq!(read(Ok(()), None).await.0, 401);
}

/// Stripe's silence is said, and is no difference.
#[tokio::test]
async fn with_stripe_silent_what_is_kept_is_told() {
    let (status, body) = read(Err("no answer".to_string()), Some("readonly")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["stripe_error"], "no answer");
    assert_eq!(body["payments"][0]["kept"]["plan"], "business");
    assert_eq!(body["payments"][0]["differs"], json!([]));
}

#[test]
fn the_daemon_routes_customers_payments() {
    let src = include_str!("../router.rs");
    let src = &src[..src.find("#[cfg(test)]").unwrap()];
    assert!(src.contains("customer_payments::routes("));
}

#[path = "billing_comparison_tests.rs"]
mod compared_daily;

/// What is read from Stripe itself, at the stand-in for Stripe.
mod at_the_stand_in {
    use super::*;

    use crate::daemon::handlers::stripe_stand_in::{
        line, list, price, subscription, with, Answer, Call, StripeStandIn, PERIOD_END,
    };

    const SUBSCRIPTIONS: &str = "GET /v1/subscriptions";
    const INVOICES: &str = "GET /v1/invoices";
    const CHARGES: &str = "GET /v1/charges";

    /// A Business subscription with two seats beyond those of the plan.
    fn business(id: &str, customer: &str) -> Value {
        let lines = vec![
            line("si_base", price("base", "business", "month", 9_900), 1),
            line("si_seat", price("seat", "business", "month", 1_500), 2),
        ];
        let whose = json!({"id": id, "customer": customer});
        with(subscription(lines), whose)
    }

    /// An open invoice of `customer` with 99.00 of its 129.00 left to pay,
    /// whose payment was tried `tries` times.
    fn open_invoice(id: &str, customer: &str, tries: u64) -> Value {
        json!({
            "id": id,
            "object": "invoice",
            "amount_due": 12_900,
            "amount_overpaid": 0,
            "amount_paid": 3_000,
            "amount_remaining": 9_900,
            "amount_shipping": 0,
            "attempt_count": tries,
            "attempted": tries > 0,
            "automatic_tax": {"enabled": false},
            "collection_method": "charge_automatically",
            "created": 1_700_000_000,
            "currency": "usd",
            "customer": customer,
            "default_tax_rates": [],
            "discounts": [],
            "issuer": {"type": "self"},
            "lines": list(vec![]),
            "livemode": false,
            "next_payment_attempt": RENEWAL,
            "payment_settings": {},
            "period_end": 1_700_000_000,
            "period_start": 1_700_000_000,
            "post_payment_credit_notes_amount": 0,
            "pre_payment_credit_notes_amount": 0,
            "starting_balance": 0,
            "status": "open",
            "status_transitions": {},
            "subtotal": 12_900,
            "total": 12_900
        })
    }

    /// A charge of `cus_1`; `reason` is Stripe's word for why it failed.
    fn charge(id: &str, status: &str, created: i64, reason: Option<&str>) -> Value {
        json!({
            "id": id,
            "object": "charge",
            "amount": 9_900,
            "amount_captured": 0,
            "amount_refunded": 0,
            "billing_details": {},
            "captured": false,
            "created": created,
            "currency": "usd",
            "customer": "cus_1",
            "disputed": false,
            "failure_message": reason,
            "livemode": false,
            "metadata": {},
            "paid": status == "succeeded",
            "refunded": false,
            "status": status
        })
    }

    /// A first checkout that is not paid is no subscription yet. Of a
    /// customer's open invoices the newest counts, and of their charges the
    /// last that failed; an invoice nobody tried to collect is no refusal.
    #[tokio::test]
    async fn subscriptions_and_refused_payments_are_read_as_stripe_has_them() {
        let stand_in = StripeStandIn::start().await;
        let unpaid = with(
            business("sub_unpaid", "cus_new"),
            json!({"status": "incomplete"}),
        );
        let subscriptions = list(vec![business("sub_1", "cus_1"), unpaid]);
        let invoices = list(vec![
            open_invoice("in_last", "cus_1", 2),
            open_invoice("in_older", "cus_1", 4),
            open_invoice("in_untried", "cus_2", 0),
        ]);
        let reason = "Your card has insufficient funds.";
        let charges = list(vec![
            charge("ch_paid", "succeeded", RENEWAL, None),
            charge("ch_refused", "failed", RENEWAL - 86_400, Some(reason)),
            charge("ch_before", "failed", 1_700_000_000, Some("Declined.")),
        ]);
        stand_in
            .answers(SUBSCRIPTIONS, Answer::ok(subscriptions))
            .answers(INVOICES, Answer::ok(invoices))
            .answers(CHARGES, Answer::ok(charges));

        let found = read_stripe(&stand_in.client).await.expect("an answer");

        let side = Side {
            seats: TenantTier::Business.included_seats() + 2,
            period_end: unix_to_utc(PERIOD_END),
            ..held("sub_1")
        };
        assert_eq!(found.subscriptions, [("cus_1".to_string(), side)]);
        let refused = HashMap::from([("cus_1".to_string(), refusal())]);
        assert_eq!(found.refusals, refused);
        assert!(found.test_mode);
        assert!(!found.cut_short);
        assert_eq!(
            stand_in.received(),
            [
                Call::of(SUBSCRIPTIONS, &[("limit", "100")]),
                Call::of(INVOICES, &[("limit", "100"), ("status", "open")]),
                Call::of(CHARGES, &[("customer", "cus_1"), ("limit", "10")]),
            ]
        );
    }

    /// Each further page is asked for after the last subscription of the one
    /// before, and past the pages that are read the answer says there is more.
    #[tokio::test]
    async fn the_reading_stops_at_its_bound_and_says_that_there_is_more() {
        let stand_in = StripeStandIn::start().await;
        for page in 1..=PAGES {
            let one = business(&format!("sub_{page}"), &format!("cus_{page}"));
            let more = with(list(vec![one]), json!({"has_more": true}));
            stand_in.answers(SUBSCRIPTIONS, Answer::ok(more));
        }
        stand_in.answers(INVOICES, Answer::ok(list(vec![])));

        let found = read_stripe(&stand_in.client).await.expect("an answer");

        assert!(found.cut_short);
        assert_eq!(found.subscriptions.len(), PAGES);
        let asked = stand_in.received();
        assert_eq!(asked.len(), PAGES + 1, "{asked:?}");
        let second = [("limit", "100"), ("starting_after", "sub_1")];
        assert_eq!(asked[1], Call::of(SUBSCRIPTIONS, &second));
    }

    /// The invoice's own figures stand when Stripe does not give the charge.
    #[tokio::test]
    async fn a_charge_that_cannot_be_read_leaves_day_and_reason_unknown() {
        let stand_in = StripeStandIn::start().await;
        let invoices = list(vec![open_invoice("in_last", "cus_1", 2)]);
        stand_in
            .answers(SUBSCRIPTIONS, Answer::ok(list(vec![])))
            .answers(INVOICES, Answer::ok(invoices))
            .answers(CHARGES, Answer::fault());

        let found = read_stripe(&stand_in.client).await.expect("an answer");

        let unread = Refusal {
            at: None,
            reason: None,
            ..refusal()
        };
        let refused = HashMap::from([("cus_1".to_string(), unread)]);
        assert_eq!(found.refusals, refused);
    }

    /// A fault while the subscriptions are read is Stripe's silence, not an
    /// account with no subscriptions in it.
    #[tokio::test]
    async fn a_fault_at_stripe_is_no_answer() {
        let stand_in = StripeStandIn::start().await;
        stand_in.answers(SUBSCRIPTIONS, Answer::fault());
        let books = Books {
            kept: None,
            stripe: Some(stand_in.client),
        };

        assert!(books.at_stripe().await.is_err());
    }
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What is sent to Stripe for the calls that move money, and what a person
//! is told of each answer, against the stand-in for Stripe.

use std::time::Duration;

use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use serde_json::Value;

use super::tests::webhook_self_healing::InMemoryBillingRepo;
use super::*;
use crate::daemon::handlers::stripe_stand_in::{
    checkout_session, customer, line, list, price, prices, schedule, subscription, with, Answer,
    Call, StripeStandIn, PERIOD_END,
};
use crate::daemon::handlers::test_support::consumer;

const PERSON: &str = "d7f81700-35d3-49b6-b237-c391ccc19035";
const TENANT: &str = "u-d7f8170035d349b6b237c391ccc19035";
const CHANGE: &str = "POST /v1/subscriptions/sub_1";
/// A day before the end of the period, for a plan set to end on it.
const OWN_DAY: i64 = PERIOD_END - 86_400;

fn tenant() -> TenantId {
    TenantId::from_string(TENANT).unwrap()
}

/// A person whom Stripe knows as `cus_1`.
fn known_person() -> Arc<InMemoryBillingRepo> {
    let now = chrono::Utc::now();
    let repo = InMemoryBillingRepo::default();
    repo.insert(TenantSubscription {
        tenant_id: tenant(),
        stripe_customer_id: "cus_1".to_string(),
        stripe_subscription_id: None,
        tier: TenantTier::Free,
        status: SubscriptionStatus::None,
        current_period_end: None,
        cancel_at_period_end: false,
        created_at: now,
        updated_at: now,
        seat_count: 1,
        user_sub: Some(PERSON.to_string()),
    });
    Arc::new(repo)
}

async fn told(response: axum::response::Response) -> (u16, Value) {
    let status = response.status().as_u16();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read the answer");
    (status, serde_json::from_slice(&body).expect("JSON"))
}

async fn buy(stripe: &StripeStandIn, repo: Arc<InMemoryBillingRepo>) -> (u16, Value) {
    let request = serde_json::from_value(json!({
        "price_id": "price_base_business_month",
        "seat_price_id": "price_seat_business_month",
        "seats": 2,
        "success_url": "https://zaru.test/ok",
        "cancel_url": "https://zaru.test/no"
    }))
    .expect("a checkout request");
    let response = open_checkout(
        stripe.client.clone(),
        repo,
        Arc::new(EventBus::new(16)),
        tenant(),
        consumer(PERSON),
        request,
    )
    .await;
    told(response).await
}

/// Ask for `tier` by the month with `seats` in all, having the subscription
/// `held`.
async fn change(stripe: &StripeStandIn, held: Value, tier: &str, seats: u32) -> (u16, Value) {
    change_paid_by(stripe, held, tier, "month", seats).await
}

async fn change_paid_by(
    stripe: &StripeStandIn,
    held: Value,
    tier: &str,
    interval: &str,
    seats: u32,
) -> (u16, Value) {
    let read = "GET /v1/subscriptions/sub_1";
    stripe.answers(read, Answer::ok(held));
    let id: SubscriptionId = "sub_1".parse().expect("an id");
    let held = RetrieveSubscription::new(id.clone())
        .send(&stripe.client)
        .await
        .expect("the subscription held");
    let request = TierChangeRequest {
        target_tier: tier.to_string(),
        billing_interval: interval.to_string(),
        seats,
    };
    told(apply_tier_change(stripe.client.clone(), tenant(), held, id, request).await).await
}

fn on(tier: &str, cents: i64) -> Value {
    subscription(vec![line(
        "si_base",
        price("base", tier, "month", cents),
        1,
    )])
}

fn upgrade_to_enterprise() -> Call {
    Call::of(
        CHANGE,
        &[
            ("expand[0]", "latest_invoice"),
            ("items[0][id]", "si_base"),
            ("items[0][price]", "price_base_enterprise_month"),
            ("payment_behavior", "error_if_incomplete"),
            ("proration_behavior", "always_invoice"),
        ],
    )
}

#[tokio::test]
async fn a_checkout_sells_the_prices_asked_for_to_the_persons_own_customer() {
    let stripe = StripeStandIn::start().await;
    stripe
        .answers("GET /v1/customers/cus_1", Answer::ok(customer("cus_1")))
        .answers("POST /v1/customers/cus_1", Answer::ok(customer("cus_1")))
        .answers("GET /v1/subscriptions", Answer::ok(list(vec![])))
        .answers("GET /v1/prices", Answer::ok(prices()))
        .answers("POST /v1/checkout/sessions", Answer::ok(checkout_session()));

    let (status, answer) = buy(&stripe, known_person()).await;

    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["url"], "https://checkout.stripe.com/c/pay/cs_1");
    let sold = stripe.done().pop().expect("a session");
    assert_eq!(
        sold,
        Call::of(
            "POST /v1/checkout/sessions",
            &[
                ("allow_promotion_codes", "true"),
                ("cancel_url", "https://zaru.test/no"),
                ("customer", "cus_1"),
                ("line_items[0][price]", "price_base_business_month"),
                ("line_items[0][quantity]", "1"),
                ("line_items[1][price]", "price_seat_business_month"),
                ("line_items[1][quantity]", "2"),
                ("metadata[extra_seats]", "2"),
                ("metadata[tenant_id]", TENANT),
                ("metadata[tier]", "business"),
                ("metadata[user_sub]", PERSON),
                ("mode", "subscription"),
                ("subscription_data[metadata][extra_seats]", "2"),
                ("subscription_data[metadata][tenant_id]", TENANT),
                ("subscription_data[metadata][tier]", "business"),
                ("subscription_data[metadata][user_sub]", PERSON),
                ("success_url", "https://zaru.test/ok"),
            ]
        )
    );
}

/// Stripe has a fault while the person's customer is looked up. That does not
/// mean there is none: a second customer would hide the subscription the
/// first one pays for.
#[tokio::test]
async fn a_fault_at_stripe_does_not_make_a_second_customer() {
    let known = "GET /v1/customers/cus_1";
    let search = "GET /v1/customers/search";
    let gone = json!({"id": "cus_1", "object": "customer", "deleted": true});
    let missing = Answer::refused(404, "invalid_request_error", "resource_missing");
    for (looked_up, found, created) in [
        (Answer::fault(), Answer::ok(list(vec![])), false),
        (missing.clone(), Answer::fault(), false),
        (missing, Answer::ok(list(vec![])), true),
        (Answer::ok(gone), Answer::ok(list(vec![])), true),
    ] {
        let stripe = StripeStandIn::start().await;
        let asked = format!("{looked_up:?}, then {found:?}");
        stripe
            .answers(known, looked_up)
            .answers(search, found)
            .answers("POST /v1/customers", Answer::ok(customer("cus_2")))
            .answers("GET /v1/subscriptions", Answer::ok(list(vec![])))
            .answers("GET /v1/prices", Answer::ok(prices()))
            .answers("POST /v1/checkout/sessions", Answer::ok(checkout_session()));
        let repo = known_person();

        let (status, answer) = buy(&stripe, repo.clone()).await;

        assert_eq!(status == 200, created, "{answer} for {asked}");
        let made = stripe
            .done()
            .iter()
            .any(|call| call.call == "POST /v1/customers");
        assert_eq!(made, created, "{asked}");
        let stored = repo.get_subscription(&tenant()).await.unwrap().unwrap();
        let expected = if created { "cus_2" } else { "cus_1" };
        assert_eq!(stored.stripe_customer_id, expected, "{asked}");
    }
}

/// Two checkouts of a person whom neither our records nor Stripe's search know
/// yet, as when both are opened at one moment.
#[tokio::test]
async fn two_first_checkouts_make_one_customer() {
    let stripe = StripeStandIn::start().await;
    for made in ["cus_1", "cus_2"] {
        stripe
            .answers("GET /v1/customers/search", Answer::ok(list(vec![])))
            .answers("POST /v1/customers", Answer::ok(customer(made)))
            .answers("GET /v1/subscriptions", Answer::ok(list(vec![])))
            .answers("GET /v1/prices", Answer::ok(prices()))
            .answers("POST /v1/checkout/sessions", Answer::ok(checkout_session()));
    }

    for _ in 0..2 {
        let (status, answer) = buy(&stripe, Arc::default()).await;
        assert_eq!(status, 200, "{answer}");
    }

    let done = stripe.done();
    let sold_to: Vec<_> = done
        .iter()
        .filter_map(|call| call.sent.get("customer"))
        .collect();
    assert_eq!(sold_to, ["cus_1", "cus_1"]);
    let made = done.iter().filter(|call| call.call == "POST /v1/customers");
    assert_eq!(made.count(), 1);
}

/// Stripe gives the answer saved for a key again, a fault too: a later try is
/// a new request, and so is one after the customer made was deleted.
#[test]
fn a_new_customers_key_is_the_same_only_for_the_same_request() {
    let at = chrono::DateTime::from_timestamp(1_800_000_000, 0).expect("a time");
    let after = |seconds: i64| at + chrono::Duration::seconds(seconds);
    let key = |name: &str, gone: Option<&str>, at| {
        new_customer_key(&tenant(), PERSON, name, "ada@example.test", gone, at)
    };
    let first = key("Ada", None, at);
    assert_eq!(first, key("Ada", None, after(599)));
    for other in [
        key("Ada", None, after(600)),
        key("Ada", Some("cus_1"), at),
        key("Bo", None, at),
    ] {
        assert_ne!(first, other);
    }
}

#[tokio::test]
async fn a_checkout_stripe_refuses_gives_no_address_to_pay_at() {
    let stripe = StripeStandIn::start().await;
    stripe
        .answers("GET /v1/customers/cus_1", Answer::ok(customer("cus_1")))
        .answers("POST /v1/customers/cus_1", Answer::ok(customer("cus_1")))
        .answers("GET /v1/subscriptions", Answer::ok(list(vec![])))
        .answers("GET /v1/prices", Answer::ok(prices()))
        .answers(
            "POST /v1/checkout/sessions",
            Answer::refused(400, "invalid_request_error", "parameter_invalid_empty"),
        );

    let (status, answer) = buy(&stripe, known_person()).await;

    assert!(status >= 500, "{status}: {answer}");
    assert!(answer.get("url").is_none());
}

/// Stripe would sell this person a second subscription and charge both. Whoever
/// has one, paid or behind, changes it instead. While Stripe cannot say what
/// they have, nothing is sold.
#[tokio::test]
async fn nobody_is_sold_a_second_subscription() {
    let held = |status: &str| {
        let status = json!({ "status": status });
        Answer::ok(list(vec![with(on("business", 9_900), status)]))
    };
    for (held, expected) in [
        (held("active"), 409),
        (held("trialing"), 409),
        (held("past_due"), 409),
        (held("unpaid"), 409),
        (held("paused"), 409),
        (held("incomplete_expired"), 200),
        (Answer::fault(), 502),
    ] {
        let stripe = StripeStandIn::start().await;
        let asked = format!("{held:?}");
        stripe
            .answers("GET /v1/customers/cus_1", Answer::ok(customer("cus_1")))
            .answers("POST /v1/customers/cus_1", Answer::ok(customer("cus_1")))
            .answers("GET /v1/subscriptions", held)
            .answers("GET /v1/prices", Answer::ok(prices()))
            .answers("POST /v1/checkout/sessions", Answer::ok(checkout_session()));

        let (status, answer) = buy(&stripe, known_person()).await;

        assert_eq!(status, expected, "{answer} for {asked}");
        let sessions = stripe
            .done()
            .iter()
            .filter(|call| call.call == "POST /v1/checkout/sessions")
            .count();
        assert_eq!(sessions, usize::from(expected == 200), "{asked}");
    }
}

#[tokio::test]
async fn an_upgrade_is_invoiced_at_once_for_the_difference() {
    let stripe = StripeStandIn::start().await;
    stripe
        .answers("GET /v1/prices", Answer::ok(prices()))
        .answers(CHANGE, Answer::ok(on("enterprise", 29_900)));

    let (status, answer) = change(&stripe, on("business", 9_900), "enterprise", 10).await;

    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["action"], "upgrade_immediate");
    assert_eq!(stripe.done(), [upgrade_to_enterprise()]);
}

/// Stripe made the change and the answer was lost: the person is told that it
/// failed and asks again. They already have the plan, so nothing more is
/// charged.
#[tokio::test]
async fn an_upgrade_whose_answer_is_lost_is_not_made_twice() {
    let stripe = StripeStandIn::start().await;
    stripe
        .answers("GET /v1/prices", Answer::ok(prices()))
        .answers(CHANGE, Answer::ok(on("enterprise", 29_900)).lost());

    let (first, _) = change(&stripe, on("business", 9_900), "enterprise", 10).await;
    let (second, answer) = change(&stripe, on("enterprise", 29_900), "enterprise", 10).await;

    assert_eq!(first, 502);
    assert_eq!(second, 200, "{answer}");
    assert_eq!(answer["action"], "no_change");
    assert_eq!(stripe.done(), [upgrade_to_enterprise()]);
}

#[tokio::test]
async fn a_change_stripe_does_not_make_is_not_reported_as_made() {
    let declined = Answer::refused(402, "card_error", "card_declined");
    for (tier, seats, refusal, expected) in [
        ("enterprise", 10, declined.clone(), 402),
        ("enterprise", 10, Answer::fault(), 502),
        ("free", 0, declined, 502),
        ("free", 0, Answer::fault(), 502),
    ] {
        let stripe = StripeStandIn::start().await;
        stripe
            .answers("GET /v1/prices", Answer::ok(prices()))
            .answers(CHANGE, refusal);

        let (status, answer) = change(&stripe, on("business", 9_900), tier, seats).await;

        assert_eq!(status, expected, "to {tier}: {answer}");
        assert!(stripe.done().is_empty());
    }
}

/// More seats are given only once they are paid: Stripe is asked to change
/// nothing when the payment is refused, and the person is told so.
#[tokio::test]
async fn more_seats_are_not_given_when_the_payment_is_refused() {
    let seats = |paid: Answer| async move {
        let stripe = StripeStandIn::start().await;
        let read = "GET /v1/subscriptions/sub_1";
        stripe
            .answers(read, Answer::ok(on("business", 9_900)))
            .answers("GET /v1/prices", Answer::ok(prices()))
            .answers(CHANGE, paid);
        let id: SubscriptionId = "sub_1".parse().expect("an id");
        let held = RetrieveSubscription::new(id.clone())
            .send(&stripe.client)
            .await
            .expect("the subscription held");
        let request = UpdateSeatsRequest {
            extra_seats: 2,
            seat_price_id: "price_seat_business_month".to_string(),
        };
        let answer = apply_seat_update(stripe.client.clone(), tenant(), held, id, request).await;
        let (status, answer) = told(answer).await;
        (status, answer, stripe.done())
    };

    let (status, answer, done) = seats(Answer::ok(on("business", 9_900))).await;
    assert_eq!(status, 200, "{answer}");
    let two_more = Call::of(
        CHANGE,
        &[
            ("expand[0]", "latest_invoice"),
            ("items[0][price]", "price_seat_business_month"),
            ("items[0][quantity]", "2"),
            ("payment_behavior", "error_if_incomplete"),
            ("proration_behavior", "always_invoice"),
        ],
    );
    assert_eq!(done, [two_more]);

    let declined = Answer::refused(402, "card_error", "card_declined");
    let (status, answer, done) = seats(declined).await;
    assert_eq!(status, 402, "{answer}");
    assert!(answer["error"].as_str().unwrap().contains("refused"));
    assert!(done.is_empty());
}

/// An invoice of `sub_1`, with Stripe's word for its `status` and what was
/// `paid` of its 200.00.
fn invoice(id: &str, status: &str, paid: i64) -> Value {
    json!({
        "id": id,
        "object": "invoice",
        "amount_due": 20_000,
        "amount_overpaid": 0,
        "amount_paid": paid,
        "amount_remaining": 20_000 - paid,
        "amount_shipping": 0,
        "attempt_count": 1,
        "attempted": true,
        "automatic_tax": {"enabled": false},
        "collection_method": "charge_automatically",
        "created": 1_700_000_000,
        "currency": "usd",
        "customer": "cus_1",
        "default_tax_rates": [],
        "discounts": [],
        "issuer": {"type": "self"},
        "lines": list(vec![]),
        "livemode": false,
        "payment_settings": {},
        "period_end": 1_700_000_000,
        "period_start": 1_700_000_000,
        "post_payment_credit_notes_amount": 0,
        "pre_payment_credit_notes_amount": 0,
        "starting_balance": 0,
        "status": status,
        "status_transitions": {},
        "subtotal": 20_000,
        "total": 20_000
    })
}

/// `subscription` as Stripe answers it when `invoice` is its newest: the id
/// alone, or the invoice whole where that was asked for.
fn newest(subscription: Value, invoice: Value) -> Value {
    with(subscription, json!({ "latest_invoice": invoice }))
}

/// The calls that asked Stripe about an invoice, or to pay one.
fn asked_of_invoices(stripe: &StripeStandIn) -> Vec<String> {
    stripe
        .received()
        .into_iter()
        .map(|call| call.call)
        .filter(|call| call.contains("/v1/invoices"))
        .collect()
}

/// An older invoice of the subscription that is still open is not the price
/// of this change. It is neither paid here nor answered as what the change
/// cost, and a change that made no invoice cost nothing.
#[tokio::test]
async fn a_change_is_charged_its_own_invoice_and_no_older_one() {
    for (made, charged, cents) in [
        (invoice("in_new", "paid", 20_000), json!("in_new"), 20_000),
        (json!("in_old"), Value::Null, 0),
    ] {
        let stripe = StripeStandIn::start().await;
        let older = list(vec![invoice("in_old", "open", 0)]);
        let pay_older = "POST /v1/invoices/in_old/pay";
        let older_paid = Answer::ok(invoice("in_old", "paid", 9_900));
        stripe
            .answers("GET /v1/prices", Answer::ok(prices()))
            .answers(CHANGE, Answer::ok(newest(on("enterprise", 29_900), made)))
            .answers("GET /v1/invoices", Answer::ok(older))
            .answers(pay_older, older_paid);

        let held = newest(on("business", 9_900), json!("in_old"));
        let (status, answer) = change(&stripe, held, "enterprise", 10).await;

        assert_eq!(status, 200, "{answer}");
        assert_eq!(answer["proration_invoice_id"], charged);
        assert_eq!(answer["proration_amount_cents"], cents);
        assert!(asked_of_invoices(&stripe).is_empty());
    }
}

/// Stripe pays the invoice of a change with the change. One it left open all
/// the same is paid at once, that one and no other, and the person is told
/// when its payment is refused.
#[tokio::test]
async fn an_invoice_the_change_left_open_is_paid_at_once() {
    let pay = "POST /v1/invoices/in_new/pay";
    let declined = Answer::refused(402, "card_error", "card_declined");
    for (paid, expected) in [
        (Answer::ok(invoice("in_new", "paid", 20_000)), 200),
        (declined, 402),
    ] {
        let stripe = StripeStandIn::start().await;
        let left_open = newest(on("enterprise", 29_900), invoice("in_new", "open", 0));
        stripe
            .answers("GET /v1/prices", Answer::ok(prices()))
            .answers(CHANGE, Answer::ok(left_open))
            .answers(pay, paid);

        let (status, answer) = change(&stripe, on("business", 9_900), "enterprise", 10).await;

        assert_eq!(status, expected, "{answer}");
        assert_eq!(asked_of_invoices(&stripe), [pay]);
        if expected == 200 {
            assert_eq!(answer["proration_invoice_id"], "in_new");
            assert_eq!(answer["proration_amount_cents"], 20_000);
        }
    }
}

/// More seats cost their own invoice too: an older one that is still open is
/// left to Stripe, and its refused payment is not told as theirs.
#[tokio::test]
async fn more_seats_are_charged_their_own_invoice_and_no_older_one() {
    let stripe = StripeStandIn::start().await;
    let read = "GET /v1/subscriptions/sub_1";
    let held = newest(on("business", 9_900), json!("in_old"));
    let changed = newest(on("business", 9_900), invoice("in_new", "paid", 3_000));
    let older = list(vec![invoice("in_old", "open", 0)]);
    let declined = Answer::refused(402, "card_error", "card_declined");
    stripe
        .answers(read, Answer::ok(held))
        .answers("GET /v1/prices", Answer::ok(prices()))
        .answers(CHANGE, Answer::ok(changed))
        .answers("GET /v1/invoices", Answer::ok(older))
        .answers("POST /v1/invoices/in_old/pay", declined);
    let id: SubscriptionId = "sub_1".parse().expect("an id");
    let held = RetrieveSubscription::new(id.clone())
        .send(&stripe.client)
        .await
        .expect("the subscription held");
    let request = UpdateSeatsRequest {
        extra_seats: 2,
        seat_price_id: "price_seat_business_month".to_string(),
    };

    let answer = apply_seat_update(stripe.client.clone(), tenant(), held, id, request).await;
    let (status, answer) = told(answer).await;

    assert_eq!(status, 200, "{answer}");
    assert!(asked_of_invoices(&stripe).is_empty());
}

#[tokio::test]
async fn a_cancellation_leaves_the_plan_until_the_end_of_the_period() {
    let stripe = StripeStandIn::start().await;
    let ending = json!({"cancel_at_period_end": true});
    stripe.answers(CHANGE, Answer::ok(with(on("business", 9_900), ending)));

    let (status, answer) = change(&stripe, on("business", 9_900), "free", 0).await;

    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["action"], "cancel_at_period_end");
    assert_eq!(
        stripe.done(),
        [Call::of(CHANGE, &[("cancel_at_period_end", "true")])]
    );
}

/// A plan or an interval we do not sell is refused. It is not taken for
/// Free, which would cancel what the person pays for.
#[tokio::test]
async fn a_plan_we_do_not_sell_is_refused_and_cancels_nothing() {
    for (tier, interval) in [
        ("Business", "month"),
        ("team", "month"),
        ("system", "month"),
        ("", "month"),
        ("enterprise", "monthly"),
    ] {
        let stripe = StripeStandIn::start().await;
        stripe
            .answers("GET /v1/prices", Answer::ok(prices()))
            .answers(CHANGE, Answer::ok(on("business", 9_900)));

        let held = on("business", 9_900);
        let (status, answer) = change_paid_by(&stripe, held, tier, interval, 0).await;

        assert_eq!(status, 400, "{tier:?} by {interval}: {answer}");
        assert!(stripe.done().is_empty(), "{tier:?} by {interval}");
    }
}

#[tokio::test]
async fn the_same_plan_paid_by_the_year_is_a_change() {
    let stripe = StripeStandIn::start().await;
    let yearly = price("base", "business", "year", 99_000);
    let changed = subscription(vec![line("si_base", yearly.clone(), 1)]);
    stripe
        .answers("GET /v1/prices", Answer::ok(list(vec![yearly])))
        .answers(CHANGE, Answer::ok(changed));

    let held = on("business", 9_900);
    let (status, answer) = change_paid_by(&stripe, held, "business", "year", 5).await;

    assert_eq!(status, 200, "{answer}");
    let done = stripe.done().pop().expect("a change");
    assert_eq!(done.sent["items[0][price]"], "price_base_business_year");
}

/// Whoever cancelled, or chose a lower plan for later, and then chooses the
/// plan they have keeps it.
#[tokio::test]
async fn choosing_the_plan_held_withdraws_what_would_end_it() {
    let held = |changes: Value| with(on("business", 9_900), changes);
    let release = "POST /v1/subscription_schedules/sub_sched_1/release";
    let goes_on = Call::of(CHANGE, &[("cancel_at_period_end", "false")]);
    let no_day = without_its_day();
    let both = json!({"cancel_at_period_end": true, "cancel_at": PERIOD_END});
    for (held, sent) in [
        (
            held(json!({"cancel_at_period_end": true})),
            Some(goes_on.clone()),
        ),
        (held(both), Some(goes_on)),
        (held(json!({"cancel_at": OWN_DAY})), Some(no_day)),
        (
            held(json!({"schedule": "sub_sched_1"})),
            Some(Call::of(release, &[])),
        ),
        (held(json!({})), None),
    ] {
        let stripe = StripeStandIn::start().await;
        let released = schedule("price_base_business_month");
        stripe
            .answers(CHANGE, Answer::ok(on("business", 9_900)))
            .answers(release, Answer::ok(released));

        let (status, answer) = change(&stripe, held, "business", 5).await;

        assert_eq!(status, 200, "{answer}");
        assert_eq!(answer["action"] == "no_change", sent.is_none());
        assert_eq!(answer["proration_amount_cents"], 0);
        assert_eq!(stripe.done(), Vec::from_iter(sent));
    }
}

/// The request that keeps a plan set to end on a day of its own, and has what
/// that costs paid at once.
fn without_its_day() -> Call {
    Call::of(
        CHANGE,
        &[
            ("cancel_at", ""),
            ("expand[0]", "latest_invoice"),
            ("payment_behavior", "error_if_incomplete"),
            ("proration_behavior", "always_invoice"),
        ],
    )
}

/// The Business plan set to end on a day inside the time paid for. Stripe
/// names that day as the end of its period too.
fn cut_short() -> Value {
    let mut held = with(on("business", 9_900), json!({"cancel_at": OWN_DAY}));
    held["items"]["data"][0]["current_period_end"] = json!(OWN_DAY);
    held
}

/// A proration of the time from `OWN_DAY` to the end of the period, as a line
/// of an invoice: `from` a change of the plan, or an item that was waiting.
fn proration(from: &str, cents: i64) -> Value {
    let mut parent = json!({ "type": from });
    parent[from] = json!({
        "invoice_item": "ii_1",
        "proration": true,
        "subscription": "sub_1",
        "subscription_item": "si_base"
    });
    json!({
        "id": "il_1",
        "object": "line_item",
        "amount": cents,
        "currency": "usd",
        "discountable": false,
        "discounts": [],
        "livemode": false,
        "metadata": {},
        "parent": parent,
        "period": {"start": OWN_DAY, "end": PERIOD_END},
        "subtotal": cents
    })
}

/// What a person is shown before they keep `held`, the Business plan.
async fn shown_for_keeping(stripe: &StripeStandIn, held: Value) -> (u16, Value) {
    stripe
        .answers("GET /v1/subscriptions/sub_1", Answer::ok(held))
        .answers("GET /v1/prices", Answer::ok(prices()));
    let id: SubscriptionId = "sub_1".parse().expect("an id");
    let held = RetrieveSubscription::new(id)
        .send(&stripe.client)
        .await
        .expect("the subscription held");
    let request = TierChangeRequest {
        target_tier: "business".to_string(),
        billing_interval: "month".to_string(),
        seats: 5,
    };
    told(preview_tier_change(stripe.client.clone(), held, request).await).await
}

/// A plan that ends inside the time paid for was credited the rest. Keeping it
/// costs that rest again, less a credit that still waits for an invoice, and
/// the person sees it before they say yes.
#[tokio::test]
async fn keeping_a_plan_that_was_cut_short_shows_what_it_costs() {
    let rest = proration("subscription_item_details", 1_000);
    let credit = proration("invoice_item_details", -300);
    for (lines, cents, next) in [
        (vec![rest.clone()], 1_000, PERIOD_END),
        (vec![credit, rest], 700, PERIOD_END),
        (vec![], 0, OWN_DAY),
    ] {
        let stripe = StripeStandIn::start().await;
        let preview = "POST /v1/invoices/create_preview";
        let lines = json!({ "lines": list(lines) });
        let previewed = with(invoice("in_next", "draft", 0), lines);
        stripe.answers(preview, Answer::ok(previewed));

        let (status, answer) = shown_for_keeping(&stripe, cut_short()).await;

        assert_eq!(status, 200, "{answer}");
        assert_eq!(answer["action"], "upgrade_immediate");
        assert_eq!(answer["charged_now_cents"], cents);
        assert_eq!(answer["proration_amount_cents"], cents);
        assert_eq!(answer["next_renewal_amount_cents"], 9_900);
        let day = answer["effective_at"].as_str().expect("a day");
        let day: chrono::DateTime<chrono::Utc> = day.parse().expect("a time");
        assert_eq!(day.timestamp(), next);
        assert_eq!(
            stripe.done(),
            [Call::of(
                preview,
                &[
                    ("subscription", "sub_1"),
                    ("subscription_details[cancel_at]", ""),
                    ("subscription_details[proration_behavior]", "always_invoice"),
                ]
            )]
        );
    }
}

/// While Stripe cannot say what keeping the plan costs, nobody is told that it
/// costs nothing.
#[tokio::test]
async fn a_cost_of_keeping_that_is_not_known_is_not_shown_as_none() {
    let stripe = StripeStandIn::start().await;
    stripe.answers("POST /v1/invoices/create_preview", Answer::fault());

    let (status, answer) = shown_for_keeping(&stripe, cut_short()).await;

    assert_eq!(status, 502, "{answer}");
    assert!(answer.get("proration_amount_cents").is_none());
}

/// A plan that would have ended with its period is paid to that day: keeping
/// it costs nothing, and Stripe is not asked.
#[tokio::test]
async fn keeping_a_plan_to_the_end_of_its_period_costs_nothing() {
    let stripe = StripeStandIn::start().await;
    let held = with(on("business", 9_900), json!({"cancel_at_period_end": true}));

    let (status, answer) = shown_for_keeping(&stripe, held).await;

    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["action"], "upgrade_immediate");
    assert_eq!(answer["proration_amount_cents"], 0);
    assert!(stripe.done().is_empty());
}

/// What was shown is charged with the yes, and the person is told when it is
/// refused: the plan then still ends on its day.
#[tokio::test]
async fn keeping_a_plan_that_was_cut_short_is_paid_at_once() {
    let kept = newest(on("business", 9_900), invoice("in_new", "paid", 700));
    let declined = Answer::refused(402, "card_error", "card_declined");
    for (paid, expected) in [(Answer::ok(kept), 200), (declined, 402)] {
        let stripe = StripeStandIn::start().await;
        stripe.answers(CHANGE, paid);

        let held = newest(cut_short(), json!("in_old"));
        let (status, answer) = change(&stripe, held, "business", 5).await;

        assert_eq!(status, expected, "{answer}");
        if expected == 200 {
            assert_eq!(answer["proration_invoice_id"], "in_new");
            assert_eq!(answer["proration_amount_cents"], 700);
            assert_eq!(stripe.done(), [without_its_day()]);
        } else {
            assert!(answer["error"].as_str().unwrap().contains("refused"));
            assert!(stripe.done().is_empty());
        }
    }
}

/// Whoever pays for a higher plan has it for good: what would have ended the
/// one before is withdrawn in the same request, by the one name Stripe takes.
#[tokio::test]
async fn an_upgrade_withdraws_what_would_end_the_plan() {
    for (ending, name, value) in [
        (
            json!({"cancel_at_period_end": true, "cancel_at": PERIOD_END}),
            "cancel_at_period_end",
            "false",
        ),
        (json!({"cancel_at": OWN_DAY}), "cancel_at", ""),
    ] {
        let stripe = StripeStandIn::start().await;
        stripe
            .answers("GET /v1/prices", Answer::ok(prices()))
            .answers(CHANGE, Answer::ok(on("enterprise", 29_900)));

        let held = with(on("business", 9_900), ending);
        let (status, answer) = change(&stripe, held, "enterprise", 10).await;

        assert_eq!(status, 200, "{answer}");
        let mut upgrade = upgrade_to_enterprise();
        upgrade.sent.insert(name.to_string(), value.to_string());
        assert_eq!(stripe.done(), [upgrade]);
    }
}

/// The price shown is that of the change made: with the day a plan was to end
/// withdrawn, the time after that day is paid for too.
#[tokio::test]
async fn a_preview_withdraws_the_day_a_plan_was_to_end() {
    let day = "subscription_details[cancel_at]";
    for (ending, withdrawn) in [
        (json!({"cancel_at": OWN_DAY}), Some("")),
        (json!({}), None),
    ] {
        let stripe = StripeStandIn::start().await;
        let preview = "POST /v1/invoices/create_preview";
        stripe
            .answers(
                "GET /v1/subscriptions/sub_1",
                Answer::ok(with(on("business", 9_900), ending)),
            )
            .answers(preview, Answer::ok(invoice("in_next", "draft", 0)));
        let id: SubscriptionId = "sub_1".parse().expect("an id");
        let held = RetrieveSubscription::new(id)
            .send(&stripe.client)
            .await
            .expect("the subscription held");
        let items = [UpdateSubscriptionItems {
            id: Some("si_base".to_string()),
            price: Some("price_base_enterprise_month".to_string()),
            ..Default::default()
        }];

        preview_of_change(&stripe.client, &held, &items)
            .await
            .expect("a preview");

        let asked = stripe.done().pop().expect("a preview");
        assert_eq!(asked.call, preview);
        assert_eq!(asked.sent["subscription"], "sub_1");
        assert_eq!(asked.sent.get(day).map(String::as_str), withdrawn);
    }
}

#[tokio::test]
async fn a_downgrade_begins_when_the_paid_period_ends() {
    let stripe = StripeStandIn::start().await;
    let now = "price_base_business_month";
    stripe
        .answers("GET /v1/prices", Answer::ok(prices()))
        .answers("POST /v1/subscription_schedules", Answer::ok(schedule(now)))
        .answers(
            "POST /v1/subscription_schedules/sub_sched_1",
            Answer::ok(schedule(now)),
        );

    let (status, answer) = change(&stripe, on("business", 9_900), "pro", 0).await;

    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["action"], "downgrade_at_period_end");
    let end = PERIOD_END.to_string();
    assert_eq!(
        stripe.done(),
        [
            Call::of(
                "POST /v1/subscription_schedules",
                &[("from_subscription", "sub_1")]
            ),
            Call::of(
                "POST /v1/subscription_schedules/sub_sched_1",
                &[
                    ("end_behavior", "release"),
                    ("phases[0][end_date]", end.as_str()),
                    ("phases[0][items][0][price]", now),
                    ("phases[0][items][0][quantity]", "1"),
                    ("phases[0][start_date]", "1897000000"),
                    ("phases[1][items][0][price]", "price_base_pro_month"),
                    ("phases[1][items][0][quantity]", "1"),
                ]
            ),
        ]
    );
}

/// A promotion code's discount is on the subscription. Stripe drops it from a
/// phase that does not name it, so every phase does: as the schedule Stripe
/// made has it, or else the subscription's own.
#[tokio::test]
async fn a_downgrade_keeps_the_discount() {
    let by = |kind: &str, id: &str| {
        let none = json!({"coupon": null, "discount": null, "promotion_code": null});
        json!([with(none, json!({ kind: id }))])
    };
    for (own, in_phase, kept) in [
        (json!(["di_1"]), by("discount", "di_1"), "[discount]=di_1"),
        (json!(["di_1"]), json!([]), "[discount]=di_1"),
        (
            json!([]),
            by("promotion_code", "promo_1"),
            "[promotion_code]=promo_1",
        ),
        (json!([]), by("coupon", "SPRING"), "[coupon]=SPRING"),
        (json!([]), json!([]), ""),
    ] {
        let stripe = StripeStandIn::start().await;
        let mut made = schedule("price_base_business_month");
        made["phases"][0]["discounts"] = in_phase;
        let update = "POST /v1/subscription_schedules/sub_sched_1";
        stripe
            .answers("GET /v1/prices", Answer::ok(prices()))
            .answers("POST /v1/subscription_schedules", Answer::ok(made.clone()))
            .answers(update, Answer::ok(made));

        let held = with(on("business", 9_900), json!({ "discounts": own }));
        let (status, answer) = change(&stripe, held, "pro", 0).await;

        assert_eq!(status, 200, "{answer}");
        let sent = stripe.done().pop().expect("the schedule").sent;
        let discounts: Vec<String> = sent
            .iter()
            .filter(|(name, _)| name.contains("discounts"))
            .map(|(name, value)| format!("{name}={value}"))
            .collect();
        let expected: Vec<String> = ["phases[0]", "phases[1]"]
            .iter()
            .filter(|_| !kept.is_empty())
            .map(|phase| format!("{phase}[discounts][0]{kept}"))
            .collect();
        assert_eq!(discounts, expected);
    }
}

/// The person closes the page while Stripe is slow: what was asked for is
/// done all the same, and asking again finds it done.
#[tokio::test]
async fn an_upgrade_answered_late_is_still_one_upgrade() {
    let stripe = StripeStandIn::start().await;
    let slow = Answer::ok(on("enterprise", 29_900)).late(Duration::from_secs(60));
    stripe
        .answers("GET /v1/prices", Answer::ok(prices()))
        .answers(CHANGE, slow);

    let first = change(&stripe, on("business", 9_900), "enterprise", 10);
    let left = tokio::time::timeout(Duration::from_secs(2), first).await;
    assert!(left.is_err(), "it was still waiting");
    let (_, answer) = change(&stripe, on("enterprise", 29_900), "enterprise", 10).await;

    assert_eq!(answer["action"], "no_change");
    assert_eq!(stripe.done(), [upgrade_to_enterprise()]);
}

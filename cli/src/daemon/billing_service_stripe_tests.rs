// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A team's seats at the stand-in for Stripe (DEC-111 clause 4): what is
//! sent, and that a bill sent again bills once.

use std::time::Duration;

use serde_json::Value;

use super::*;
use crate::daemon::handlers::stripe_stand_in::{
    line, price, prices, subscription, Answer, Call, StripeStandIn,
};

const READ: &str = "GET /v1/subscriptions/sub_1";
const CHANGE: &str = "POST /v1/subscriptions/sub_1";

/// A Business plan, five seats included, with a line for `extra` more.
fn business(extra: Option<u64>) -> Value {
    let mut lines = vec![line("si_base", price("base", "business", "month", 9_900), 1)];
    if let Some(quantity) = extra {
        let seat = price("seat", "business", "month", 1_500);
        lines.push(line("si_seat", seat, quantity));
    }
    subscription(lines)
}

fn line_added(owed: Uuid, members: u32, quantity: &str) -> Call {
    let sent = [
        ("items[0][price]", "price_seat_business_month"),
        ("items[0][quantity]", quantity),
    ];
    Call {
        key: Some(format!("seat-bill-{owed}-{members}")),
        ..Call::of(CHANGE, &sent)
    }
}

#[tokio::test]
async fn the_members_beyond_the_plan_are_billed_on_the_seat_line_alone() {
    let set = |quantity| {
        let sent = [("items[0][id]", "si_seat"), ("items[0][quantity]", quantity)];
        Some(Call::of(CHANGE, &sent))
    };
    let removed = [("items[0][deleted]", "true"), ("items[0][id]", "si_seat")];
    let owed = Uuid::new_v4();
    for (held, members, expected) in [
        (None, 5, None),
        (None, 7, Some(line_added(owed, 7, "2"))),
        (Some(2), 8, set("3")),
        (Some(3), 5, Some(Call::of(CHANGE, &removed))),
    ] {
        let stripe = StripeStandIn::start().await;
        stripe
            .answers(READ, Answer::ok(business(held)))
            .answers("GET /v1/prices", Answer::ok(prices()))
            .answers(CHANGE, Answer::ok(business(held)));

        set_seat_line(&stripe.client, "sub_1", members, owed)
            .await
            .expect("billed");

        let expected: Vec<Call> = expected.into_iter().collect();
        assert_eq!(stripe.done(), expected, "{members} members, {held:?} held");
    }
}

/// Stripe added the line and its answer was lost. The next try finds the line
/// and sets it to the same number.
#[tokio::test]
async fn a_bill_whose_answer_was_lost_is_not_added_again() {
    let stripe = StripeStandIn::start().await;
    let owed = Uuid::new_v4();
    stripe
        .answers(READ, Answer::ok(business(None)))
        .answers("GET /v1/prices", Answer::ok(prices()))
        .answers(CHANGE, Answer::ok(business(Some(2))).lost())
        .answers(READ, Answer::ok(business(Some(2))))
        .answers(CHANGE, Answer::ok(business(Some(2))));

    let first = set_seat_line(&stripe.client, "sub_1", 7, owed).await;
    assert!(first.is_err(), "the answer was lost");
    set_seat_line(&stripe.client, "sub_1", 7, owed)
        .await
        .expect("billed");

    let same = [("items[0][id]", "si_seat"), ("items[0][quantity]", "2")];
    assert_eq!(
        stripe.done(),
        [line_added(owed, 7, "2"), Call::of(CHANGE, &same)]
    );
}

/// The answer comes too late, and the next try still reads the subscription
/// without the line. It asks for the line again under the same key, and
/// Stripe does not add a second.
#[tokio::test]
async fn a_bill_answered_too_late_is_added_once() {
    let stripe = StripeStandIn::start().await;
    let owed = Uuid::new_v4();
    let slow = Answer::ok(business(Some(2))).late(Duration::from_secs(60));
    stripe
        .answers(READ, Answer::ok(business(None)))
        .answers("GET /v1/prices", Answer::ok(prices()))
        .answers(CHANGE, slow)
        .answers(READ, Answer::ok(business(None)))
        .answers("GET /v1/prices", Answer::ok(prices()));

    let first = set_seat_line(&stripe.client, "sub_1", 7, owed);
    let given_up = tokio::time::timeout(Duration::from_secs(2), first).await;
    assert!(given_up.is_err(), "it was still waiting");
    set_seat_line(&stripe.client, "sub_1", 7, owed)
        .await
        .expect("the answer Stripe saved");

    assert_eq!(stripe.done(), [line_added(owed, 7, "2")]);
    let asked = stripe.received();
    assert_eq!(asked.iter().filter(|call| call.call == CHANGE).count(), 2);
}

/// Whatever Stripe refuses stays owed: the caller is told, and tries again.
#[tokio::test]
async fn a_bill_stripe_refuses_is_an_error() {
    for refusal in [
        Answer::refused(402, "card_error", "card_declined"),
        Answer::refused(429, "invalid_request_error", "rate_limit"),
        Answer::fault(),
    ] {
        let stripe = StripeStandIn::start().await;
        stripe
            .answers(READ, Answer::ok(business(Some(2))))
            .answers(CHANGE, refusal);

        let billed = set_seat_line(&stripe.client, "sub_1", 8, Uuid::new_v4()).await;

        assert!(billed.is_err());
        assert!(stripe.done().is_empty());
    }
}

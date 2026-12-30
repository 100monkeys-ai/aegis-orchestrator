// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The price list as it is read from Stripe, against the stand-in for Stripe.

use std::time::Duration;

use super::*;
use crate::daemon::handlers::price_list::Times;
use crate::daemon::handlers::stripe_stand_in::{list, price, product, Answer, StripeStandIn};

const PRODUCTS: &str = "GET /v1/products";
const PRICES: &str = "GET /v1/prices";

fn products() -> Answer {
    Answer::ok(list(vec![
        product("Zaru Business"),
        product("Zaru Business Extra Seat"),
        product("Something else"),
    ]))
}

fn plan_prices() -> Answer {
    Answer::ok(list(vec![
        price("base", "business", "month", 9_900),
        price("base", "business", "year", 99_000),
    ]))
}

fn seat_prices() -> Answer {
    Answer::ok(list(vec![price("seat", "business", "month", 1_500)]))
}

async fn shown(prices: &Arc<PriceList>, stripe: &StripeStandIn) -> (u16, serde_json::Value) {
    let client = stripe.client.clone();
    let response = prices_answer(prices, move || read_price_list(client)).await;
    let status = response.status().as_u16();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read the answer");
    (status, serde_json::from_slice(&body).expect("JSON"))
}

#[tokio::test]
async fn one_reading_answers_everybody() {
    let stripe = StripeStandIn::start().await;
    stripe
        .answers(PRODUCTS, products())
        .answers(PRICES, plan_prices())
        .answers(PRICES, seat_prices());
    let prices = Arc::new(PriceList::new(Times::default()));

    let asked = (0..5).map(|_| shown(&prices, &stripe));
    let given = futures::future::join_all(asked).await;

    let expected = json!({"tiers": [{
        "tier": "business",
        "product_id": "prod_zaru_business",
        "name": "Zaru Business",
        "description": null,
        "included_seats": 5,
        "monthly": {
            "price_id": "price_base_business_month", "amount": 9_900, "currency": "usd"
        },
        "annual": {
            "price_id": "price_base_business_year", "amount": 99_000, "currency": "usd"
        },
        "seat_monthly": {
            "price_id": "price_seat_business_month", "amount": 1_500, "currency": "usd"
        },
        "seat_annual": null
    }]});
    for (status, body) in given {
        assert_eq!(status, 200);
        assert_eq!(body, expected);
    }
    assert_eq!(shown(&prices, &stripe).await, (200, expected));
    assert_eq!(stripe.received().len(), 3);
}

/// A list with a part missing would show a plan without its price.
#[tokio::test]
async fn only_a_whole_list_is_shown_and_kept() {
    let stripe = StripeStandIn::start().await;
    let prices = Arc::new(PriceList::new(Times {
        fresh: Duration::ZERO,
        pause: Duration::ZERO,
        ..Times::default()
    }));

    stripe
        .answers(PRODUCTS, products())
        .answers(PRICES, plan_prices())
        .answers(PRICES, Answer::fault());
    let (status, body) = shown(&prices, &stripe).await;
    assert_eq!(status, 502);
    assert_eq!(
        body,
        json!({"error": "Failed to list products from Stripe"})
    );

    stripe
        .answers(PRODUCTS, products())
        .answers(PRICES, plan_prices())
        .answers(PRICES, seat_prices());
    let whole = shown(&prices, &stripe).await;
    assert_eq!(whole.0, 200);

    let too_many = Answer::refused(429, "invalid_request_error", "rate_limit");
    stripe.answers(PRODUCTS, too_many);
    assert_eq!(shown(&prices, &stripe).await, whole);
}

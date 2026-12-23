// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! How long a call to Stripe may hold up whoever waits for it.
//!
//! The Stripe client itself waits for ever. A billing request that is not
//! answered within [`STRIPE_TIME_LIMIT`] ends, and says that Stripe may have
//! done what was asked.

use std::future::Future;
use std::time::Duration;

use axum::extract::Request;
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;
use tracing::warn;

/// The longest a billing request, or the work of one Stripe event, waits.
pub(crate) const STRIPE_TIME_LIMIT: Duration = Duration::from_secs(30);

/// The layer of the billing routes.
pub(crate) async fn within_time_limit(request: Request, next: Next) -> Response {
    let route = format!("{} {}", request.method(), request.uri().path());
    answer_within(STRIPE_TIME_LIMIT, &route, next.run(request)).await
}

async fn answer_within(
    limit: Duration,
    route: &str,
    answer: impl Future<Output = Response>,
) -> Response {
    match tokio::time::timeout(limit, answer).await {
        Ok(answer) => answer,
        Err(_) => {
            warn!(route, "Stripe did not answer a billing request in time");
            let error = "Stripe did not answer in time. Your change may still have been made: \
                         reload the page before you try again.";
            (StatusCode::GATEWAY_TIMEOUT, Json(json!({ "error": error }))).into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn answered(after: Duration) -> (StatusCode, String) {
        let answer = async {
            tokio::time::sleep(after).await;
            Json(json!({"url": "https://checkout.stripe.com/c/pay/cs_1"})).into_response()
        };
        let limit = Duration::from_millis(500);
        let response = answer_within(limit, "POST /v1/billing/checkout", answer).await;
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read the answer");
        (status, String::from_utf8(body.to_vec()).expect("text"))
    }

    /// Stripe may have done what was asked, so the person is not simply told
    /// to try again.
    #[tokio::test]
    async fn a_request_stripe_does_not_answer_in_time_ends_and_says_so() {
        let (status, body) = answered(Duration::from_secs(2)).await;
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        assert!(body.contains("may still have been made"), "{body}");
    }

    #[tokio::test]
    async fn an_answer_in_time_is_left_as_it_is() {
        let (status, body) = answered(Duration::ZERO).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("cs_1"), "{body}");
    }
}

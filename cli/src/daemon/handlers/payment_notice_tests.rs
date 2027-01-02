// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What the web client is sent, and which of its answers finish a notice.

use super::*;

const PATH: &str = "/api/internal/payment-notice";

fn due() -> PaymentNotice {
    PaymentNotice {
        user_id: "d1e2f3a4-b5c6-4d7e-8f90-a1b2c3d4e5f6".to_string(),
        kind: PaymentNoticeKind::Due,
        plan: "pro",
        subscription_id: "sub_1".to_string(),
        period_end: Some(1_900_000_000),
    }
}

#[tokio::test]
async fn the_web_client_is_sent_whom_to_tell_and_of_what() {
    let mut web = mockito::Server::new_async().await;
    let sent = web
        .mock("POST", PATH)
        .match_header("authorization", "Bearer example")
        .match_body(mockito::Matcher::Json(serde_json::json!({
            "user_id": "d1e2f3a4-b5c6-4d7e-8f90-a1b2c3d4e5f6",
            "kind": "due",
            "plan": "pro",
            "subscription_id": "sub_1",
            "period_end": 1_900_000_000,
        })))
        .with_status(200)
        .create_async()
        .await;
    send(Some(&web.url()), Some("example"), &due())
        .await
        .expect("told");
    sent.assert_async().await;
}

/// Only what may pass is tried again: Stripe stops sending events to an
/// address that goes on failing.
#[tokio::test]
async fn only_a_failure_that_may_pass_is_tried_again() {
    for (status, finished) in [
        (200, true),
        (400, true),
        (401, true),
        (404, true),
        (429, false),
        (502, false),
        (503, false),
    ] {
        let mut web = mockito::Server::new_async().await;
        let _answer = web
            .mock("POST", PATH)
            .with_status(status)
            .create_async()
            .await;
        let told = send(Some(&web.url()), Some("example"), &due()).await;
        assert_eq!(told.is_ok(), finished, "{status}");
    }
    let nobody_there = send(Some("http://127.0.0.1:1"), Some("example"), &due()).await;
    assert!(nobody_there.is_err());
}

#[tokio::test]
async fn a_node_without_a_web_client_tells_nobody() {
    send(None, Some("example"), &due()).await.expect("finished");
    send(Some("http://127.0.0.1:1"), None, &due())
        .await
        .expect("finished");
}

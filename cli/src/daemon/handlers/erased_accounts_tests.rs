// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What the web client is sent of erased accounts, and what is a failure.

use super::*;

const PATH: &str = "/api/internal/accounts-erased";

fn persons(count: usize) -> Vec<String> {
    (0..count).map(|n| format!("person-{n}")).collect()
}

#[tokio::test]
async fn the_web_client_is_sent_every_person_in_parts() {
    let mut web = mockito::Server::new_async().await;
    let all = persons(PER_REQUEST + 1);
    let mut parts = Vec::new();
    for part in [&all[..PER_REQUEST], &all[PER_REQUEST..]] {
        parts.push(
            web.mock("POST", PATH)
                .match_header("authorization", "Bearer example")
                .match_body(mockito::Matcher::Json(
                    serde_json::json!({ "user_ids": part }),
                ))
                .with_status(200)
                .create_async()
                .await,
        );
    }
    assert_eq!(tell(&web.url(), "example", &all).await, 0);
    for part in parts {
        part.assert_async().await;
    }
}

/// A part that fails does not hold up the next one.
#[tokio::test]
async fn a_part_that_is_not_taken_is_counted_and_the_rest_is_sent() {
    for status in [401, 404, 503] {
        let mut web = mockito::Server::new_async().await;
        let refused = web
            .mock("POST", PATH)
            .with_status(status)
            .expect(2)
            .create_async()
            .await;
        let all = persons(PER_REQUEST + 1);
        assert_eq!(tell(&web.url(), "example", &all).await, 2, "{status}");
        refused.assert_async().await;
    }
    assert_eq!(tell("http://127.0.0.1:1", "example", &persons(1)).await, 1);
}

#[tokio::test]
async fn with_nobody_erased_nothing_is_sent() {
    let mut web = mockito::Server::new_async().await;
    let sent = web.mock("POST", PATH).expect(0).create_async().await;
    assert_eq!(tell(&web.url(), "example", &[]).await, 0);
    sent.assert_async().await;
}

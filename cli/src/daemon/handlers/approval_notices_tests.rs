// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What the web client is sent when requests wait for a person.

use super::*;

fn person() -> PersonWaitedOn {
    PersonWaitedOn {
        user_sub: "person-1".to_string(),
        waiting: 3,
        newest_at: "2026-12-31T10:09:00Z".parse().unwrap(),
        newest_due_at: "2026-12-31T10:00:00Z".parse().unwrap(),
    }
}

async fn told(status: usize) -> Result<(), String> {
    let mut server = mockito::Server::new_async().await;
    // The whole body: nothing in it says what the requests are about.
    let route = server
        .mock("POST", "/api/internal/approvals-notice")
        .match_header("authorization", "Bearer example")
        .match_body(mockito::Matcher::Json(serde_json::json!({
            "user_id": "person-1",
            "waiting": 3,
            "newest_at": "2026-12-31T10:09:00.000000Z",
            "newest_due_at": "2026-12-31T10:00:00.000000Z",
        })))
        .with_status(status)
        .create_async()
        .await;
    let client = WebClient {
        url: server.url(),
        secret: "example".to_string(),
    };
    let answer = client.tell(&person()).await;
    route.assert_async().await;
    answer
}

#[tokio::test]
async fn sends_the_person_the_number_and_the_times_and_nothing_else() {
    assert_eq!(told(200).await, Ok(()));
}

#[tokio::test]
async fn an_answer_that_is_not_a_success_is_a_failure() {
    assert!(told(502).await.unwrap_err().contains("502"));
    assert!(told(404).await.unwrap_err().contains("404"));
}

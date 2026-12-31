// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Drives [`super::no_inner_words`] around small routers over HTTP.

use axum::body::Body;
use axum::http::StatusCode;
use axum::middleware::from_fn;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Value};

use super::{for_people, no_inner_words, LARGEST_BODY};
use crate::daemon::test_log_capture::capture;

const INNER: &str = "pool-7f timed out";

/// What a caller gets from a route that answers `answer`.
struct Got {
    status: u16,
    headers: reqwest::header::HeaderMap,
    text: String,
}

impl Got {
    fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or_else(|e| panic!("{e}: {}", self.text))
    }
}

async fn got(answer: fn() -> Response) -> Got {
    let app = Router::new()
        .route("/things/{id}", get(move || async move { answer() }))
        .layer(from_fn(no_inner_words));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    let answer = reqwest::get(format!("http://{addr}/things/one?key=private"))
        .await
        .unwrap();
    Got {
        status: answer.status().as_u16(),
        headers: answer.headers().clone(),
        text: answer.text().await.unwrap(),
    }
}

/// The request id a fixed sentence ends with.
fn request_id(sentence: &Value) -> String {
    let sentence = sentence.as_str().unwrap_or_default();
    assert!(!sentence.contains(INNER), "{sentence}");
    let id = sentence
        .rsplit(' ')
        .next()
        .unwrap_or_default()
        .trim_end_matches('.');
    assert!(uuid::Uuid::parse_str(id).is_ok(), "{sentence}");
    id.to_string()
}

#[tokio::test]
async fn a_500_tells_one_sentence_and_the_log_tells_the_rest() {
    let logs = capture();
    let got = got(|| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            [("x-kept", "yes")],
            Json(json!({ "error": INNER, "execution_id": "e-1", "attempts": 3 })),
        )
            .into_response()
    })
    .await;

    assert_eq!(got.status, 500);
    assert_eq!(got.headers["x-kept"], "yes");
    assert_eq!(got.headers["content-type"], "application/json");
    let body = got.json();
    assert_eq!(body["execution_id"], "e-1", "{body}");
    assert_eq!(body["attempts"], 3, "{body}");
    assert_eq!(body.as_object().unwrap().len(), 3, "{body}");
    let id = request_id(&body["error"]);

    let log = logs.text();
    let line = log
        .lines()
        .find(|line| line.contains(&id))
        .unwrap_or_else(|| panic!("no line with {id}:\n{log}"));
    assert!(line.contains(INNER), "{line}");
    assert!(line.contains("/things/{id}"), "{line}");
    assert!(!line.contains("private"), "{line}");
}

/// A code is read by programs and names no fault of ours.
#[tokio::test]
async fn a_code_stays_and_the_text_beside_it_does_not() {
    let flat = got(|| {
        let body = json!({ "error": "internal", "message": INNER });
        (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
    })
    .await
    .json();
    assert_eq!(flat["error"], "internal", "{flat}");
    request_id(&flat["message"]);

    let nested = got(|| {
        let body = json!({ "error": { "code": "store_failed", "message": INNER } });
        (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
    })
    .await
    .json();
    assert_eq!(nested["error"]["code"], "store_failed", "{nested}");
    request_id(&nested["error"]["message"]);

    let bare = got(|| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!(INNER))).into_response())
        .await
        .json();
    request_id(&bare);
}

#[tokio::test]
async fn a_sentence_written_for_people_is_kept() {
    let got = got(|| {
        let body = json!({ "error": "Choose another name." });
        for_people((StatusCode::INTERNAL_SERVER_ERROR, Json(body)))
    })
    .await;
    assert_eq!(got.json(), json!({ "error": "Choose another name." }));
}

/// SEAL's own answers already carry a fixed sentence and its request id.
#[tokio::test]
async fn a_seal_answer_is_left_as_it_is() {
    let got = got(|| {
        let body = json!({
            "protocol": "seal/v1",
            "request_id": "r-1",
            "error": { "code": "INTERNAL_ERROR", "message": "A fixed sentence." },
        });
        (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
    })
    .await;
    let body = got.json();
    assert_eq!(body["request_id"], "r-1", "{body}");
    assert_eq!(body["error"]["message"], "A fixed sentence.", "{body}");
}

#[tokio::test]
async fn any_other_answer_passes_as_it_is() {
    let refused = got(|| {
        let body = json!({ "error": "'name' is missing" });
        (StatusCode::BAD_REQUEST, Json(body)).into_response()
    })
    .await;
    assert_eq!(refused.status, 400);
    assert_eq!(refused.json()["error"], "'name' is missing");

    let page = got(|| (StatusCode::INTERNAL_SERVER_ERROR, "a page").into_response()).await;
    assert_eq!(page.text, "a page");

    let not_json = got(|| {
        let headers = [("content-type", "application/json")];
        (StatusCode::INTERNAL_SERVER_ERROR, headers, "{ half").into_response()
    })
    .await;
    assert_eq!(not_json.text, "{ half");

    let streamed = got(|| {
        let parts = futures::stream::iter([
            Ok::<_, std::convert::Infallible>("{\"error\":"),
            Ok("\"as sent\"}"),
        ]);
        let headers = [("content-type", "application/json")];
        let body = Body::from_stream(parts);
        (StatusCode::INTERNAL_SERVER_ERROR, headers, body).into_response()
    })
    .await;
    assert_eq!(streamed.text, "{\"error\":\"as sent\"}");

    let large = got(|| {
        let body = json!({ "error": "as sent ".repeat(LARGEST_BODY) });
        (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
    })
    .await;
    assert!(large.json()["error"]
        .as_str()
        .unwrap()
        .starts_with("as sent"));
}

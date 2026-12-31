// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a 500 of the REST surface tells its caller.
//!
//! A handler answers a failure with the error's text, which can name a host,
//! a table or a path of the platform. [`no_inner_words`] stands around every
//! route, so a route added later is covered too: the text of a 500 becomes
//! one sentence with a request id, and the log keeps the text under that id.
//! The status, the headers and the body's keys stay as the handler gave them.
//!
//! A 500 whose sentence its reader can act on is marked where it is made,
//! with [`for_people`], and passes as it is.

use axum::body::{to_bytes, Body, HttpBody};
use axum::extract::{MatchedPath, Request};
use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::{HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::Value;

use aegis_orchestrator_core::presentation::metrics_middleware::UNMATCHED_ROUTE;

/// A larger body is no error of a handler, and passes unread.
const LARGEST_BODY: usize = 64 * 1024;

/// The keys whose value is text for a reader.
const TEXT_KEYS: [&str; 5] = ["error", "message", "detail", "details", "reason"];

/// On a response: its sentence is written for people.
#[derive(Clone, Copy)]
struct ForPeople;

/// `answer`, whose sentence is written for people and names nothing of the
/// platform's own.
pub(crate) fn for_people(answer: impl IntoResponse) -> Response {
    let mut answer = answer.into_response();
    answer.extensions_mut().insert(ForPeople);
    answer
}

pub(crate) fn is_for_people(answer: &Response) -> bool {
    answer.extensions().get::<ForPeople>().is_some()
}

/// The layer around every route. It reads only a small JSON body whose size
/// is known; a stream, and a body of another type, pass unread. A SEAL answer
/// has a fixed sentence and a request id of its own and is left as it is.
pub(crate) async fn no_inner_words(request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map_or(UNMATCHED_ROUTE, |path| path.as_str())
        .to_string();
    let answer = next.run(request).await;
    if !may_tell_a_fault(&answer) {
        return answer;
    }

    let (mut parts, body) = answer.into_parts();
    let bytes = match to_bytes(body, LARGEST_BODY).await {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::error!(%method, %route, %error, "the body of a failed answer broke off");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let Ok(mut told) = serde_json::from_slice::<Value>(&bytes) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    let request_id = uuid::Uuid::new_v4();
    let sentence = format!(
        "The request could not be completed because of an internal error. If you need help, \
         report request id {request_id}."
    );
    let mut inner = Vec::new();
    if told["protocol"] != "seal/v1" {
        replace_text(&mut told, true, &sentence, &mut inner);
    }
    if inner.is_empty() {
        return Response::from_parts(parts, Body::from(bytes));
    }

    let error = inner.join(" | ");
    tracing::error!(%request_id, %method, %route, %error, "a request failed");
    let body = told.to_string();
    if parts.headers.contains_key(CONTENT_LENGTH) {
        parts
            .headers
            .insert(CONTENT_LENGTH, HeaderValue::from(body.len()));
    }
    Response::from_parts(parts, Body::from(body))
}

fn may_tell_a_fault(answer: &Response) -> bool {
    answer.status() == StatusCode::INTERNAL_SERVER_ERROR
        && !is_for_people(answer)
        && answer
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("application/json"))
        && answer
            .body()
            .size_hint()
            .upper()
            .is_some_and(|size| size <= LARGEST_BODY as u64)
}

/// Put `sentence` in place of each text in `value`, and move the text to
/// `inner`. `is_text` says whether `value` stands where text for a reader
/// does.
fn replace_text(value: &mut Value, is_text: bool, sentence: &str, inner: &mut Vec<String>) {
    match value {
        Value::String(text) if is_text && !is_code(text) => {
            inner.push(std::mem::replace(text, sentence.to_string()));
        }
        Value::Array(items) => {
            for item in items {
                replace_text(item, is_text, sentence, inner);
            }
        }
        Value::Object(fields) => {
            for (key, field) in fields.iter_mut() {
                let is_text = TEXT_KEYS.contains(&key.as_str());
                replace_text(field, is_text, sentence, inner);
            }
        }
        _ => {}
    }
}

/// A word such as `internal_error`, which programs read.
fn is_code(text: &str) -> bool {
    text.len() <= 64 && text.chars().all(|c| c.is_ascii_lowercase() || c == '_')
}

#[cfg(test)]
#[path = "fault_answer_tests.rs"]
mod tests;

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A fake orchestrator for the edge commands' tests: SEAL attest and invoke
//! only. Every other request is recorded as a REST call and refused, so a
//! test can show a command never reached a REST action route.

use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

use crate::daemon::seal_client::SealSession;

/// What the fake saw: each tool call's `params`, and each REST request.
#[derive(Default)]
pub(super) struct Seen {
    pub calls: Vec<Value>,
    pub rest: Vec<String>,
}

pub(super) type Answer = fn(&str, &Value) -> Value;

/// Serve the fake, answering each tool call with `answer(name, arguments)`,
/// and attest a session over it.
pub(super) async fn session(answer: Answer) -> (Arc<Mutex<Seen>>, SealSession) {
    use axum::extract::{Request, State};
    use axum::routing::post;
    let seen: Arc<Mutex<Seen>> = Default::default();
    let app =
        axum::Router::new()
            .route(
                "/v1/seal/attest",
                post(|| async { axum::Json(json!({"status": "ok", "security_token": "t"})) }),
            )
            .route(
                "/v1/seal/invoke",
                post(
                    move |State(seen): State<Arc<Mutex<Seen>>>,
                          axum::Json(e): axum::Json<Value>| async move {
                        let params = e["payload"]["params"].clone();
                        seen.lock().unwrap().calls.push(params.clone());
                        let name = params["name"].as_str().unwrap_or_default().to_string();
                        axum::Json(answer(&name, &params["arguments"]))
                    },
                ),
            )
            .fallback(
                |State(seen): State<Arc<Mutex<Seen>>>, request: Request| async move {
                    seen.lock().unwrap().rest.push(format!(
                        "{} {}",
                        request.method(),
                        request.uri().path()
                    ));
                    (axum::http::StatusCode::UNAUTHORIZED, "REST action route")
                },
            )
            .with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = crate::daemon::DaemonClient::new("127.0.0.1", port)
        .unwrap()
        .with_auth("person-access-token".to_string())
        .with_tenant(Some("t-465fa94f-36a6-464b-b82d-88f2bc07b03e".to_string()));
    let session = SealSession::attest(client, "zaru-pro")
        .await
        .expect("attested");
    (seen, session)
}

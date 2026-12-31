// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `GET /v1/swarms/{swarm_id}` for a swarm that is not there.

use std::sync::Arc;

use axum::routing::get;
use axum::Router;
use reqwest::Method;
use serde_json::json;

use super::swarms::{get_swarm_handler, SwarmReads};
use super::test_support::{consumer, identity_provider, operator, send, serve};
use aegis_orchestrator_core::domain::iam::AegisRole;
use aegis_orchestrator_swarm::infrastructure::StandardSwarmService;

/// A caller that reads the status alone must not take the answer for a swarm.
#[tokio::test]
async fn an_unknown_swarm_is_not_found() {
    let router = Router::new()
        .route("/v1/swarms/{swarm_id}", get(get_swarm_handler))
        .with_state(SwarmReads {
            swarm_service: Arc::new(StandardSwarmService::new()),
        });
    let callers = identity_provider(&[
        ("operator", operator(AegisRole::Readonly), "swarm:read"),
        ("consumer", consumer("u-1"), "swarm:read"),
        ("no-scope", consumer("u-2"), ""),
    ]);
    let base = serve(router, Some(callers), None).await;
    let path = format!("/v1/swarms/{}", uuid::Uuid::new_v4());

    for caller in ["operator", "consumer"] {
        let (status, body) = send(&base, &Method::GET, &path, &None, Some(caller)).await;
        assert_eq!(status, 404, "{caller}: {body}");
        assert_eq!(body, json!({ "error": "swarm not found" }), "{caller}");
    }

    let (status, body) = send(&base, &Method::GET, &path, &None, Some("no-scope")).await;
    assert_eq!(status, 403, "{body}");
}

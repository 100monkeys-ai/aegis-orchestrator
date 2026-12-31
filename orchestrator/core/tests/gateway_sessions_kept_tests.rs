// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A run's session, with the volumes it holds, reaches the SEAL gateway
//! whatever the gateway is doing when the run starts (zaru ITEM-1795): it is
//! sent again until the gateway has it, and anew to a gateway that lost it. A
//! session the gateway revoked is never sent again.
//!
//! The gateway is a loopback server that keeps what it is posted and answers
//! for one session as aegis-seal-gateway does.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aegis_orchestrator_core::application::ports::{
    SealGatewayClient, SealSessionCreateRequest, SealSessionVolume,
};
use aegis_orchestrator_core::infrastructure::seal::gateway_client::HttpSealGatewayClient;
use aegis_orchestrator_core::infrastructure::seal::gateway_sessions::KeptGatewaySessions;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

const RUN: &str = "exec-1";

#[derive(Default)]
struct Sessions {
    held: Mutex<HashMap<String, Value>>,
    posts: Mutex<usize>,
}

async fn save(State(s): State<Arc<Sessions>>, Json(session): Json<Value>) -> StatusCode {
    *s.posts.lock().unwrap() += 1;
    let id = session["execution_id"].as_str().unwrap().to_string();
    s.held.lock().unwrap().insert(id, session);
    StatusCode::OK
}

async fn one(
    State(s): State<Arc<Sessions>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, StatusCode> {
    let held = s.held.lock().unwrap().get(&id).cloned();
    held.map(Json).ok_or(StatusCode::NOT_FOUND)
}

async fn end(State(s): State<Arc<Sessions>>, Path(id): Path<String>) -> StatusCode {
    let mut held = s.held.lock().unwrap();
    match held.get_mut(&id) {
        Some(session) => {
            session["session_status"] = json!("Revoked");
            StatusCode::OK
        }
        None => StatusCode::NOT_FOUND,
    }
}

impl Sessions {
    fn volumes(&self) -> Value {
        self.held.lock().unwrap()[RUN]["volumes"].clone()
    }

    fn posts(&self) -> usize {
        *self.posts.lock().unwrap()
    }
}

async fn serve(listener: tokio::net::TcpListener) -> Arc<Sessions> {
    let sessions = Arc::new(Sessions::default());
    let app = Router::new()
        .route("/v1/seal/sessions", post(save))
        .route("/v1/seal/sessions/{id}", get(one).delete(end))
        .with_state(sessions.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    sessions
}

fn client(address: std::net::SocketAddr) -> KeptGatewaySessions {
    KeptGatewaySessions::new(Arc::new(HttpSealGatewayClient::new(
        format!("http://{address}"),
        None,
    )))
}

fn session(token: &str, volumes: Option<Vec<SealSessionVolume>>) -> SealSessionCreateRequest {
    SealSessionCreateRequest {
        execution_id: RUN.to_string(),
        agent_id: "agent-1".to_string(),
        security_context: "aegis-system-default".to_string(),
        public_key_b64: "AAAA".to_string(),
        security_token: token.into(),
        session_status: "Active".to_string(),
        expires_at: (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339(),
        allowed_tool_patterns: vec!["*".to_string()],
        volumes,
    }
}

fn workspace() -> Option<Vec<SealSessionVolume>> {
    Some(vec![SealSessionVolume {
        volume_id: "vol-1".to_string(),
        mount_path: "/workspace".to_string(),
        read_only: false,
    }])
}

fn workspace_json() -> Value {
    json!([{ "volume_id": "vol-1", "mount_path": "/workspace", "read_only": false }])
}

#[tokio::test]
async fn a_gateway_away_at_the_start_is_told_the_session_once_it_is_back() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let kept = client(address);
    assert!(kept
        .create_session(session("t1", workspace()))
        .await
        .is_err());
    kept.round().await;

    let gateway = serve(tokio::net::TcpListener::bind(address).await.unwrap()).await;
    kept.round().await;
    assert_eq!(gateway.volumes(), workspace_json());

    kept.round().await;
    assert_eq!(gateway.posts(), 1, "a session the gateway has is not sent");
}

/// The loop itself, not one pass asked for by the test.
#[tokio::test]
async fn the_loop_sends_again_without_being_asked() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let kept = Arc::new(client(address));
    let running = tokio::spawn(kept.clone().run());
    assert!(kept
        .create_session(session("t1", workspace()))
        .await
        .is_err());

    let gateway = serve(tokio::net::TcpListener::bind(address).await.unwrap()).await;
    let since = Instant::now();
    while gateway.posts() == 0 && since.elapsed() < Duration::from_secs(20) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    running.abort();
    assert_eq!(gateway.posts(), 1);
}

#[tokio::test]
async fn a_gateway_that_lost_its_sessions_learns_them_anew() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let kept = client(listener.local_addr().unwrap());
    let gateway = serve(listener).await;
    kept.create_session(session("t1", workspace()))
        .await
        .unwrap();

    gateway.held.lock().unwrap().clear();
    kept.round().await;
    assert_eq!(gateway.volumes(), workspace_json());
}

#[tokio::test]
async fn an_attestation_keeps_the_volumes_and_is_what_is_sent_again() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let kept = client(listener.local_addr().unwrap());
    let gateway = serve(listener).await;
    kept.create_session(session("t1", workspace()))
        .await
        .unwrap();
    kept.create_session(session("t2", None)).await.unwrap();
    assert_eq!(gateway.volumes(), workspace_json());

    gateway.held.lock().unwrap().clear();
    kept.round().await;
    assert_eq!(gateway.volumes(), workspace_json());
    assert_eq!(
        gateway.held.lock().unwrap()[RUN]["security_token"],
        json!("t2")
    );
}

#[tokio::test]
async fn a_session_the_gateway_revoked_is_never_sent_again() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let kept = client(listener.local_addr().unwrap());
    let gateway = serve(listener).await;
    kept.create_session(session("t1", workspace()))
        .await
        .unwrap();
    gateway.held.lock().unwrap().get_mut(RUN).unwrap()["session_status"] = json!("Revoked");

    kept.round().await;
    gateway.held.lock().unwrap().clear();
    kept.round().await;
    assert_eq!(gateway.posts(), 1);
}

/// A run's session ends with the run: the gateway's is ended, and a gateway
/// that no longer knows it is not told it anew.
#[tokio::test]
async fn a_session_that_was_ended_is_not_sent_again() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let kept = client(listener.local_addr().unwrap());
    let gateway = serve(listener).await;
    kept.create_session(session("t1", workspace()))
        .await
        .unwrap();

    kept.end_session(RUN).await.unwrap();
    assert_eq!(
        gateway.held.lock().unwrap()[RUN]["session_status"],
        json!("Revoked")
    );
    gateway.held.lock().unwrap().clear();
    kept.round().await;
    assert_eq!(gateway.posts(), 1);
}

/// The gateway was away for the whole run and never had its session.
#[tokio::test]
async fn a_session_that_ended_before_the_gateway_had_it_is_not_sent() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let kept = client(address);
    assert!(kept
        .create_session(session("t1", workspace()))
        .await
        .is_err());
    assert!(kept.end_session(RUN).await.is_err());

    let gateway = serve(tokio::net::TcpListener::bind(address).await.unwrap()).await;
    kept.round().await;
    assert_eq!(gateway.posts(), 0);
    kept.end_session(RUN)
        .await
        .expect("a session the gateway does not hold has ended");
}

/// A gateway that takes the connection and never answers holds a run's start
/// up for seconds, not for as long as it stays silent.
#[tokio::test]
async fn a_silent_gateway_does_not_hold_up_the_start() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let kept = client(listener.local_addr().unwrap());
    let since = Instant::now();
    assert!(kept
        .create_session(session("t1", workspace()))
        .await
        .is_err());
    assert!(since.elapsed() < Duration::from_secs(10));
}

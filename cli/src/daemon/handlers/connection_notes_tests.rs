// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a connected client is for, and the CLI's sessions among them
//! (security-audits/018). An MCP connection is recorded with a note,
//! "<client name>, <date>", that its person can change but never blank. An
//! `aegis-cli` sign-in records its Keycloak session (`sid`) as a CLI
//! connection with the note the CLI sends, with no workspace and no profile.
//! The Connected clients list shows both, with their kind, and whether the
//! person has seen the notice that it signed in. Revoking a CLI connection
//! ends its Keycloak session.

use std::sync::Mutex;

use axum::http::StatusCode;
use chrono::{DateTime, Duration, Utc};
use serde_json::json;
use uuid::Uuid;

use aegis_orchestrator_core::infrastructure::repositories::postgres_mcp_connection::{
    ConnectionKind, McpConnectionRow,
};

use super::{
    cli_session_answer, list_answer, resolve_answer, revoke_answer, update_answer,
    ConnectionCaller, ConnectionKeycloak, CLI_CLIENT_ID, CLI_HAS_NO_WORKSPACE, NOTE_REFUSAL,
};
use crate::daemon::handlers::test_key_workspaces::{own, team_world, FORMER, MEMBER};
use crate::daemon::handlers::test_mcp_connections::Connections;
use crate::daemon::handlers::test_support::consumer;

const CLIENT: &str = "6a1f2c3d-0000-4000-8000-00000000c11e";
const SID: &str = "5b0c6f0e-1111-4222-8333-944455556666";

/// Keycloak's admin API, as far as a connection's sign-out goes.
#[derive(Default)]
struct Keycloak {
    consents_deleted: Mutex<Vec<(String, String, String)>>,
    sessions_deleted: Mutex<Vec<(String, String)>>,
}

#[async_trait::async_trait]
impl ConnectionKeycloak for Keycloak {
    async fn client_name(&self, _: &str, client_id: &str) -> Result<Option<String>, String> {
        Ok((client_id == CLIENT).then(|| "Gemini".to_string()))
    }
    async fn delete_consent(&self, realm: &str, user: &str, client: &str) -> Result<(), String> {
        self.consents_deleted
            .lock()
            .unwrap()
            .push((realm.into(), user.into(), client.into()));
        Ok(())
    }
    async fn delete_session(&self, realm: &str, session_id: &str) -> Result<(), String> {
        self.sessions_deleted
            .lock()
            .unwrap()
            .push((realm.into(), session_id.into()));
        Ok(())
    }
    async fn clients(&self, _: &str) -> Result<Vec<(String, String, Option<String>)>, String> {
        Ok(Vec::new())
    }
    async fn has_sessions(&self, _: &str, _: &str) -> Result<bool, String> {
        Ok(false)
    }
    async fn delete_client(&self, _: &str, _: &str) -> Result<(), String> {
        Ok(())
    }
    async fn user_active(&self, _: &str, _: &str) -> Result<bool, String> {
        Ok(true)
    }
    async fn holds_session(
        &self,
        _: &str,
        _: &str,
        client_id: &str,
        session_id: &str,
        _: DateTime<Utc>,
    ) -> Result<bool, String> {
        Ok(client_id == CLIENT && session_id == SID)
    }
}

fn caller(sub: &str) -> ConnectionCaller {
    ConnectionCaller {
        sub: sub.into(),
        realm: "zaru-consumer".into(),
        client_id: CLIENT.into(),
        session_id: Some(SID.into()),
        issued_at: Utc::now(),
        expires_at: Utc::now() + Duration::minutes(30),
        personal: own(sub),
    }
}

/// An `aegis-cli` access token's claims, of the session `sid`.
fn cli_claims(sub: &str, sid: Option<&str>) -> serde_json::Value {
    let mut claims = json!({"sub": sub, "azp": CLI_CLIENT_ID, "iat": Utc::now().timestamp(),
        "scope": "openid profile offline_access"});
    if let Some(sid) = sid {
        claims["sid"] = json!(sid);
    }
    claims
}

fn mcp_row(sub: &str) -> McpConnectionRow {
    McpConnectionRow {
        id: Uuid::new_v4(),
        user_id: sub.into(),
        realm: "zaru-consumer".into(),
        client_id: CLIENT.into(),
        client_name: "Gemini".into(),
        kind: ConnectionKind::Mcp,
        note: "Gemini, 2026-12-01".into(),
        session_id: None,
        workspace_tenant_id: Some(own(sub).as_str().to_string()),
        profile_id: None,
        created_at: Utc::now() - Duration::hours(1),
        last_used_at: None,
        noticed_at: None,
        revoked_at: None,
    }
}

#[tokio::test]
async fn an_mcp_connection_is_recorded_with_its_client_and_date_as_its_note() {
    let world = team_world();
    let store = Connections::default();
    let kc = Keycloak::default();
    let (status, body) =
        resolve_answer(&store, Some(&kc), &world.teams, Some(&caller(MEMBER))).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "pending until a workspace is chosen: {body}"
    );
    assert_eq!(body["error"], "connection_workspace_not_chosen", "{body}");
    let rows = store.rows.lock().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].kind, ConnectionKind::Mcp);
    assert_eq!(
        rows[0].note,
        format!("Gemini, {}", rows[0].created_at.format("%Y-%m-%d")),
        "the note says which client and when"
    );
    assert!(
        rows[0].noticed_at.is_none(),
        "its person has not seen it yet"
    );
}

#[tokio::test]
async fn a_connections_note_is_changed_trimmed_and_never_blank() {
    let world = team_world();
    let store = Connections::default();
    let mine = mcp_row(MEMBER);
    store.rows.lock().unwrap().push(mine.clone());
    let identity = consumer(MEMBER);

    let (status, body) = update_answer(
        &store,
        None,
        &world.teams,
        &identity,
        mine.id,
        json!({"note": "  Gemini on my work laptop "}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["note"], "Gemini on my work laptop");
    {
        let rows = store.rows.lock().unwrap();
        assert_eq!(rows[0].note, "Gemini on my work laptop");
        assert_eq!(
            rows[0].workspace_tenant_id, mine.workspace_tenant_id,
            "a note alone moves nothing"
        );
    }

    for blank in ["", "   ", "\t\n"] {
        let (status, body) = update_answer(
            &store,
            None,
            &world.teams,
            &identity,
            mine.id,
            json!({"note": blank}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{blank:?}: {body}");
        assert_eq!(body["error"], NOTE_REFUSAL);
    }
    assert_eq!(
        store.rows.lock().unwrap()[0].note,
        "Gemini on my work laptop"
    );

    let (status, _) = update_answer(
        &store,
        None,
        &world.teams,
        &consumer(FORMER),
        mine.id,
        json!({"note": "theirs now"}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "another person's connection");
}

#[tokio::test]
async fn a_cli_sign_in_is_recorded_by_its_session_with_its_note_and_no_workspace() {
    let store = Connections::default();
    let identity = consumer(MEMBER);

    let (status, body) = cli_session_answer(
        &store,
        &identity,
        &cli_claims(MEMBER, Some(SID)),
        json!({"note": " aegis CLI on build-01, 2026-12-16 "}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["kind"], "cli");
    assert_eq!(body["note"], "aegis CLI on build-01, 2026-12-16");
    assert!(
        body["workspace"].is_null() && body["profile"].is_null(),
        "{body}"
    );

    let (status, _) = cli_session_answer(
        &store,
        &identity,
        &cli_claims(MEMBER, Some(SID)),
        json!({"note": "aegis CLI on build-01, renamed"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let rows = store.rows.lock().unwrap();
    assert_eq!(rows.len(), 1, "one connection for one session");
    assert_eq!(rows[0].kind, ConnectionKind::Cli);
    assert_eq!(rows[0].session_id.as_deref(), Some(SID));
    assert_eq!(rows[0].client_id, CLI_CLIENT_ID);
    assert_eq!(rows[0].note, "aegis CLI on build-01, renamed");
    assert!(rows[0].workspace_tenant_id.is_none() && rows[0].profile_id.is_none());
}

#[tokio::test]
async fn a_cli_session_is_refused_blank_or_from_another_client_or_without_a_session() {
    let store = Connections::default();
    let identity = consumer(MEMBER);

    let (status, body) = cli_session_answer(
        &store,
        &identity,
        &cli_claims(MEMBER, Some(SID)),
        json!({"note": "  "}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], NOTE_REFUSAL);

    let mut web = cli_claims(MEMBER, Some(SID));
    web["azp"] = json!("zaru-client");
    let (status, body) = cli_session_answer(&store, &identity, &web, json!({"note": "mine"})).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "not_a_cli_session");

    let (status, body) = cli_session_answer(
        &store,
        &identity,
        &cli_claims(MEMBER, None),
        json!({"note": "mine"}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "not_a_cli_session");
    assert!(store.rows.lock().unwrap().is_empty(), "nothing recorded");
}

#[tokio::test]
async fn the_list_shows_mcp_and_cli_connections_with_their_kind_note_and_notice() {
    let store = Connections::default();
    let identity = consumer(MEMBER);
    store.rows.lock().unwrap().push(mcp_row(MEMBER));
    cli_session_answer(
        &store,
        &identity,
        &cli_claims(MEMBER, Some(SID)),
        json!({"note": "aegis CLI on build-01, 2026-12-16"}),
    )
    .await;

    let (status, body) = list_answer(&store, None, &identity).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let list = body["mcp_connections"].as_array().unwrap();
    assert_eq!(list.len(), 2, "{body}");
    let mcp = list
        .iter()
        .find(|c| c["kind"] == "mcp")
        .expect("the MCP client");
    let cli = list.iter().find(|c| c["kind"] == "cli").expect("the CLI");
    assert_eq!(mcp["note"], "Gemini, 2026-12-01");
    assert_eq!(cli["note"], "aegis CLI on build-01, 2026-12-16");
    assert!(
        cli["workspace"].is_null() && cli["profile"].is_null(),
        "{cli}"
    );
    assert_eq!(cli["noticed"], false);
    assert_eq!(mcp["noticed"], false);
}

#[tokio::test]
async fn seeing_the_sign_in_notice_is_recorded_once() {
    let world = team_world();
    let store = Connections::default();
    let mine = mcp_row(MEMBER);
    store.rows.lock().unwrap().push(mine.clone());
    let identity = consumer(MEMBER);

    let (status, body) = update_answer(
        &store,
        None,
        &world.teams,
        &identity,
        mine.id,
        json!({"noticed": true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["noticed"], true);
    let first = store.rows.lock().unwrap()[0].noticed_at.expect("seen");
    update_answer(
        &store,
        None,
        &world.teams,
        &identity,
        mine.id,
        json!({"noticed": true}),
    )
    .await;
    assert_eq!(
        store.rows.lock().unwrap()[0].noticed_at,
        Some(first),
        "kept"
    );
    assert_eq!(
        store.rows.lock().unwrap()[0].note,
        mine.note,
        "nothing else"
    );
}

#[tokio::test]
async fn a_cli_connection_has_no_workspace_to_choose() {
    let world = team_world();
    let store = Connections::default();
    let identity = consumer(MEMBER);
    let (_, body) = cli_session_answer(
        &store,
        &identity,
        &cli_claims(MEMBER, Some(SID)),
        json!({"note": "aegis CLI on build-01, 2026-12-16"}),
    )
    .await;
    let id: Uuid = serde_json::from_value(body["id"].clone()).unwrap();
    let team = world.platform.tenant_id.as_str().to_string();
    for change in [json!({"workspace": team}), json!({"profile": null})] {
        let (status, body) =
            update_answer(&store, None, &world.teams, &identity, id, change.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{change}: {body}");
        assert_eq!(body["error"], CLI_HAS_NO_WORKSPACE);
    }
}

#[tokio::test]
async fn revoking_a_cli_connection_ends_its_keycloak_session() {
    let store = Connections::default();
    let kc = Keycloak::default();
    let identity = consumer(MEMBER);
    let (_, body) = cli_session_answer(
        &store,
        &identity,
        &cli_claims(MEMBER, Some(SID)),
        json!({"note": "aegis CLI on build-01, 2026-12-16"}),
    )
    .await;
    let id: Uuid = serde_json::from_value(body["id"].clone()).unwrap();

    let (status, body) = revoke_answer(&store, Some(&kc), &identity, id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["signed_out"], true);
    assert_eq!(
        kc.sessions_deleted.lock().unwrap().as_slice(),
        &[("zaru-consumer".to_string(), SID.to_string())],
        "the CLI's Keycloak session is ended"
    );
    assert!(
        kc.consents_deleted.lock().unwrap().is_empty(),
        "the CLI's consent is not an MCP grant"
    );
    let (status, body) = list_answer(&store, None, &identity).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body["mcp_connections"].as_array().unwrap().is_empty(),
        "{body}"
    );
}

// ── A revoked CLI sign-in is refused on its next call ───────────────────────

/// A route behind the request authentication stack, answering 200.
fn pinged() -> axum::Router {
    axum::Router::new().route("/v1/ping", axum::routing::get(|| async { "ok" }))
}

#[tokio::test]
async fn a_revoked_cli_sign_in_is_refused_on_its_next_call_and_others_are_not() {
    use crate::daemon::handlers::test_support::{
        identity_provider_with_claims, send, serve_with_cli_sessions,
    };
    use std::sync::Arc;

    const SID_B: &str = "6c1d7a1f-2222-4333-8444-a55566667777";
    let store = Arc::new(Connections::default());
    let identity = consumer(MEMBER);
    for sid in [SID, SID_B] {
        cli_session_answer(
            store.as_ref(),
            &identity,
            &cli_claims(MEMBER, Some(sid)),
            json!({"note": "aegis CLI on build-01, 2026-12-16"}),
        )
        .await;
    }
    let b = store
        .rows
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.session_id.as_deref() == Some(SID_B))
        .unwrap()
        .id;
    let (status, _) = revoke_answer(store.as_ref(), None, &identity, b).await;
    assert_eq!(status, StatusCode::OK);

    let mut web = cli_claims(MEMBER, Some(SID_B));
    web["azp"] = json!("zaru-client");
    let iam = identity_provider_with_claims(&[
        (
            "cli-a",
            identity.clone(),
            "openid",
            cli_claims(MEMBER, Some(SID)),
        ),
        (
            "cli-b",
            identity.clone(),
            "openid",
            cli_claims(MEMBER, Some(SID_B)),
        ),
        (
            "cli-unrecorded",
            identity.clone(),
            "openid",
            cli_claims(MEMBER, Some("7d2e8b2a-3333-4444-8555-b66677778888")),
        ),
        ("web", identity.clone(), "openid", web),
    ]);
    let base = serve_with_cli_sessions(pinged(), Some(iam), store.clone()).await;
    let get = reqwest::Method::GET;

    let (status, _) = send(&base, &get, "/v1/ping", &None, Some("cli-a")).await;
    assert_eq!(status, 200, "an active CLI sign-in");
    let (status, body) = send(&base, &get, "/v1/ping", &None, Some("cli-b")).await;
    assert_eq!(status, 401, "a revoked CLI sign-in: {body}");
    assert_eq!(body["error"], "cli_session_revoked", "{body}");
    let (status, _) = send(&base, &get, "/v1/ping", &None, Some("cli-unrecorded")).await;
    assert_eq!(
        status, 200,
        "a CLI sign-in never recorded is not a revoked one"
    );
    let (status, _) = send(&base, &get, "/v1/ping", &None, Some("web")).await;
    assert_eq!(
        status, 200,
        "another client's token with that sid is not the CLI's"
    );

    let a = store
        .rows
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.session_id.as_deref() == Some(SID))
        .unwrap()
        .id;
    revoke_answer(store.as_ref(), None, &identity, a).await;
    let (status, body) = send(&base, &get, "/v1/ping", &None, Some("cli-a")).await;
    assert_eq!(status, 401, "refused on the very next call: {body}");
}

#[tokio::test]
async fn a_revoked_cli_sign_in_cannot_attest_a_seal_session() {
    use crate::daemon::handlers::seal::{connection_attest, ConnectionAttest};

    let store = Connections::default();
    let identity = consumer(MEMBER);
    let (_, body) = cli_session_answer(
        &store,
        &identity,
        &cli_claims(MEMBER, Some(SID)),
        json!({"note": "aegis CLI on build-01, 2026-12-16"}),
    )
    .await;
    let id: Uuid = serde_json::from_value(body["id"].clone()).unwrap();
    assert!(matches!(
        connection_attest(
            Some(&store),
            None,
            &identity,
            &cli_claims(MEMBER, Some(SID))
        )
        .await,
        ConnectionAttest::NotAConnection
    ));
    revoke_answer(&store, None, &identity, id).await;
    assert!(matches!(
        connection_attest(
            Some(&store),
            None,
            &identity,
            &cli_claims(MEMBER, Some(SID))
        )
        .await,
        ConnectionAttest::Refused
    ));
}

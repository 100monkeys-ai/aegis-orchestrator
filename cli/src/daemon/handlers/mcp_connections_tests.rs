// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! MCP clients connected by OAuth (Zaru ADR-0088 O5, O6, O7). A
//! connection's first call records it pending, with no workspace and no
//! profile, and every call through it is refused with the sentence naming
//! the client until its person chooses a workspace (the Update of
//! 2026-12-22, amending O5); each call checks the person still belongs to a team workspace,
//! refusing with the connection's sentence and never moving it; the person
//! lists, changes and revokes it; a change is published; a revoke refuses
//! the next call on an older token, deletes the Keycloak consent, and a new
//! sign-in after it is a new connection; and clients registered but never
//! used are purged after a day.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use axum::http::StatusCode;
use chrono::{DateTime, Duration, Utc};
use serde_json::json;
use uuid::Uuid;

use aegis_orchestrator_core::domain::events::IamEvent;
use aegis_orchestrator_core::infrastructure::event_bus::DomainEvent;
use aegis_orchestrator_core::infrastructure::repositories::postgres_mcp_connection::{
    ConnectionKind, McpConnectionRow,
};

use super::{
    connection_for_call, connection_unconfirmed_response, list_answer, not_member_sentence,
    pending_sentence, purge_unused_clients, resolve_answer, revoke_answer, update_answer,
    ConnectionCaller, ConnectionKeycloak, ConnectionLookup, McpConnectionStore,
    CONNECTION_UNCONFIRMED, WORKSPACE_FIRST,
};
use crate::daemon::handlers::api_keys::{PROFILE_REFUSAL, WORKSPACE_REFUSAL};
use crate::daemon::handlers::test_key_workspaces::{
    own, team_world, TeamWorld, WorkspaceProfiles, FORMER, MEMBER,
};
use crate::daemon::handlers::test_mcp_connections::Connections;
use crate::daemon::handlers::test_support::{consumer, tenant_user};

const CLIENT: &str = "6a1f2c3d-0000-4000-8000-00000000c11e";
const SID: &str = "5b0c6f0e-1111-4222-8333-944455556666";

/// One realm client: (internal id, clientId, name, has sessions).
type RealmClient = (String, String, Option<String>, bool);

/// Keycloak's admin API: clients by realm, (internal id, clientId, name,
/// has sessions); and what was deleted.
#[derive(Default)]
struct Keycloak {
    clients: HashMap<String, Vec<RealmClient>>,
    consents_deleted: Mutex<Vec<(String, String, String)>>,
    clients_deleted: Mutex<Vec<(String, String)>>,
    /// (realm, user id) of every user the realms hold, enabled or not.
    users: HashMap<(String, String), bool>,
    /// (realm, user id, clientId, session id) of every session held.
    sessions: HashSet<(String, String, String, String)>,
    /// It does not answer about sessions or users.
    away: bool,
}

#[async_trait::async_trait]
impl ConnectionKeycloak for Keycloak {
    async fn client_name(&self, realm: &str, client_id: &str) -> Result<Option<String>, String> {
        Ok(self
            .clients
            .get(realm)
            .and_then(|all| all.iter().find(|c| c.1 == client_id))
            .and_then(|c| c.2.clone()))
    }
    async fn delete_consent(
        &self,
        realm: &str,
        user_id: &str,
        client_id: &str,
    ) -> Result<(), String> {
        self.consents_deleted.lock().unwrap().push((
            realm.into(),
            user_id.into(),
            client_id.into(),
        ));
        Ok(())
    }
    async fn delete_session(&self, _: &str, _: &str) -> Result<(), String> {
        Err("an MCP connection has no CLI session to end".into())
    }
    async fn clients(&self, realm: &str) -> Result<Vec<(String, String, Option<String>)>, String> {
        Ok(self
            .clients
            .get(realm)
            .map(|all| {
                all.iter()
                    .map(|c| (c.0.clone(), c.1.clone(), c.2.clone()))
                    .collect()
            })
            .unwrap_or_default())
    }
    async fn has_sessions(&self, realm: &str, internal_id: &str) -> Result<bool, String> {
        Ok(self
            .clients
            .get(realm)
            .and_then(|all| all.iter().find(|c| c.0 == internal_id))
            .map(|c| c.3)
            .unwrap_or(false))
    }
    async fn delete_client(&self, realm: &str, internal_id: &str) -> Result<(), String> {
        self.clients_deleted
            .lock()
            .unwrap()
            .push((realm.into(), internal_id.into()));
        Ok(())
    }
    async fn user_active(&self, realm: &str, user_id: &str) -> Result<bool, String> {
        if self.away {
            return Err("Keycloak does not answer".into());
        }
        Ok(self
            .users
            .get(&(realm.to_string(), user_id.to_string()))
            .copied()
            .unwrap_or(false))
    }
    async fn holds_session(
        &self,
        realm: &str,
        user_id: &str,
        client_id: &str,
        session_id: &str,
        _: DateTime<Utc>,
    ) -> Result<bool, String> {
        if self.away {
            return Err("Keycloak does not answer".into());
        }
        Ok(self.sessions.contains(&(
            realm.into(),
            user_id.into(),
            client_id.into(),
            session_id.into(),
        )))
    }
}

/// The session every `caller` below is on.
fn held(realm: &str, user: &str) -> (String, String, String, String) {
    (realm.into(), user.into(), CLIENT.into(), SID.into())
}

fn keycloak() -> Keycloak {
    let mut k = Keycloak::default();
    k.clients.insert(
        "zaru-consumer".into(),
        vec![("int-1".into(), CLIENT.into(), Some("Gemini".into()), false)],
    );
    for person in [MEMBER, FORMER] {
        k.sessions.insert(held("zaru-consumer", person));
    }
    k
}

fn caller(sub: &str, issued_at: DateTime<Utc>) -> ConnectionCaller {
    ConnectionCaller {
        sub: sub.into(),
        realm: "zaru-consumer".into(),
        client_id: CLIENT.into(),
        session_id: Some(SID.into()),
        issued_at,
        expires_at: issued_at + Duration::minutes(30),
        personal: own(sub),
    }
}

fn row(sub: &str, workspace: &str, profile: Option<Uuid>) -> McpConnectionRow {
    McpConnectionRow {
        id: Uuid::new_v4(),
        user_id: sub.into(),
        realm: "zaru-consumer".into(),
        client_id: CLIENT.into(),
        client_name: "Gemini".into(),
        kind: ConnectionKind::Mcp,
        note: "Gemini, 2026-12-01".into(),
        session_id: None,
        workspace_tenant_id: Some(workspace.into()),
        profile_id: profile,
        created_at: Utc::now() - Duration::hours(1),
        last_used_at: None,
        noticed_at: None,
        revoked_at: None,
    }
}

fn profiles(world: &TeamWorld) -> (WorkspaceProfiles, Uuid, Uuid) {
    let personal = Uuid::new_v4();
    let team = Uuid::new_v4();
    let mut store = WorkspaceProfiles::default();
    store.0.insert(
        (MEMBER.to_string(), own(MEMBER).as_str().to_string()),
        vec![(personal, "Personal mail".to_string())],
    );
    store.0.insert(
        (
            MEMBER.to_string(),
            world.platform.tenant_id.as_str().to_string(),
        ),
        vec![(team, "Team GitHub".to_string())],
    );
    (store, personal, team)
}

#[test]
fn a_connection_token_is_one_whose_scope_holds_zaru_mcp() {
    let identity = consumer(MEMBER);
    let iat = Utc::now().timestamp();
    let claims = json!({"sub": MEMBER, "azp": CLIENT, "iat": iat, "sid": SID,
        "exp": iat + 1800, "scope": "openid zaru-mcp offline_access"});
    let caller = ConnectionCaller::from_claims(&identity, &claims).expect("a connection token");
    assert_eq!(caller.client_id, CLIENT);
    assert_eq!(caller.session_id.as_deref(), Some(SID));
    assert_eq!(caller.expires_at.timestamp(), iat + 1800);
    assert_eq!(caller.sub, MEMBER);
    assert_eq!(caller.realm, "zaru-consumer");
    assert_eq!(caller.personal, own(MEMBER));
    assert_eq!(caller.issued_at.timestamp(), iat);

    let web = json!({"sub": MEMBER, "azp": "zaru-client", "iat": iat,
        "scope": "openid profile agent:execute"});
    assert!(ConnectionCaller::from_claims(&identity, &web).is_none());
    let no_azp = json!({"sub": MEMBER, "iat": iat, "scope": "zaru-mcp"});
    assert!(ConnectionCaller::from_claims(&identity, &no_azp).is_none());
}

/// Zaru ADR-0088, Update of 2026-12-22 (amending O5): a client acts only in
/// a workspace its person chose for it. A new client's first call records it
/// pending, with no workspace, and is refused with the sentence naming the
/// client; nothing acts in Personal. Once a workspace is chosen, the next
/// call acts there.
#[tokio::test]
async fn a_new_clients_first_call_is_refused_pending_and_after_a_choice_acts_there() {
    let world = team_world();
    let store = Connections::default();
    let kc = keycloak();
    let (profiles, _, _) = profiles(&world);
    let c = caller(MEMBER, Utc::now());

    let (status, body) = resolve_answer(&store, Some(&kc), &world.teams, Some(&c)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "connection_workspace_not_chosen", "{body}");
    assert_eq!(body["message"], pending_sentence("Gemini"), "{body}");
    assert_eq!(
        body["message"],
        "This client has no workspace yet: choose one in Zaru Web › Settings › Connected clients (Gemini)."
    );
    assert_eq!(body["client_name"], "Gemini", "{body}");
    let id = body["connection_id"].clone();

    let (status, again) = resolve_answer(&store, Some(&kc), &world.teams, Some(&c)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{again}");
    assert_eq!(again["connection_id"], id, "the same pending connection");
    assert!(matches!(
        connection_for_call(&store, Some(&kc), &c).await,
        Ok(ConnectionLookup::Pending(_))
    ));
    {
        let rows = store.rows.lock().unwrap();
        assert_eq!(rows.len(), 1, "recorded once");
        assert!(
            rows[0].workspace_tenant_id.is_none(),
            "no row acts in Personal"
        );
        assert!(rows[0].profile_id.is_none());
        assert!(
            rows[0].last_used_at.is_some(),
            "a refused call is noted, so its person can tell the row apart"
        );
    }

    let identity = consumer(MEMBER);
    let (status, body) = list_answer(&store, Some(&profiles), &identity).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["mcp_connections"][0]["pending"], true, "{body}");
    assert!(body["mcp_connections"][0]["workspace"].is_null(), "{body}");

    let connection: Uuid = serde_json::from_value(id.clone()).unwrap();
    let team = world.platform.tenant_id.as_str().to_string();
    let mut events = world.bus.subscribe();
    let (status, body) = update_answer(
        &store,
        Some(&profiles),
        &world.teams,
        &identity,
        connection,
        json!({"profile": null}),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a profile before a workspace: {body}"
    );
    assert_eq!(body["error"], WORKSPACE_FIRST);

    let (status, body) = update_answer(
        &store,
        Some(&profiles),
        &world.teams,
        &identity,
        connection,
        json!({"workspace": team}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["pending"], false, "{body}");
    match events.try_recv() {
        Ok(DomainEvent::Iam(IamEvent::McpConnectionChanged {
            from_workspace,
            to_workspace,
            ..
        })) => {
            assert_eq!(from_workspace, None, "chosen for the first time");
            assert_eq!(to_workspace, team);
        }
        other => panic!("expected McpConnectionChanged, got {other:?}"),
    }

    let (status, body) = resolve_answer(&store, Some(&kc), &world.teams, Some(&c)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["connection_id"], id, "{body}");
    assert_eq!(body["workspace"], team, "acts where chosen: {body}");
    assert!(body["profile"].is_null(), "{body}");
    assert_eq!(body["client_id"], CLIENT, "{body}");
    assert_eq!(body["user_id"], MEMBER, "{body}");
}

#[tokio::test]
async fn a_token_that_is_no_connection_token_is_refused() {
    let world = team_world();
    let store = Connections::default();
    let (status, body) = resolve_answer(&store, None, &world.teams, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"], "not_a_connection_token");
    assert!(store.rows.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_team_workspace_holds_while_a_member_and_is_refused_after_never_moved() {
    let world = team_world();
    let store = Connections::default();
    let kc = keycloak();
    let team = world.platform.tenant_id.as_str().to_string();
    let profile = Uuid::new_v4();
    store.rows.lock().unwrap().extend([
        row(MEMBER, &team, Some(profile)),
        row(FORMER, &team, Some(profile)),
    ]);

    let (status, body) = resolve_answer(
        &store,
        Some(&kc),
        &world.teams,
        Some(&caller(MEMBER, Utc::now())),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["workspace"], team);
    assert_eq!(body["profile"], json!(profile));

    let (status, body) = resolve_answer(
        &store,
        Some(&kc),
        &world.teams,
        Some(&caller(FORMER, Utc::now())),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "connection_workspace_not_member");
    assert_eq!(body["message"], not_member_sentence("Platform"));
    assert!(body["message"]
        .as_str()
        .unwrap()
        .contains("Connected clients"));
    let rows = store.rows.lock().unwrap();
    let former = rows.iter().find(|r| r.user_id == FORMER).unwrap();
    assert_eq!(
        former.workspace_tenant_id.as_deref(),
        Some(team.as_str()),
        "never moved"
    );
}

#[tokio::test]
async fn a_revoked_connection_refuses_older_tokens_and_a_new_sign_in_is_a_new_connection() {
    let world = team_world();
    let store = Connections::default();
    let kc = keycloak();
    let issued = Utc::now() - Duration::minutes(5);
    let (_, body) = resolve_answer(
        &store,
        Some(&kc),
        &world.teams,
        Some(&caller(MEMBER, issued)),
    )
    .await;
    let id: Uuid = serde_json::from_value(body["connection_id"].clone()).unwrap();
    let team = world.platform.tenant_id.as_str().to_string();
    store
        .set_choice(id, MEMBER, &team, Some(Uuid::new_v4()))
        .await
        .unwrap();

    let identity = consumer(MEMBER);
    let (status, body) = revoke_answer(&store, Some(&kc), &identity, id).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        kc.consents_deleted.lock().unwrap().as_slice(),
        &[(
            "zaru-consumer".to_string(),
            MEMBER.to_string(),
            CLIENT.to_string()
        )],
        "the Keycloak consent is deleted, ending the offline session"
    );
    let (status, _) = revoke_answer(&store, Some(&kc), &identity, id).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "revoked once");

    let (status, body) = resolve_answer(
        &store,
        Some(&kc),
        &world.teams,
        Some(&caller(MEMBER, issued)),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["error"], "connection_revoked");
    assert_eq!(
        connection_for_call(&store, Some(&kc), &caller(MEMBER, issued))
            .await
            .unwrap(),
        ConnectionLookup::Revoked
    );

    let later = Utc::now() + Duration::seconds(5);
    let (status, body) = resolve_answer(
        &store,
        Some(&kc),
        &world.teams,
        Some(&caller(MEMBER, later)),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "connection_workspace_not_chosen", "{body}");
    assert_ne!(
        body["connection_id"],
        json!(id),
        "a new connection, pending"
    );
}

#[tokio::test]
async fn revoking_another_persons_connection_answers_not_found() {
    let store = Connections::default();
    let theirs = row(FORMER, own(FORMER).as_str(), None);
    store.rows.lock().unwrap().push(theirs.clone());
    let (status, _) = revoke_answer(&store, None, &consumer(MEMBER), theirs.id).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(store.rows.lock().unwrap()[0].revoked_at.is_none());
}

#[tokio::test]
async fn the_list_shows_unrevoked_connections_with_their_profile_names() {
    let world = team_world();
    let (profiles, personal, _) = profiles(&world);
    let store = Connections::default();
    let live = row(MEMBER, own(MEMBER).as_str(), Some(personal));
    let mut gone = row(MEMBER, own(MEMBER).as_str(), None);
    gone.client_id = "other".into();
    gone.revoked_at = Some(Utc::now());
    store.rows.lock().unwrap().extend([live.clone(), gone]);

    let (status, body) = list_answer(&store, Some(&profiles), &consumer(MEMBER)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let list = body["mcp_connections"].as_array().unwrap();
    assert_eq!(list.len(), 1, "{body}");
    assert_eq!(list[0]["id"], json!(live.id));
    assert_eq!(list[0]["client_name"], "Gemini");
    assert_eq!(list[0]["workspace"], own(MEMBER).as_str());
    assert_eq!(list[0]["profile"], json!(personal));
    assert_eq!(list[0]["profile_name"], "Personal mail");
    assert!(list[0].get("created_at").is_some() && list[0].get("last_used_at").is_some());
    assert_eq!(body["personal_workspace"], own(MEMBER).as_str());
}

#[tokio::test]
async fn changing_the_workspace_clears_the_profile_checks_membership_and_is_published() {
    let world = team_world();
    let (profiles, personal, team_profile) = profiles(&world);
    let store = Connections::default();
    let mine = row(MEMBER, own(MEMBER).as_str(), Some(personal));
    store.rows.lock().unwrap().push(mine.clone());
    let identity = consumer(MEMBER);
    let team = world.platform.tenant_id.as_str().to_string();
    let mut events = world.bus.subscribe();

    let (status, body) = update_answer(
        &store,
        Some(&profiles),
        &world.teams,
        &identity,
        mine.id,
        json!({"workspace": team}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["workspace"], team);
    assert!(body["profile"].is_null(), "the profile is cleared: {body}");
    match events.try_recv() {
        Ok(DomainEvent::Iam(IamEvent::McpConnectionChanged {
            connection_id,
            user_id,
            client_id,
            from_workspace,
            to_workspace,
            from_profile,
            to_profile,
            ..
        })) => {
            assert_eq!(connection_id, mine.id);
            assert_eq!(user_id, MEMBER);
            assert_eq!(client_id, CLIENT);
            assert_eq!(from_workspace.as_deref(), Some(own(MEMBER).as_str()));
            assert_eq!(to_workspace, team);
            assert_eq!(from_profile, Some(personal));
            assert_eq!(to_profile, None);
        }
        other => panic!("expected McpConnectionChanged, got {other:?}"),
    }

    let (status, body) = update_answer(
        &store,
        Some(&profiles),
        &world.teams,
        &identity,
        mine.id,
        json!({"profile": personal}),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a profile of another workspace"
    );
    assert_eq!(body["error"], PROFILE_REFUSAL);

    let (status, body) = update_answer(
        &store,
        Some(&profiles),
        &world.teams,
        &identity,
        mine.id,
        json!({"profile": team_profile}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["profile"], json!(team_profile));
    assert_eq!(body["profile_name"], "Team GitHub");

    let elsewhere = world.elsewhere.tenant_id.as_str().to_string();
    let (status, body) = update_answer(
        &store,
        Some(&profiles),
        &world.teams,
        &identity,
        mine.id,
        json!({"workspace": elsewhere}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], WORKSPACE_REFUSAL);

    let (status, body) = update_answer(
        &store,
        Some(&profiles),
        &world.teams,
        &identity,
        mine.id,
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], PROFILE_REFUSAL);

    let (status, _) = update_answer(
        &store,
        Some(&profiles),
        &world.teams,
        &consumer(FORMER),
        mine.id,
        json!({"profile": null}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "another person's connection");
}

#[tokio::test]
async fn clients_registered_and_never_used_are_purged_after_a_day() {
    let store = Connections::default();
    let mut kc = Keycloak::default();
    let old_unused = "11111111-1111-4111-8111-111111111111";
    let new_unused = "22222222-2222-4222-8222-222222222222";
    let with_session = "33333333-3333-4333-8333-333333333333";
    let connected = "44444444-4444-4444-8444-444444444444";
    kc.clients.insert(
        "zaru-consumer".into(),
        vec![
            ("i-old".into(), old_unused.into(), None, false),
            ("i-new".into(), new_unused.into(), None, false),
            ("i-sess".into(), with_session.into(), None, true),
            ("i-conn".into(), connected.into(), None, false),
            (
                "i-web".into(),
                "zaru-client".into(),
                Some("Zaru".into()),
                false,
            ),
        ],
    );
    kc.clients.insert(
        "tenant-acme".into(),
        vec![("t-old".into(), old_unused.into(), None, false)],
    );
    let day_ago = Utc::now() - Duration::hours(25);
    {
        let mut seen = store.seen.lock().unwrap();
        for (realm, id) in [
            ("zaru-consumer", old_unused),
            ("zaru-consumer", with_session),
            ("zaru-consumer", connected),
            ("tenant-acme", old_unused),
        ] {
            seen.insert((realm.into(), id.into()), day_ago);
        }
    }
    let mut c = row(MEMBER, own(MEMBER).as_str(), None);
    c.client_id = connected.into();
    store.rows.lock().unwrap().push(c);

    let realms = vec!["zaru-consumer".to_string(), "tenant-acme".to_string()];
    let purged = purge_unused_clients(&store, &kc, &realms, Utc::now())
        .await
        .unwrap();
    assert_eq!(purged, vec![old_unused.to_string(), old_unused.to_string()]);
    assert_eq!(
        kc.clients_deleted.lock().unwrap().as_slice(),
        &[
            ("zaru-consumer".to_string(), "i-old".to_string()),
            ("tenant-acme".to_string(), "t-old".to_string()),
        ]
    );
    let seen = store.seen.lock().unwrap();
    assert!(
        !seen.contains_key(&("zaru-consumer".into(), old_unused.into())),
        "forgotten"
    );
    assert!(
        seen.contains_key(&("zaru-consumer".into(), new_unused.into())),
        "first seen now"
    );
    assert!(
        !seen.contains_key(&("zaru-consumer".into(), "zaru-client".into())),
        "not dynamic"
    );
}

/// A person of an Enterprise team's realm (Zaru ADR-0088 Q4): the connection
/// is recorded in that realm, pending like any other until its person
/// chooses the team's tenant, their own (the Update of 2026-12-22); then it
/// acts there.
#[tokio::test]
async fn a_team_realms_connection_acts_in_its_team_and_is_recorded_in_its_realm() {
    let world = team_world();
    let store = Connections::default();
    let team = "t-00000000-0000-4000-8000-0000000000bb";
    let identity = tenant_user("realm-person", team);
    let claims = json!({"sub": "realm-person", "azp": CLIENT, "sid": SID,
        "iat": Utc::now().timestamp(), "scope": "openid zaru-mcp"});
    let c = ConnectionCaller::from_claims(&identity, &claims).expect("a connection's token");
    let k = realm_keycloak(&c.realm, "realm-person", Some(true));
    let (status, body) = resolve_answer(&store, Some(&k), &world.teams, Some(&c)).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "chosen by no one yet: {body}"
    );
    assert_eq!(body["error"], "connection_workspace_not_chosen", "{body}");
    let id = {
        let rows = store.rows.lock().unwrap();
        assert_eq!(rows[0].realm, format!("tenant-{team}"));
        assert!(rows[0].workspace_tenant_id.is_none());
        rows[0].id
    };
    store
        .set_choice(id, "realm-person", team, None)
        .await
        .unwrap();
    let (status, body) = resolve_answer(&store, Some(&k), &world.teams, Some(&c)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["workspace"], team, "{body}");
}

// ── A tenant's or team's realm user is a member while the realm holds them ──

fn realm_keycloak(realm: &str, user: &str, enabled: Option<bool>) -> Keycloak {
    let mut k = keycloak();
    if let Some(enabled) = enabled {
        k.users.insert((realm.into(), user.into()), enabled);
    }
    k.sessions.insert(held(realm, user));
    k
}

fn realm_caller(team: &str) -> ConnectionCaller {
    let identity = tenant_user("realm-person", team);
    let claims = json!({"sub": "realm-person", "azp": CLIENT, "sid": SID,
        "iat": Utc::now().timestamp(), "scope": "zaru-mcp"});
    ConnectionCaller::from_claims(&identity, &claims).expect("a connection's token")
}

#[tokio::test]
async fn a_realm_user_the_realm_no_longer_holds_is_refused_on_their_next_call() {
    let world = team_world();
    let store = Connections::default();
    let c = realm_caller("t-00000000-0000-4000-8000-0000000000bb");
    for enabled in [None, Some(false)] {
        let k = realm_keycloak(&c.realm, "realm-person", enabled);
        let (status, body) = resolve_answer(&store, Some(&k), &world.teams, Some(&c)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{enabled:?}: {body}");
        assert_eq!(body["error"], "connection_workspace_not_member", "{body}");
        assert_eq!(
            connection_for_call(&store, Some(&k), &c).await,
            Ok(ConnectionLookup::NotAMember),
            "{enabled:?}"
        );
    }
}

#[tokio::test]
async fn a_realm_users_membership_unconfirmed_is_no_connection() {
    let world = team_world();
    let store = Connections::default();
    let c = realm_caller("t-00000000-0000-4000-8000-0000000000bb");
    let (status, body) = resolve_answer(&store, None, &world.teams, Some(&c)).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(
        store.rows.lock().unwrap().is_empty(),
        "no connection recorded"
    );
}

// ── A token is a connection's while Keycloak holds its session ──────────────

/// Keycloak holds each session as one person's, with the clients they signed
/// in to: a token is taken as a connection's only on such a session.
#[tokio::test]
async fn a_token_is_a_connections_only_on_a_session_keycloak_holds_for_its_person_and_client() {
    let world = team_world();
    let team = world.platform.tenant_id.as_str().to_string();
    let mut kc = keycloak();
    kc.sessions.clear();
    let session = |user: &str, client: &str, sid: &str| {
        (
            "zaru-consumer".to_string(),
            user.to_string(),
            client.to_string(),
            sid.to_string(),
        )
    };
    kc.sessions.extend([
        session(MEMBER, CLIENT, "of-the-connection"),
        session(MEMBER, "another-client", "of-another-client"),
        session(FORMER, CLIENT, "of-another-person"),
    ]);
    for sid in [
        None,
        Some("of-no-one"),
        Some("of-another-client"),
        Some("of-another-person"),
    ] {
        for chosen in [true, false] {
            let store = Connections::default();
            if chosen {
                store.rows.lock().unwrap().push(row(MEMBER, &team, None));
            }
            let mut c = caller(MEMBER, Utc::now());
            c.session_id = sid.map(String::from);
            let (status, body) = resolve_answer(&store, Some(&kc), &world.teams, Some(&c)).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{sid:?}: {body}");
            assert_eq!(body["error"], "connection_session_not_held", "{body}");
            let rows = store.rows.lock().unwrap();
            assert_eq!(rows.len(), usize::from(chosen), "none recorded: {sid:?}");
            assert!(
                rows.iter().all(|r| r.last_used_at.is_none()),
                "not noted as a use: {sid:?}"
            );
        }
    }
    let store = Connections::default();
    store.rows.lock().unwrap().push(row(MEMBER, &team, None));
    let mut c = caller(MEMBER, Utc::now());
    c.session_id = Some("of-the-connection".into());
    let (status, body) = resolve_answer(&store, Some(&kc), &world.teams, Some(&c)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// While Keycloak does not say, the answer is neither the connection nor a
/// refusal: 503, to be tried again, and nothing is recorded.
#[tokio::test]
async fn a_connection_keycloak_does_not_answer_for_is_to_be_tried_again() {
    let world = team_world();
    let team = world.platform.tenant_id.as_str().to_string();
    let mut kc = keycloak();
    kc.away = true;
    let store = Connections::default();
    store.rows.lock().unwrap().push(row(MEMBER, &team, None));
    let realm_person = realm_caller("t-00000000-0000-4000-8000-0000000000bb");
    for c in [caller(MEMBER, Utc::now()), realm_person] {
        let (status, body) = resolve_answer(&store, Some(&kc), &world.teams, Some(&c)).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_eq!(body["error"], "connection_unconfirmed", "{body}");
        assert_eq!(body["message"], CONNECTION_UNCONFIRMED, "{body}");
    }
    let rows = store.rows.lock().unwrap();
    assert_eq!(rows.len(), 1, "none recorded");
    assert!(rows[0].last_used_at.is_none(), "not noted as a use");

    let response = connection_unconfirmed_response();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()["retry-after"], "30");
}

#[tokio::test]
async fn a_session_unconfirmed_is_no_connection() {
    let world = team_world();
    let store = Connections::default();
    let team = world.platform.tenant_id.as_str().to_string();
    store.rows.lock().unwrap().push(row(MEMBER, &team, None));
    let c = caller(MEMBER, Utc::now());
    let (status, body) = resolve_answer(&store, None, &world.teams, Some(&c)).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
}

#[tokio::test]
async fn a_consumer_connection_asks_keycloak_for_no_user() {
    let world = team_world();
    let store = Connections::default();
    let c = caller(MEMBER, Utc::now());
    let k = keycloak();
    let (status, body) = resolve_answer(&store, Some(&k), &world.teams, Some(&c)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        body["error"], "connection_workspace_not_chosen",
        "answered pending, without asking Keycloak for a user: {body}"
    );
}

/// The purge looks at every realm an app may register a client in: the
/// consumer realm and every `tenant-*` and `team-*` realm, and no other
/// (aegis-architecture ITEM-326).
#[test]
fn the_purge_looks_at_the_consumer_tenant_and_team_realms() {
    let names = [
        "tenant-a",
        "team-b",
        "aegis-system",
        "master",
        "zaru-consumer",
    ];
    let names = names.map(str::to_string).to_vec();
    assert_eq!(
        super::purge_realm_names("zaru-consumer", names),
        ["zaru-consumer", "tenant-a", "team-b"]
    );
}

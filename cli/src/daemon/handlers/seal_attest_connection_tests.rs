// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Zaru ADR-0088 O6: a connection's token attests a SEAL session in the
//! connection's workspace with its profile, as an API key does; a new
//! connection attests nothing until its person chooses a workspace (the
//! Update of 2026-12-22); a revoked
//! connection's older token does not attest; Zaru Web's token attests as the
//! person's own session.

use chrono::{Duration, Utc};
use serde_json::json;
use uuid::Uuid;

use aegis_orchestrator_core::domain::seal_session::AttestingCredential;
use aegis_orchestrator_core::infrastructure::repositories::postgres_mcp_connection::{
    ConnectionKind, McpConnectionRow,
};

use super::{attest_answer, connection_attest, ConnectionAttest};
use crate::daemon::handlers::mcp_connections::{pending_sentence, McpConnectionStore};
use crate::daemon::handlers::test_key_workspaces::{own, MEMBER};
use crate::daemon::handlers::test_mcp_connections::{Connections, HeldSessions};
use crate::daemon::handlers::test_support::{consumer, tenant_user};

const CLIENT: &str = "6a1f2c3d-0000-4000-8000-00000000c11e";
const SID: &str = "5b0c6f0e-1111-4222-8333-944455556666";

fn claims(iat: i64) -> serde_json::Value {
    json!({"sub": MEMBER, "azp": CLIENT, "iat": iat, "sid": SID,
        "scope": "openid zaru-mcp offline_access"})
}

/// Keycloak, holding the session `claims` names.
fn keycloak() -> HeldSessions {
    HeldSessions(vec![
        ["zaru-consumer", MEMBER, CLIENT, SID].map(String::from)
    ])
}

#[tokio::test]
async fn a_connection_token_attests_in_the_connections_workspace_with_its_profile() {
    let store = Connections::default();
    let profile = Uuid::new_v4();
    store.rows.lock().unwrap().push(McpConnectionRow {
        id: Uuid::new_v4(),
        user_id: MEMBER.into(),
        realm: "zaru-consumer".into(),
        client_id: CLIENT.into(),
        client_name: "Gemini".into(),
        kind: ConnectionKind::Mcp,
        note: "Gemini, 2026-12-01".into(),
        session_id: None,
        workspace_tenant_id: Some("t-00000000-0000-4000-8000-0000000000aa".into()),
        profile_id: Some(profile),
        created_at: Utc::now() - Duration::hours(1),
        last_used_at: None,
        noticed_at: None,
        revoked_at: None,
    });
    let identity = consumer(MEMBER);
    match connection_attest(
        Some(&store),
        Some(&keycloak()),
        &identity,
        &claims(Utc::now().timestamp()),
    )
    .await
    {
        ConnectionAttest::Caller(caller, credential) => {
            assert_eq!(
                caller.key_workspace.as_deref(),
                Some("t-00000000-0000-4000-8000-0000000000aa")
            );
            assert!(caller.escalation.is_none());
            assert_eq!(caller.identity.sub, MEMBER);
            assert_eq!(
                credential,
                AttestingCredential::ApiKey {
                    profile: Some(profile)
                }
            );
        }
        _ => panic!("a connection's token attests as its connection"),
    }
}

/// Zaru ADR-0088, Update of 2026-12-22: a new client's first call attests
/// nothing, anywhere: it is recorded pending and refused with the sentence
/// naming the client. Once its person chooses a workspace, it attests there.
#[tokio::test]
async fn a_first_call_attests_nothing_until_a_workspace_is_chosen() {
    let store = Connections::default();
    let identity = consumer(MEMBER);
    match connection_attest(
        Some(&store),
        Some(&keycloak()),
        &identity,
        &claims(Utc::now().timestamp()),
    )
    .await
    {
        ConnectionAttest::Pending(sentence) => assert_eq!(sentence, pending_sentence(CLIENT)),
        _ => panic!("a pending connection attests nothing"),
    }
    let id = {
        let rows = store.rows.lock().unwrap();
        assert_eq!(rows.len(), 1);
        assert!(
            rows[0].workspace_tenant_id.is_none(),
            "nothing acts in {}",
            own(MEMBER).as_str()
        );
        rows[0].id
    };
    let team = "t-00000000-0000-4000-8000-0000000000aa";
    store.set_choice(id, MEMBER, team, None).await.unwrap();
    match connection_attest(
        Some(&store),
        Some(&keycloak()),
        &identity,
        &claims(Utc::now().timestamp()),
    )
    .await
    {
        ConnectionAttest::Caller(caller, credential) => {
            assert_eq!(caller.key_workspace.as_deref(), Some(team));
            assert_eq!(credential, AttestingCredential::ApiKey { profile: None });
        }
        _ => panic!("attests where its person chose"),
    }
}

/// Every attest names the tenant its session acts in (SEAT-1's ruling on
/// Zaru ITEM-1306, 2026-12-22).
#[test]
fn the_attest_answer_names_its_tenant() {
    let answer = attest_answer(
        "attested",
        "token",
        "2026-12-22T12:00:00Z",
        "session-1",
        "t-00000000-0000-4000-8000-0000000000aa",
    );
    assert_eq!(answer["tenant"], "t-00000000-0000-4000-8000-0000000000aa");
    assert_eq!(answer["session_id"], "session-1");
    assert_eq!(answer["security_token"], "token");
    assert_eq!(answer["status"], "attested");
}

#[tokio::test]
async fn a_revoked_connections_older_token_does_not_attest() {
    let store = Connections::default();
    let identity = consumer(MEMBER);
    let issued = Utc::now() - Duration::minutes(10);
    let kc = keycloak();
    let token = claims(issued.timestamp());
    let ConnectionAttest::Pending(_) =
        connection_attest(Some(&store), Some(&kc), &identity, &token).await
    else {
        panic!("recorded pending");
    };
    let id = store.rows.lock().unwrap()[0].id;
    store.revoke(id, MEMBER).await.unwrap();
    assert!(matches!(
        connection_attest(Some(&store), Some(&kc), &identity, &token).await,
        ConnectionAttest::Refused
    ));
    assert!(matches!(
        connection_attest(None, None, &identity, &claims(Utc::now().timestamp())).await,
        ConnectionAttest::Refused
    ));
}

/// A connection's token attests on a session Keycloak holds for its person
/// and client, and on no other; nor when Keycloak cannot be asked.
#[tokio::test]
async fn a_connection_token_attests_only_on_a_session_keycloak_holds() {
    let store = Connections::default();
    let identity = consumer(MEMBER);
    let token = claims(Utc::now().timestamp());
    let none = HeldSessions::default();
    let theirs = HeldSessions(vec![
        ["zaru-consumer", "other", CLIENT, SID].map(String::from)
    ]);
    for kc in [&none, &theirs] {
        assert!(matches!(
            connection_attest(Some(&store), Some(kc), &identity, &token).await,
            ConnectionAttest::Refused
        ));
    }
    assert!(matches!(
        connection_attest(Some(&store), None, &identity, &token).await,
        ConnectionAttest::Refused
    ));
    // This Keycloak answers nothing about a realm's users.
    let person = tenant_user("realm-person", "t-00000000-0000-4000-8000-0000000000bb");
    let theirs = json!({"sub": "realm-person", "azp": CLIENT, "sid": SID,
        "iat": Utc::now().timestamp(), "scope": "zaru-mcp"});
    assert!(matches!(
        connection_attest(Some(&store), Some(&none), &person, &theirs).await,
        ConnectionAttest::Unconfirmed
    ));
    assert!(store.rows.lock().unwrap().is_empty(), "none recorded");
    assert!(matches!(
        connection_attest(Some(&store), Some(&keycloak()), &identity, &token).await,
        ConnectionAttest::Pending(_)
    ));
}

/// A connection whose record cannot be read attests nothing: it is not taken
/// for one that no key's scopes bound.
#[tokio::test]
async fn a_connection_whose_record_cannot_be_read_does_not_attest() {
    let store = Connections::default();
    store
        .unreadable
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(
        connection_attest(
            Some(&store),
            None,
            &consumer(MEMBER),
            &claims(Utc::now().timestamp())
        )
        .await,
        ConnectionAttest::Refused
    ));
}

#[tokio::test]
async fn zaru_webs_token_is_no_connection() {
    let store = Connections::default();
    let identity = consumer(MEMBER);
    let web =
        json!({"sub": MEMBER, "azp": "zaru-client", "iat": 1, "scope": "openid agent:execute"});
    assert!(matches!(
        connection_attest(Some(&store), None, &identity, &web).await,
        ConnectionAttest::NotAConnection
    ));
    assert!(store.rows.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_realm_users_connection_whose_membership_is_unconfirmed_does_not_attest() {
    let store = Connections::default();
    let identity = tenant_user("realm-person", "t-00000000-0000-4000-8000-0000000000bb");
    let claims = json!({"sub": "realm-person", "azp": CLIENT,
        "iat": Utc::now().timestamp(), "scope": "zaru-mcp"});
    assert!(matches!(
        connection_attest(Some(&store), None, &identity, &claims).await,
        ConnectionAttest::Refused
    ));
}

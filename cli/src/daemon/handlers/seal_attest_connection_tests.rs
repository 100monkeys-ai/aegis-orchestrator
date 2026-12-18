// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Zaru ADR-0088 O6: a connection's token attests a SEAL session in the
//! connection's workspace with its profile, as an API key does; a revoked
//! connection's older token does not attest; Zaru Web's token attests as the
//! person's own session.

use chrono::{Duration, Utc};
use serde_json::json;
use uuid::Uuid;

use aegis_orchestrator_core::domain::seal_session::AttestingCredential;
use aegis_orchestrator_core::infrastructure::repositories::postgres_mcp_connection::{
    ConnectionKind, McpConnectionRow,
};

use super::{connection_attest, ConnectionAttest};
use crate::daemon::handlers::mcp_connections::McpConnectionStore;
use crate::daemon::handlers::test_key_workspaces::{own, MEMBER};
use crate::daemon::handlers::test_mcp_connections::Connections;
use crate::daemon::handlers::test_support::{consumer, tenant_user};

const CLIENT: &str = "6a1f2c3d-0000-4000-8000-00000000c11e";

fn claims(iat: i64) -> serde_json::Value {
    json!({"sub": MEMBER, "azp": CLIENT, "iat": iat, "scope": "openid zaru-mcp offline_access"})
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
        None,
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

#[tokio::test]
async fn a_first_call_attests_in_personal_with_no_profile() {
    let store = Connections::default();
    let identity = consumer(MEMBER);
    match connection_attest(
        Some(&store),
        None,
        &identity,
        &claims(Utc::now().timestamp()),
    )
    .await
    {
        ConnectionAttest::Caller(caller, credential) => {
            assert_eq!(caller.key_workspace.as_deref(), Some(own(MEMBER).as_str()));
            assert_eq!(credential, AttestingCredential::ApiKey { profile: None });
        }
        _ => panic!("recorded and attested"),
    }
}

#[tokio::test]
async fn a_revoked_connections_older_token_does_not_attest() {
    let store = Connections::default();
    let identity = consumer(MEMBER);
    let issued = Utc::now() - Duration::minutes(10);
    let ConnectionAttest::Caller(..) =
        connection_attest(Some(&store), None, &identity, &claims(issued.timestamp())).await
    else {
        panic!("recorded");
    };
    let id = store.rows.lock().unwrap()[0].id;
    store.revoke(id, MEMBER).await.unwrap();
    assert!(matches!(
        connection_attest(Some(&store), None, &identity, &claims(issued.timestamp())).await,
        ConnectionAttest::Refused
    ));
    assert!(matches!(
        connection_attest(None, None, &identity, &claims(Utc::now().timestamp())).await,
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

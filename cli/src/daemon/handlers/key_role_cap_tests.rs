// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A key never carries more than its creator's role grants (AEGIS DEC-93
//! SD8; ITEM-8). The cap was a fixed list of admin-only scopes, so an
//! `aegis:readonly` operator could still mint a key with write scopes, and a
//! scope outside the catalog was stored as given. The list answer names what
//! the caller may put on a key, so the Zaru form offers only that.

use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use aegis_orchestrator_core::domain::iam::{AegisRole, IdentityKind, UserIdentity};

use super::{checked_key_grant, key_grant, list_answer, SCOPES_REFUSAL, SCOPE_CATALOG};
use crate::daemon::handlers::test_key_workspaces::{Keys, MEMBER};
use crate::daemon::handlers::test_support::consumer;

fn operator(role: AegisRole) -> UserIdentity {
    UserIdentity {
        sub: "op-1".to_string(),
        realm_slug: "aegis-system".to_string(),
        email: None,
        email_verified: false,
        name: None,
        identity_kind: IdentityKind::Operator { aegis_role: role },
    }
}

fn in_30_days() -> Option<DateTime<Utc>> {
    Some(Utc::now() + chrono::Duration::days(30))
}

fn scopes(list: &[&str]) -> Vec<String> {
    list.iter().map(|scope| scope.to_string()).collect()
}

/// The scopes a list answer offers for a new key.
fn offered(listed: &Value) -> Vec<String> {
    serde_json::from_value(listed["key_grant"]["scopes"].clone())
        .unwrap_or_else(|e| panic!("key_grant.scopes is not a list of scopes ({e}): {listed}"))
}

/// `aegis:readonly` is view-only access to all surfaces: its key carries
/// read, list, logs and stream scopes, and nothing that changes anything.
#[test]
fn a_readonly_operators_key_carries_view_scopes_only() {
    let readonly = operator(AegisRole::Readonly);
    for scope in [
        "agent:deploy",
        "agent:execute",
        "workflow:run",
        "secret:write",
        "key:create",
    ] {
        let (status, body) =
            checked_key_grant(&readonly, in_30_days(), &scopes(&["agent:read", scope]))
                .expect_err("a readonly operator's key with a write scope is refused");
        assert_eq!(status, StatusCode::BAD_REQUEST, "{scope}: {body}");
        assert_eq!(body["error"], SCOPES_REFUSAL, "{scope}: {body}");
        assert_eq!(body["scopes"], json!([scope]), "{scope}: {body}");
    }
    let views = scopes(&[
        "agent:read",
        "workflow:list",
        "execution:logs",
        "execution:stream",
    ]);
    checked_key_grant(&readonly, in_30_days(), &views)
        .expect("a readonly operator's view scopes are kept");
}

/// `aegis:operator` deploys and runs, but holds no admin-only action.
#[test]
fn an_operators_key_carries_its_roles_scopes_and_no_admin_scope() {
    let op = operator(AegisRole::Operator);
    checked_key_grant(
        &op,
        in_30_days(),
        &scopes(&["agent:deploy", "workflow:run", "secret:write"]),
    )
    .expect("an operator's own scopes are kept");
    let (status, body) = checked_key_grant(
        &op,
        in_30_days(),
        &scopes(&["agent:deploy", "node:register"]),
    )
    .expect_err("an operator's key with an admin-only scope is refused");
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["scopes"], json!(["node:register"]), "{body}");
}

/// A scope outside DEC-93 SD8's catalog is no role's grant: a non-admin's
/// key never carries one, a role name least of all.
#[test]
fn a_non_admins_key_carries_no_scope_outside_the_catalog() {
    for identity in [consumer(MEMBER), operator(AegisRole::Operator)] {
        for scope in ["aegis:admin", "agent:everything", "*"] {
            let (status, body) =
                checked_key_grant(&identity, in_30_days(), &scopes(&["agent:read", scope]))
                    .expect_err("a scope outside the catalog is refused");
            assert_eq!(status, StatusCode::BAD_REQUEST, "{scope}: {body}");
            assert_eq!(body["error"], SCOPES_REFUSAL, "{scope}: {body}");
            assert_eq!(body["scopes"], json!([scope]), "{scope}: {body}");
        }
    }
}

/// A person makes a key with each scope of the areas nothing holds to one
/// yet (aa ITEM-418), and their list answer offers it; a view-only operator
/// is offered those that read.
#[test]
fn a_person_may_put_each_scope_of_an_area_left_out_on_a_key() {
    let person = consumer(MEMBER);
    let offers = |identity: &UserIdentity, scope: &str| {
        key_grant(identity)["scopes"]
            .as_array()
            .is_some_and(|list| list.contains(&json!(scope)))
    };
    for scope in [
        "machine:read",
        "machine:write",
        "machine:run",
        "host_state:read",
        "host_state:write",
        "host_state:apply",
        "provider_state:read",
        "provider_state:write",
        "provider_state:apply",
        "file:read",
        "file:write",
        "git:read",
        "git:write",
        "script:read",
        "script:write",
        "script:run",
        "environment:read",
        "environment:write",
        "publish:read",
        "publish:write",
        "workload_identity:read",
        "workload_identity:write",
        "connection:read",
        "connection:write",
    ] {
        checked_key_grant(&person, in_30_days(), &scopes(&[scope]))
            .unwrap_or_else(|(_, body)| panic!("{scope}: {body}"));
        assert!(offers(&person, scope), "{scope}");
        assert_eq!(
            offers(&operator(AegisRole::Readonly), scope),
            scope.ends_with(":read"),
            "{scope}"
        );
    }
}

/// Every scope a tool asks of a key is one a person may put on a key: a
/// scope missing here would close its tools to every person's key.
#[test]
fn every_scope_a_tool_asks_for_may_be_put_on_a_persons_key() {
    use aegis_orchestrator_core::domain::api_scope::{ApiScope, ToolScope};
    use aegis_orchestrator_core::infrastructure::tool_router::ToolRouter;

    let granted = key_grant(&consumer(MEMBER));
    let mut asked = 0;
    for tool in ToolRouter::builtin_dispatchers() {
        let ToolScope::Needs(needs) = ApiScope::of_tool(&tool.name) else {
            continue;
        };
        for scope in needs {
            asked += 1;
            let scope = scope.as_str();
            assert!(SCOPE_CATALOG.contains(&scope), "{}: {scope}", tool.name);
            assert!(
                granted["scopes"]
                    .as_array()
                    .is_some_and(|list| list.contains(&json!(scope))),
                "{}: {scope} is not granted: {granted}",
                tool.name
            );
        }
    }
    assert!(asked > 0);
}

/// `GET /v1/api-keys` answers `key_grant`: the scopes the caller may put on
/// a key and whether it may make one without an expiry, which the Zaru form
/// offers and nothing more.
#[tokio::test]
async fn the_list_answer_names_what_the_caller_may_put_on_a_key() {
    let keys = Keys::default();

    let (status, listed) = list_answer(&keys, None, &operator(AegisRole::Readonly)).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let readonly = offered(&listed);
    assert!(readonly.contains(&"agent:read".to_string()), "{listed}");
    assert!(!readonly.contains(&"agent:deploy".to_string()), "{listed}");
    assert_eq!(
        listed["key_grant"]["without_expiry"],
        json!(false),
        "{listed}"
    );

    let (_, listed) = list_answer(&keys, None, &consumer(MEMBER)).await;
    let person = offered(&listed);
    assert!(person.contains(&"agent:deploy".to_string()), "{listed}");
    assert!(!person.contains(&"node:register".to_string()), "{listed}");
    assert_eq!(
        listed["key_grant"]["without_expiry"],
        json!(false),
        "{listed}"
    );

    let (_, listed) = list_answer(&keys, None, &operator(AegisRole::Admin)).await;
    assert!(
        offered(&listed).contains(&"node:register".to_string()),
        "{listed}"
    );
    assert_eq!(
        listed["key_grant"]["without_expiry"],
        json!(true),
        "{listed}"
    );
}

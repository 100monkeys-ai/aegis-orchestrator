// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! An API key's selected workspace on the key routes (AEGIS ADR-093's and
//! ADR-111's entries of 2026-12-07; Zaru ADR-0071's Update of the same
//! date). A key is created in the request's workspace, or one its owner
//! names that they belong to; the owner changes it, which clears the
//! profile unless one of the new workspace is named with it; a key's
//! profile is always one of its workspace's; an operator's key keeps its
//! own; each change is published; the validation answer names the
//! workspace and refuses a key whose owner left it.

use axum::http::StatusCode;
use serde_json::{json, Value};
use uuid::Uuid;

use aegis_orchestrator_core::domain::events::IamEvent;
use aegis_orchestrator_core::infrastructure::event_bus::DomainEvent;
use aegis_orchestrator_core::infrastructure::repositories::postgres_api_key::ApiKeyRow;

use super::{
    create_answer, list_answer, update_answer, validate_answer, CreateApiKeyRequest,
    PROFILE_REFUSAL, WORKSPACE_FIXED, WORKSPACE_REFUSAL,
};
use crate::daemon::api_key_identity::test_keys::{key_row, KeyTable};
use crate::daemon::handlers::test_key_workspaces::{
    own, team_world, Keys, TeamWorld, WorkspaceProfiles, FORMER, MEMBER,
};
use crate::daemon::handlers::test_support::consumer;

/// `MEMBER`'s profile "Personal mail" in their own workspace and "Team
/// GitHub" in `Platform`.
struct Profiles {
    store: WorkspaceProfiles,
    personal: Uuid,
    team: Uuid,
}

fn profiles(world: &TeamWorld) -> Profiles {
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
    Profiles {
        store,
        personal,
        team,
    }
}

/// A key request with an expiry: a key without one is an `aegis:admin`'s
/// alone, and these tests are about the workspace.
fn request(body: Value) -> CreateApiKeyRequest {
    let mut base = json!({
        "name": "ci",
        "scopes": [],
        "expires_at": "2099-01-01T00:00:00Z",
    });
    base.as_object_mut()
        .unwrap()
        .extend(body.as_object().unwrap().clone());
    serde_json::from_value(base).unwrap()
}

/// A key of `MEMBER` stored in `workspace`, with `profile`.
fn stored(keys: &Keys, workspace: &str, profile: Option<Uuid>) -> Uuid {
    let row = ApiKeyRow {
        workspace_tenant_id: workspace.to_string(),
        profile_id: profile,
        ..key_row("aegis_member_key", MEMBER, own(MEMBER).as_str(), None)
    };
    let id = row.id;
    keys.0.lock().unwrap().push(row);
    id
}

fn row(keys: &Keys, id: Uuid) -> ApiKeyRow {
    keys.0
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.id == id)
        .cloned()
        .unwrap()
}

/// A key created while the person acts in a team workspace acts in that
/// team; one created with a team named acts there; both are listed with
/// their workspace and with the profile of that workspace by name.
#[tokio::test]
async fn a_key_is_created_in_the_requests_workspace_or_the_one_named_and_listed_with_it() {
    let world = team_world();
    let p = profiles(&world);
    let keys = Keys::default();
    let member = consumer(MEMBER);
    let team = world.platform.tenant_id.clone();

    let (status, made) = create_answer(
        &keys,
        Some(&p.store),
        &world.teams,
        &member,
        &team,
        request(json!({"profile": p.team})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    assert_eq!(made["workspace"], json!(team.as_str()), "{made}");
    assert_eq!(made["profile_name"], json!("Team GitHub"), "{made}");

    let (status, named) = create_answer(
        &keys,
        Some(&p.store),
        &world.teams,
        &member,
        &own(MEMBER),
        request(json!({"workspace": team.as_str()})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{named}");
    assert_eq!(named["workspace"], json!(team.as_str()), "{named}");

    let (_, listed) = list_answer(&keys, Some(&p.store), &member).await;
    assert_eq!(
        listed["personal_workspace"],
        json!(own(MEMBER).as_str()),
        "{listed}"
    );
    let listed = listed["api_keys"].as_array().unwrap().clone();
    assert_eq!(listed.len(), 2);
    assert!(
        listed
            .iter()
            .all(|k| k["workspace"] == json!(team.as_str())),
        "{listed:?}"
    );
    assert!(
        listed
            .iter()
            .any(|k| k["profile_name"] == json!("Team GitHub")),
        "the team profile was not named in the team workspace: {listed:?}"
    );
    assert_eq!(
        keys.0.lock().unwrap()[0].tenant_id,
        own(MEMBER).as_str(),
        "the home tenant is the owner's own"
    );
}

/// A key is never created in a workspace its owner is not a member of.
#[tokio::test]
async fn a_key_is_never_created_in_a_workspace_you_are_not_a_member_of() {
    let world = team_world();
    let p = profiles(&world);
    let keys = Keys::default();
    for workspace in [world.elsewhere.tenant_id.as_str(), "not-a-workspace"] {
        let (status, refused) = create_answer(
            &keys,
            Some(&p.store),
            &world.teams,
            &consumer(MEMBER),
            &own(MEMBER),
            request(json!({"workspace": workspace})),
        )
        .await;
        assert_eq!(
            (status, refused["error"].clone()),
            (StatusCode::BAD_REQUEST, json!(WORKSPACE_REFUSAL)),
            "{workspace}"
        );
    }
    assert!(keys.0.lock().unwrap().is_empty(), "nothing stored");
}

/// Changing a key's workspace with no profile named clears its profile,
/// answers the key as listed, and is published with what changed.
#[tokio::test]
async fn changing_the_workspace_clears_the_profile_and_the_change_is_published() {
    let world = team_world();
    let p = profiles(&world);
    let keys = Keys::default();
    let id = stored(&keys, own(MEMBER).as_str(), Some(p.personal));
    let mut events = world.bus.subscribe();
    let team = world.platform.tenant_id.as_str().to_string();

    let (status, changed) = update_answer(
        &keys,
        Some(&p.store),
        &world.teams,
        &consumer(MEMBER),
        id,
        json!({"workspace": team}),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(changed["workspace"], json!(team), "{changed}");
    assert!(
        changed["profile"].is_null(),
        "the profile was kept: {changed}"
    );
    let after = row(&keys, id);
    assert_eq!(
        (after.workspace_tenant_id.as_str(), after.profile_id),
        (team.as_str(), None)
    );
    match events.try_recv() {
        Ok(DomainEvent::Iam(IamEvent::ApiKeyChanged {
            key_id,
            user_id,
            from_workspace,
            to_workspace,
            from_profile,
            to_profile,
            ..
        })) => {
            assert_eq!(key_id, id);
            assert_eq!(user_id, MEMBER);
            assert_eq!(from_workspace, own(MEMBER).as_str());
            assert_eq!(to_workspace, team);
            assert_eq!((from_profile, to_profile), (Some(p.personal), None));
        }
        other => panic!("the change was not published: {other:?}"),
    }
}

/// A profile named with a new workspace must be one of that workspace's;
/// a profile named alone must be one of the key's workspace's.
#[tokio::test]
async fn a_keys_profile_is_always_one_of_its_workspaces() {
    let world = team_world();
    let p = profiles(&world);
    let keys = Keys::default();
    let id = stored(&keys, own(MEMBER).as_str(), None);
    let team = world.platform.tenant_id.as_str().to_string();
    let member = consumer(MEMBER);

    let (status, refused) = update_answer(
        &keys,
        Some(&p.store),
        &world.teams,
        &member,
        id,
        json!({"workspace": team, "profile": p.personal}),
    )
    .await;
    assert_eq!(
        (status, refused["error"].clone()),
        (StatusCode::BAD_REQUEST, json!(PROFILE_REFUSAL))
    );
    assert_eq!(
        row(&keys, id).workspace_tenant_id,
        own(MEMBER).as_str(),
        "nothing changed"
    );

    let (status, set) = update_answer(
        &keys,
        Some(&p.store),
        &world.teams,
        &member,
        id,
        json!({"workspace": team, "profile": p.team}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{set}");
    assert_eq!(
        (set["workspace"].clone(), set["profile"].clone()),
        (json!(team), json!(p.team))
    );
    assert_eq!(set["profile_name"], json!("Team GitHub"));

    let (status, refused) = update_answer(
        &keys,
        Some(&p.store),
        &world.teams,
        &member,
        id,
        json!({"profile": p.personal}),
    )
    .await;
    assert_eq!(
        (status, refused["error"].clone()),
        (StatusCode::BAD_REQUEST, json!(PROFILE_REFUSAL))
    );
    assert_eq!(row(&keys, id).profile_id, Some(p.team), "nothing changed");
}

/// A key is never moved into a workspace its owner is not a member of, nor
/// one they left.
#[tokio::test]
async fn a_key_is_never_moved_into_a_workspace_you_are_not_a_member_of() {
    let world = team_world();
    let p = profiles(&world);
    let keys = Keys::default();
    let former_key = key_row("aegis_former_key", FORMER, own(FORMER).as_str(), None);
    let former_id = former_key.id;
    keys.0.lock().unwrap().push(former_key);
    let id = stored(&keys, own(MEMBER).as_str(), None);

    for (who, key, body) in [
        (
            MEMBER,
            id,
            json!({"workspace": world.elsewhere.tenant_id.as_str()}),
        ),
        (MEMBER, id, json!({"workspace": 7})),
        (
            FORMER,
            former_id,
            json!({"workspace": world.platform.tenant_id.as_str()}),
        ),
    ] {
        let (status, refused) = update_answer(
            &keys,
            Some(&p.store),
            &world.teams,
            &consumer(who),
            key,
            body.clone(),
        )
        .await;
        assert_eq!(
            (status, refused["error"].clone()),
            (StatusCode::BAD_REQUEST, json!(WORKSPACE_REFUSAL)),
            "{who} {body}"
        );
    }
    assert_eq!(row(&keys, id).workspace_tenant_id, own(MEMBER).as_str());
    assert_eq!(
        row(&keys, former_id).workspace_tenant_id,
        own(FORMER).as_str()
    );
}

/// A key created by an operator keeps its own workspace.
#[tokio::test]
async fn an_operator_keys_workspace_is_fixed() {
    let world = team_world();
    let p = profiles(&world);
    let keys = Keys::default();
    let operator_key = key_row(
        "aegis_operator_key",
        MEMBER,
        own(MEMBER).as_str(),
        Some("aegis:operator"),
    );
    let id = operator_key.id;
    keys.0.lock().unwrap().push(operator_key);

    let (status, refused) = update_answer(
        &keys,
        Some(&p.store),
        &world.teams,
        &consumer(MEMBER),
        id,
        json!({"workspace": world.platform.tenant_id.as_str()}),
    )
    .await;
    assert_eq!(
        (status, refused["error"].clone()),
        (StatusCode::BAD_REQUEST, json!(WORKSPACE_FIXED))
    );
    assert_eq!(row(&keys, id).workspace_tenant_id, own(MEMBER).as_str());
}

/// The validation answer names the key's workspace; a key whose owner is
/// no longer a member of its team workspace is refused, with a sentence
/// naming the team, never answered in another workspace.
#[tokio::test]
async fn the_validation_answer_names_the_workspace_and_refuses_a_key_whose_owner_left_it() {
    let world = team_world();
    let team = world.platform.tenant_id.as_str().to_string();
    let member_key = ApiKeyRow {
        workspace_tenant_id: team.clone(),
        ..key_row("aegis_member", MEMBER, own(MEMBER).as_str(), None)
    };
    let former_key = ApiKeyRow {
        workspace_tenant_id: team.clone(),
        ..key_row("aegis_former", FORMER, own(FORMER).as_str(), None)
    };
    let table = KeyTable {
        rows: vec![member_key, former_key],
        escalations: None,
    };

    let (status, body) = validate_answer(Some(&table), Some(&world.teams), "aegis_member").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["workspace"], json!(team), "{body}");
    assert_eq!(body["tenant_id"], json!(own(MEMBER).as_str()), "{body}");

    let (status, body) = validate_answer(Some(&table), Some(&world.teams), "aegis_former").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], json!("key_workspace_not_member"), "{body}");
    let message = body["message"].as_str().unwrap();
    assert!(message.contains("the team workspace Platform"), "{message}");
    assert!(body.get("workspace").is_none(), "{body}");
}

/// Migration 073 sets every key stored before it to act in its own tenant,
/// the one it acted in until now, and drops nothing.
#[test]
fn the_migration_keeps_every_existing_key_in_its_own_tenant_and_drops_nothing() {
    let sql = include_str!("../../../migrations/073_api_key_workspace.sql");
    let statements: String = sql
        .lines()
        .filter(|l| !l.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n")
        .to_uppercase();
    assert!(
        statements.contains(
            "UPDATE API_KEYS SET WORKSPACE_TENANT_ID = TENANT_ID WHERE WORKSPACE_TENANT_ID IS NULL"
        ),
        "{statements}"
    );
    assert!(
        statements.contains("ALTER COLUMN WORKSPACE_TENANT_ID SET NOT NULL"),
        "{statements}"
    );
    assert!(!statements.contains("DROP"), "{statements}");
}

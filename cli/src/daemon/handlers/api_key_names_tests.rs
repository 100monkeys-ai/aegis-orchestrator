// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! An API key's name says what the key is for: it is required, never
//! blank, and its owner renames it.

use axum::http::StatusCode;
use serde_json::{json, Value};
use uuid::Uuid;

use aegis_orchestrator_core::infrastructure::repositories::postgres_api_key::ApiKeyRow;

use super::{create_answer, list_answer, update_answer, CreateApiKeyRequest};
use crate::daemon::api_key_identity::test_keys::key_row;
use crate::daemon::handlers::test_key_workspaces::{own, team_world, Keys, MEMBER};
use crate::daemon::handlers::test_support::consumer;

/// A key request with an expiry: a key without one is an `aegis:admin`'s
/// alone, and these tests are about the name.
fn request(name: &str) -> CreateApiKeyRequest {
    serde_json::from_value(json!({
        "name": name,
        "scopes": [],
        "expires_at": "2099-01-01T00:00:00Z",
    }))
    .unwrap()
}

fn stored(keys: &Keys) -> Uuid {
    let row = key_row("aegis_member_key", MEMBER, own(MEMBER).as_str(), None);
    let id = row.id;
    keys.0.lock().unwrap().push(row);
    id
}

fn name_of(keys: &Keys, id: Uuid) -> String {
    let rows = keys.0.lock().unwrap();
    rows.iter()
        .find(|r: &&ApiKeyRow| r.id == id)
        .unwrap()
        .name
        .clone()
}

#[tokio::test]
async fn a_blank_name_is_refused_and_a_name_is_kept_trimmed() {
    let world = team_world();
    let keys = Keys::default();
    let member = consumer(MEMBER);
    for blank in ["", "   ", "\t\n"] {
        let (status, body) = create_answer(
            &keys,
            None,
            &world.teams,
            &member,
            &own(MEMBER),
            request(blank),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{blank:?}: {body}");
    }
    assert!(
        keys.0.lock().unwrap().is_empty(),
        "a blank-named key was made"
    );

    let (status, made) = create_answer(
        &keys,
        None,
        &world.teams,
        &member,
        &own(MEMBER),
        request("  aegis CLI on build-01  "),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    assert_eq!(made["name"], json!("aegis CLI on build-01"), "{made}");
}

#[tokio::test]
async fn the_owner_renames_a_key_and_a_blank_name_changes_nothing() {
    let world = team_world();
    let keys = Keys::default();
    let member = consumer(MEMBER);
    let id = stored(&keys);

    let (status, renamed) = update_answer(
        &keys,
        None,
        &world.teams,
        &member,
        id,
        json!({"name": " nightly deploys "}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{renamed}");
    assert_eq!(renamed["name"], json!("nightly deploys"), "{renamed}");
    assert_eq!(name_of(&keys, id), "nightly deploys");

    let (status, refused) = update_answer(
        &keys,
        None,
        &world.teams,
        &member,
        id,
        json!({"name": "  "}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert_eq!(name_of(&keys, id), "nightly deploys");

    let (_, listed) = list_answer(&keys, None, &member).await;
    let listed: &Vec<Value> = listed["api_keys"].as_array().unwrap();
    assert_eq!(listed[0]["name"], json!("nightly deploys"));
}

#[tokio::test]
async fn another_persons_key_is_not_renamed() {
    let world = team_world();
    let keys = Keys::default();
    let id = stored(&keys);
    let (status, body) = update_answer(
        &keys,
        None,
        &world.teams,
        &consumer("someone-else"),
        id,
        json!({"name": "mine now"}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(name_of(&keys, id), "mcp");
}

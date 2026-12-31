// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The platform's GitHub registration (AEGIS ADR-157, the Update of
//! 2026-12-30) as its migration seeds it, read from the migration's text, so
//! no database is needed. `provider_registration_store.rs` reads the row.
//!
//! A migration is not checked when it is stored, as a workspace's
//! registration is, so these tests make the same checks: the registration has
//! no problem, and every operation it names is one of the API declared to the
//! gateway. They also hold what a state may never do through it.

use aegis_orchestrator_core::domain::provider_api::{
    ApiDescription, ApiOperation, ApiOwner, APP_CONNECTION,
};
use aegis_orchestrator_core::domain::provider_registration::{
    KindVia, ProviderCall, ProviderRegistrationSpec, ToolConverge,
};
use aegis_orchestrator_core::domain::provider_state::ProviderStateManifest;
use serde_json::{json, Value};

const MIGRATION: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/migrations/181_github_provider_registration.sql"
);

fn registration() -> ProviderRegistrationSpec {
    let sql = std::fs::read_to_string(MIGRATION).expect("the migration that seeds GitHub");
    let (_, rest) = sql.split_once("'[").expect("where the kinds begin");
    let (kinds, _) = rest.split_once("]'::jsonb").expect("where they end");
    let kinds: Value = serde_json::from_str(&format!("[{kinds}]")).expect("kinds as JSON");
    serde_json::from_value(json!({
        "name": "github", "connection": APP_CONNECTION, "rights": rights(), "kinds": kinds,
    }))
    .expect("a registration")
}

/// What the App's token is asked for, as the migration seeds it.
fn rights() -> Value {
    let sql = std::fs::read_to_string(MIGRATION).expect("the migration that seeds GitHub");
    let (_, rest) = sql.split_once("'{").expect("where the rights begin");
    let (rights, _) = rest.split_once("}'::jsonb").expect("where they end");
    serde_json::from_str(&format!("{{{rights}}}")).expect("rights as JSON")
}

/// The API text the gateway is given. The text itself belongs to the
/// deployment, and this is a copy of it.
const TEXT: &str = include_str!("data/github-1.yaml");

/// The SHA-256 of that text. `aegis-platform-deployment` holds its file to the
/// same value (`tests/test-seal-gateway-apis.sh`), so a text changed in one of
/// the two trees fails there until the other has it too.
const TEXT_SHA256: &str = "929a0d4fcbd9e07ad37678e1ecf04750dfeac497688e190c8dff99025a2255dd";

#[test]
fn the_api_text_is_the_one_the_deployment_gives_the_gateway() {
    use sha2::{Digest, Sha256};
    assert_eq!(hex::encode(Sha256::digest(TEXT)), TEXT_SHA256);
}

/// The id the gateway stores that text under. `aegis-platform-deployment`
/// gives it in `seal-gateway-config.yaml` and holds it to the same value
/// (`tests/test-seal-gateway-apis.sh`). With another id here every plan is
/// refused, because the gateway has no such API.
const API_ID: &str = "3d8c1f5e-7a42-4b96-8e0d-52c6f1a97b34";

#[test]
fn each_kind_names_the_api_by_the_id_the_gateway_is_given() {
    for kind in registration().kinds {
        let api = kind.api().map(|id| id.to_string());
        assert_eq!(api.as_deref(), Some(API_ID), "{}", kind.kind);
    }
}

/// The operations of that text, as the gateway describes them.
fn api() -> ApiDescription {
    let text: Value = serde_yaml::from_str(TEXT).expect("the text as YAML");
    let mut operations = Vec::new();
    for (path, methods) in text["paths"].as_object().expect("its paths") {
        for (method, operation) in methods.as_object().expect("their methods") {
            operations.push(ApiOperation {
                id: operation["operationId"].as_str().expect("a name").into(),
                method: method.to_uppercase(),
                path_parameters: path
                    .split('/')
                    .filter_map(|part| part.strip_prefix('{')?.strip_suffix('}'))
                    .map(str::to_string)
                    .collect(),
            });
        }
    }
    ApiDescription {
        provider: Some(APP_CONNECTION.into()),
        operations,
    }
}

/// One resource of `kind` with `fields`, as a plan would look it up.
fn resource(kind: &str, fields: &str) -> Result<ToolConverge, Vec<String>> {
    let registration = registration();
    let yaml = format!(
        "apiVersion: 100monkeys.ai/v1\nkind: ProviderState\nmetadata: {{ name: s }}\nspec:\n  provider: github\n  resources:\n    - {{ id: r, kind: {kind}, {fields} }}\n"
    );
    let state = ProviderStateManifest::parse(&yaml, Some(&registration))?;
    match state.calls(&registration, true).remove(0).1 {
        ProviderCall::Converge(converge) => Ok(converge),
        other => panic!("expected a converge call, got {other:?}"),
    }
}

fn refused(kind: &str, fields: &str, needle: &str) {
    let problems = resource(kind, fields).expect_err(fields);
    assert!(
        problems.iter().any(|p| p.contains(needle)),
        "{kind} {fields}: {problems:?}"
    );
}

#[test]
fn the_seeded_registration_would_be_accepted_if_it_were_stored() {
    let registration = registration();
    let none = Vec::<String>::new();
    assert_eq!(registration.problems(), none);
    assert_eq!(registration.owner_problems(ApiOwner::Platform), none);
    let kinds: Vec<&str> = registration.kinds.iter().map(|k| k.kind.as_str()).collect();
    // Rights belong to the whole registration, so a kind that needs more than
    // these is registered apart.
    assert_eq!(kinds, ["runner_group"]);
    for kind in &registration.kinds {
        assert_eq!(kind.operation_problems(&api()), none, "{}", kind.kind);
    }
}

/// Every token of this registration carries these rights, so they are those of
/// runner groups and no more. GitHub also refuses a token whole when it is
/// asked for with a right the App does not hold.
#[test]
fn a_token_is_asked_for_with_the_rights_of_runner_groups_alone() {
    assert_eq!(
        rights(),
        json!({
            "read": { "organization_self_hosted_runners": "read", "metadata": "read" },
            "write": { "organization_self_hosted_runners": "write", "metadata": "read" },
        })
    );
}

/// A runner group belongs to the organisation and stands in no repository, so
/// its kind says that. A kind that says nothing of it is refused.
#[test]
fn each_kind_says_that_its_objects_stand_in_no_repository() {
    for kind in registration().kinds {
        let KindVia::Tools {
            repository,
            no_repository,
            ..
        } = &kind.via
        else {
            panic!("{} is not mapped to operations", kind.kind);
        };
        assert_eq!(repository, &None, "{}", kind.kind);
        assert!(no_repository, "{}", kind.kind);
    }
}

/// GitHub says beside each list of groups and of repositories how many entries
/// the whole list has, and a list with another number changes nothing.
#[test]
fn each_list_is_compared_with_the_count_beside_it() {
    for kind in registration().kinds {
        let KindVia::Tools { pages, .. } = &kind.via else {
            panic!("{} is not mapped to operations", kind.kind);
        };
        let total = pages.as_ref().and_then(|pages| pages.total.as_deref());
        assert_eq!(total, Some("total_count"), "{}", kind.kind);
    }
}

/// Removing a group weakens a protection, so a person does it.
#[test]
fn nothing_is_deleted() {
    for kind in registration().kinds {
        let KindVia::Tools { delete, .. } = &kind.via else {
            panic!("{} is not mapped to operations", kind.kind);
        };
        assert_eq!(delete, &None, "{}", kind.kind);
    }
}

const GROUP: &str = "org: acme, name: deploy";
const WORKFLOWS: &str = "workflows: ['acme/web/.github/workflows/deploy.yml@refs/heads/main']";

#[test]
fn a_runner_group_is_always_limited_to_repositories_and_workflows() {
    let whole = format!("{GROUP}, {WORKFLOWS}, repositories: [web, docs]");
    let converge = resource("runner_group", &whole).expect("valid");
    assert_eq!(
        converge.declared,
        json!({
            "name": "deploy",
            "visibility": "selected",
            "allows_public_repositories": false,
            "restricted_to_workflows": true,
            "selected_workflows": ["acme/web/.github/workflows/deploy.yml@refs/heads/main"],
        })
    );
    let set = &converge.lists.sets[0];
    assert_eq!(set.names, ["web", "docs"]);
    // A group is made with its repositories, so it is never there without.
    assert!(set.rule.in_create);

    refused(
        "runner_group",
        &format!("{GROUP}, {WORKFLOWS}"),
        "needs repositories",
    );
    refused(
        "runner_group",
        &format!("{GROUP}, repositories: [web]"),
        "needs workflows",
    );
    for (more, needle) in [
        ("visibility: all", "visibility is not a field"),
        (
            "allows_public_repositories: true",
            "allows_public_repositories is not a field",
        ),
        (
            "restricted_to_workflows: false",
            "restricted_to_workflows is not a field",
        ),
        ("state: absent", "no delete tool"),
    ] {
        refused("runner_group", &format!("{whole}, {more}"), needle);
    }
}

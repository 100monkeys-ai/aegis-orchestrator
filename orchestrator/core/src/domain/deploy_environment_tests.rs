// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Carbon Forge ADR-0217 D3.9: what an environment is, who reviews a run,
//! what may deploy to it and which secrets are its own.

use serde_json::json;

use super::*;

const REVIEWER: &str = "0b5e4a0c-6f6e-4c1b-9a43-6d2f1e7c8a90";

fn spec() -> EnvironmentSpec {
    serde_json::from_value(json!({
        "name": "production",
        "reviewers": [REVIEWER],
        "wait_minutes": 10,
        "deploys_from": ["cut:v*", "lane:release/*"],
        "secret_paths": ["nuclear-notes/production"],
    }))
    .expect("the environment reads")
}

fn record(spec: EnvironmentSpec) -> EnvironmentRecord {
    let now = Utc::now();
    EnvironmentRecord {
        id: Uuid::new_v4(),
        tenant_id: TenantId::consumer(),
        spec,
        revision: 1,
        created_by: REVIEWER.to_string(),
        created_at: now,
        updated_at: now,
    }
}

#[test]
fn an_environment_with_every_field_is_accepted() {
    validate_environment(&spec()).expect("a well-formed environment");
    let bare: EnvironmentSpec =
        serde_json::from_value(json!({ "name": "staging", "deploys_from": ["trunk"] }))
            .expect("the optional fields default");
    validate_environment(&bare).expect("a bare environment");
    assert!(bare.reviewers.is_empty());
    assert!(!bare.prevent_self_review);
    assert_eq!(bare.wait_minutes, 0);
    assert_eq!(bare.status, RegistryStatus::Active);
}

#[test]
fn a_malformed_environment_is_refused_naming_its_field() {
    let refused = |change: fn(&mut EnvironmentSpec), field: &str| {
        let mut bad = spec();
        change(&mut bad);
        let refusal = validate_environment(&bad).expect_err(field);
        assert!(refusal.contains(field), "{refusal}");
    };
    refused(|s| s.name = "prod uction".into(), "name");
    refused(|s| s.name = String::new(), "name");
    refused(
        |s| s.reviewers = vec![REVIEWER.into(), REVIEWER.into()],
        "reviewers",
    );
    refused(|s| s.reviewers = vec![" ".into()], "reviewers");
    refused(
        |s| s.reviewers = (0..=MAX_REVIEWERS).map(|i| format!("p{i}")).collect(),
        "reviewers",
    );
    refused(
        |s| {
            s.reviewers = Vec::new();
            s.prevent_self_review = true;
        },
        "prevent_self_review",
    );
    refused(|s| s.wait_minutes = MAX_WAIT_MINUTES + 1, "wait_minutes");
    refused(|s| s.deploys_from = Vec::new(), "deploys_from");
    refused(|s| s.deploys_from = vec!["main".into()], "deploys_from");
    refused(|s| s.deploys_from = vec!["cut:".into()], "deploys_from");
    refused(|s| s.secret_paths = vec!["/abs".into()], "secret_paths");
    refused(|s| s.secret_paths = vec!["a/../b".into()], "secret_paths");
    refused(|s| s.secret_paths = vec!["a#field".into()], "secret_paths");
}

#[test]
fn a_runs_origin_is_read_from_its_carbon_pipeline() {
    let of = |pipeline: Value| RunOrigin::of_input(&json!({ "carbon_pipeline": pipeline }));
    assert_eq!(
        of(json!({ "tree": "repos/app", "event": "lane.landed" })),
        RunOrigin::Trunk
    );
    assert_eq!(
        of(json!({ "tree": "repos/app", "event": "cut.taken", "cut": "v1.2.0" })),
        RunOrigin::Cut("v1.2.0".into())
    );
    assert_eq!(
        of(json!({ "tree": "repos/app", "event": "cut.prepared", "cut": "v1.2.0" })),
        RunOrigin::Candidate
    );
    // A run on a lane is never taken for a cut's or the trunk's.
    assert_eq!(
        of(json!({ "tree": "repos/app", "cut": "v1.2.0", "lane": "release/1" })),
        RunOrigin::Lane("release/1".into())
    );
    assert_eq!(RunOrigin::of_input(&json!({})), RunOrigin::NoTree);
}

#[test]
fn an_environment_is_deployed_to_only_from_what_it_names() {
    let production = spec();
    assert!(production.admits(&RunOrigin::Cut("v1.2.0".into())));
    assert!(production.admits(&RunOrigin::Lane("release/1".into())));
    assert!(!production.admits(&RunOrigin::Cut("batch-24".into())));
    assert!(!production.admits(&RunOrigin::Lane("feat/x".into())));
    assert!(!production.admits(&RunOrigin::Trunk));
    assert!(!production.admits(&RunOrigin::Candidate));
    assert!(!production.admits(&RunOrigin::NoTree));

    let mut staging = spec();
    staging.deploys_from = vec!["trunk".into(), "cut:*".into()];
    assert!(staging.admits(&RunOrigin::Trunk));
    assert!(staging.admits(&RunOrigin::Cut("batch-24".into())));
    assert!(!staging.admits(&RunOrigin::Lane("trunk".into())));
}

/// A release can hold fixes that are not on the trunk, so a run on one is
/// told as the release's, and no word for the trunk, a cut or a lane admits
/// it.
#[test]
fn a_run_on_a_release_is_not_the_trunks_a_cuts_or_a_lanes() {
    let mut open = spec();
    open.deploys_from = vec!["trunk".into(), "cut:*".into(), "lane:*".into()];
    for event in ["release.made", "manual"] {
        let origin = RunOrigin::of_input(&json!({ "carbon_pipeline": {
            "tree": "repos/app", "event": event, "lane": null, "revision_id": null, "release": 3
        } }));
        assert_eq!(origin.to_string(), "the release 3", "{event}");
        assert!(!open.admits(&origin), "{event}");
    }
    // A run that names no release is what it was.
    let trunk = RunOrigin::of_input(&json!({ "carbon_pipeline": {
        "tree": "repos/app", "event": "lane.landed", "release": null
    } }));
    assert_eq!(trunk, RunOrigin::Trunk);
}

#[test]
fn a_glob_matches_whole_names() {
    for (glob, text, matches) in [
        ("*", "", true),
        ("v*", "v1", true),
        ("v*", "xv1", false),
        ("*-rc", "v1-rc", true),
        ("*-rc", "v1-rc2", false),
        ("a*b*c", "a-b-b-c", true),
        ("a*a", "a", false),
        ("exact", "exact", true),
        ("exact", "exactly", false),
    ] {
        assert_eq!(glob_matches(glob, text), matches, "{glob} on {text}");
    }
}

#[test]
fn a_scoped_secret_is_read_only_in_its_environment() {
    let mut staging = spec();
    staging.name = "staging".into();
    staging.secret_paths = vec!["nuclear-notes/staging".into()];
    staging.status = RegistryStatus::Disabled;
    let environments = [record(spec()), record(staging)];
    let refusal = |entered: Option<&str>, path: &str| scope_refusal(&environments, entered, path);

    assert_eq!(
        refusal(Some("production"), "nuclear-notes/production"),
        None
    );
    assert_eq!(
        refusal(Some("production"), "nuclear-notes/production/db"),
        None
    );
    // A path no environment scopes is any step's, as before.
    assert_eq!(refusal(None, "nuclear-notes/github"), None);
    assert_eq!(refusal(None, "nuclear-notes/production-old"), None);

    let bare = refusal(None, "nuclear-notes/production").expect("refused outside it");
    assert!(bare.contains("production"), "{bare}");
    // A disabled environment's paths stay its own.
    assert!(refusal(Some("production"), "nuclear-notes/staging").is_some());
}

#[test]
fn only_a_listed_reviewer_answers_and_not_the_runs_own_person_when_prevented() {
    let card = |prevent: bool| {
        json!({
            "environment": "production",
            "reviewers": [REVIEWER, "second"],
            "prevent_self_review": prevent,
        })
    };
    assert_eq!(review_refusal(&card(true), None, REVIEWER), None);
    assert_eq!(review_refusal(&card(true), Some(REVIEWER), "second"), None);
    assert_eq!(review_refusal(&card(false), Some(REVIEWER), REVIEWER), None);
    assert!(review_refusal(&card(true), Some(REVIEWER), REVIEWER).is_some());
    let other = review_refusal(&card(false), None, "someone-else").expect("no reviewer");
    assert!(other.contains("production"), "{other}");
    assert!(review_refusal(&json!({}), None, REVIEWER).is_some());
    // The person a pipeline's token names is its own person too (aa ITEM-299).
    let named = |prevent: bool| {
        let mut card = card(prevent);
        card["started_by"] = json!({ "kind": "agent", "person": REVIEWER, "seat": null });
        card
    };
    assert!(review_refusal(&named(true), None, REVIEWER).is_some());
    assert_eq!(review_refusal(&named(true), None, "second"), None);
    assert_eq!(review_refusal(&named(false), None, REVIEWER), None);
}

#[tokio::test]
async fn a_run_arrives_once_and_one_of_its_states_raises_the_card() {
    let repo = InMemoryEnvironmentRepository::new();
    let environment = record(spec());
    let tenant = environment.tenant_id.clone();
    let run = Uuid::new_v4();
    let now = Utc::now();
    let first = EnvironmentEntry::arriving(&environment, run, "MIGRATE", now);
    assert_eq!(first.ready_at, now + Duration::minutes(10));

    let (entry, raises) = repo.arrive(&first).await.unwrap();
    assert!(raises);
    assert_eq!(entry.state_name, "MIGRATE");
    let second = EnvironmentEntry::arriving(&environment, run, "DEPLOY", Utc::now());
    let (entry, raises) = repo.arrive(&second).await.unwrap();
    assert!(!raises, "two states raised one run's card");
    assert_eq!(entry.state_name, "MIGRATE");

    let settled = repo
        .settle(
            &tenant,
            run,
            "production",
            EntryStatus::Entered,
            Some(REVIEWER),
        )
        .await
        .unwrap()
        .expect("the entry");
    assert_eq!(settled.reviewed_by.as_deref(), Some(REVIEWER));
    // A settled entry stays as it was settled.
    let again = repo
        .settle(&tenant, run, "production", EntryStatus::Refused, None)
        .await
        .unwrap()
        .expect("the entry");
    assert_eq!(again.status, EntryStatus::Entered);
    let history = repo.history(&tenant, "production", 10).await.unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].execution_id, run);
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The card of a host state's apply names the hosts it would reach and the
//! secrets its resources use, and its yes reaches those hosts and no other
//! (AEGIS ADR-157, ADR-151).

use super::*;
use crate::application::tool_approval_service::ToolApprovalService;
use crate::domain::tool_approval::{RequestPage, ToolApprovalDecision, ToolApprovalId};

const VALUE: &str = "Mk9-token-value";

fn state(target: &str, rest: &str) -> String {
    format!(
        "apiVersion: 100monkeys.ai/v1\nkind: HostState\nmetadata: {{ name: motd }}\nspec:\n  \
         target: {target}\n{rest}"
    )
}

const MOTD: &str = "  resources:\n    - { id: motd, kind: file, path: /etc/motd, content: hi }\n";

fn changed(_: &str, _: &Value) -> Value {
    json!({
        "changed": 1, "failed": 0,
        "resources": [{ "id": "motd", "kind": "file", "status": "changed", "diff": "" }],
    })
}

struct Asked {
    run: uuid::Uuid,
    id: String,
    /// The stored call, as its card shows it.
    card: Value,
}

/// A run's step asks for the apply of `motd`: the card it raises.
async fn ask(w: &World, gate: &ToolApprovalService, args: Value) -> Asked {
    let run = run_of(w, ALICE).await;
    let answer = w
        .service
        .run_host_action(
            &tenant(ALICE),
            run,
            None,
            "host_state_apply",
            &args.to_string(),
        )
        .await;
    let id = answer.result["approval_pending"]["approval_id"]
        .as_str()
        .unwrap_or_else(|| panic!("no card: {:?} {}", answer.sentence, answer.result))
        .to_string();
    let rows = gate.list_all(None, RequestPage::ALL).await.unwrap();
    let row = rows.iter().find(|r| r.id.to_string() == id).unwrap();
    Asked {
        run,
        id,
        card: row.arguments.clone(),
    }
}

/// The person says yes: what the run then reads.
async fn yes(
    w: &World,
    gate: &ToolApprovalService,
    asked: &Asked,
) -> crate::application::tool_invocation_service::host_states::HostActionAnswer {
    gate.decide(
        ToolApprovalId::from_string(&asked.id).unwrap(),
        &tenant(ALICE),
        ALICE,
        ToolApprovalDecision::Once,
        &w.service,
    )
    .await
    .unwrap();
    w.service
        .run_host_action(
            &tenant(ALICE),
            asked.run,
            None,
            "host_action_outcome",
            &json!({ "approval_id": asked.id }).to_string(),
        )
        .await
}

async fn saved(w: &World, yaml: &str) {
    w.host_states
        .register(&tenant(ALICE), yaml, ALICE)
        .await
        .unwrap();
}

async fn enrolled(w: &World) -> NodeId {
    let host = edge(&tenant(ALICE), &[]);
    w.edges.upsert(&host).await.unwrap();
    host.node_id
}

#[tokio::test]
async fn a_host_that_joins_after_the_card_gets_nothing_and_is_named() {
    let gate = approvals();
    let w = world_with(None, Some(gate.clone()));
    let a = enrolled(&w).await;
    let (guard_a, seen_a) = hub(&w, a, changed);
    saved(&w, &state("All", MOTD)).await;

    let asked = ask(&w, &gate, json!({ "name": "motd", "hosts": "none" })).await;
    let hosts = asked.card["hosts"].as_str().unwrap();
    assert!(hosts.contains(&a.to_string()), "{hosts}");

    let b = enrolled(&w).await;
    let (guard_b, seen_b) = hub(&w, b, changed);
    let outcome = yes(&w, &gate, &asked).await;

    drop((guard_a, guard_b));
    assert!(outcome.ok, "{:?} {}", outcome.sentence, outcome.result);
    assert_eq!(seen_a.await.unwrap().len(), 1);
    assert!(
        seen_b.await.unwrap().is_empty(),
        "nobody was asked about it"
    );
    let skipped = &outcome.result["skipped"][0];
    assert_eq!(skipped[0], b.to_string(), "{}", outcome.result);
    let why = skipped[1].as_str().unwrap();
    assert!(why.contains("not on the approval card"), "{why}");
}

#[tokio::test]
async fn an_edge_enrolled_again_after_the_card_gets_nothing() {
    let gate = approvals();
    let w = world_with(None, Some(gate.clone()));
    let a = enrolled(&w).await;
    let (guard, seen) = hub(&w, a, changed);
    saved(&w, &state(&format!("{{ Node: {a} }}"), MOTD)).await;
    let asked = ask(&w, &gate, json!({ "name": "motd" })).await;

    w.edges.0.lock()[0].enrolled_at += chrono::Duration::seconds(1);
    let outcome = yes(&w, &gate, &asked).await;

    drop(guard);
    assert!(!outcome.ok, "{}", outcome.result);
    let said = outcome.sentence.unwrap_or_default();
    assert!(said.contains("nothing was applied"), "{said}");
    assert!(said.contains("enrolled again"), "{said}");
    assert!(said.contains(&a.to_string()), "{said}");
    assert!(seen.await.unwrap().is_empty());
}

#[tokio::test]
async fn the_card_marks_a_host_that_is_away() {
    let gate = approvals();
    let w = world_with(None, Some(gate.clone()));
    let here = enrolled(&w).await;
    let away = enrolled(&w).await;
    let (_guard, _seen) = hub(&w, here, changed);
    saved(&w, &state("All", MOTD)).await;

    let asked = ask(&w, &gate, json!({ "name": "motd" })).await;
    let hosts = asked.card["hosts"].as_str().unwrap();
    let line = |id: NodeId| {
        let mut lines = hosts.lines();
        lines.find(|l| l.contains(&id.to_string())).unwrap()
    };
    assert!(line(away).contains("away"), "{hosts}");
    assert!(!line(here).contains("away"), "{hosts}");
}

/// The card of a target that names no host is never raised.
#[tokio::test]
async fn nobody_is_asked_about_an_apply_that_names_no_host() {
    let gate = approvals();
    let w = world_with(None, Some(gate.clone()));
    saved(&w, &state("All", MOTD)).await;
    let run = run_of(&w, ALICE).await;
    let args = json!({ "name": "motd" }).to_string();
    let answer = w
        .service
        .run_host_action(&tenant(ALICE), run, None, "host_state_apply", &args)
        .await;
    assert!(!answer.ok);
    assert!(answer.result.get("approval_pending").is_none());
    let rows = gate.list_all(None, RequestPage::ALL).await.unwrap();
    assert!(rows.is_empty());
}

#[tokio::test]
async fn the_card_names_each_secret_and_where_it_is_used_and_no_value() {
    let gate = approvals();
    let w = world_with(None, Some(gate.clone()));
    let a = enrolled(&w).await;
    let (_guard, _seen) = hub(&w, a, changed);
    let fields = [("token".to_string(), VALUE.to_string())].into();
    w.host_states
        .put_secret(&tenant(ALICE), "web", fields)
        .await
        .unwrap();
    let rest = r#"  resources:
    - { id: motd, kind: file, path: /etc/motd, content: hi }
    - { id: conf, kind: file, path: /etc/conf, content: "((secret.token))" }
    - { id: env, kind: file, path: /etc/env, content: "T=((secret.token))" }
  secrets: { token: "web#token", unused: "web#other" }
"#;
    saved(&w, &state("All", rest)).await;

    let asked = ask(&w, &gate, json!({ "name": "motd" })).await;
    assert_eq!(
        asked.card["secrets"],
        "2 secrets\ntoken (web#token): used by conf, env\nunused (web#other): used by no resource"
    );
    assert!(!asked.card.to_string().contains(VALUE));
}

/// A card stored without its list of hosts, as before cards carried one, does
/// not say which hosts its yes is for.
#[tokio::test]
async fn a_card_without_its_hosts_has_to_be_asked_again() {
    let gate = approvals();
    let w = world_with(None, Some(gate.clone()));
    let a = enrolled(&w).await;
    let (guard, seen) = hub(&w, a, changed);
    saved(&w, &state("All", MOTD)).await;
    let asked = ask(&w, &gate, json!({ "name": "motd" })).await;
    let rows = gate.list_all(None, RequestPage::ALL).await.unwrap();
    let mut rows = rows.into_iter();
    let mut row = rows.find(|r| r.id.to_string() == asked.id).unwrap();
    row.arguments
        .as_object_mut()
        .unwrap()
        .remove("_approved_hosts");

    let answer = w.service.workflow_host_action_on_approval(&row).await;

    drop(guard);
    let answer = answer.unwrap().unwrap();
    assert_eq!(answer["ok"], false, "{answer}");
    let said = answer["sentence"].as_str().unwrap();
    assert!(said.contains("ask for the apply again"), "{said}");
    assert!(seen.await.unwrap().is_empty());
}

/// The card of a step that sets `vars` was made from one version: another
/// that became active since is not what its person read.
#[tokio::test]
async fn a_step_that_sets_vars_applies_nothing_once_its_state_changed() {
    let gate = approvals();
    let w = world_with(None, Some(gate.clone()));
    let a = enrolled(&w).await;
    let (guard, seen) = hub(&w, a, changed);
    let rest = r#"  vars: { tag: "1" }
  resources:
    - { id: motd, kind: file, path: /etc/motd, content: "((vars.tag))" }
"#;
    saved(&w, &state("All", rest)).await;
    let args = json!({ "name": "motd", "vars": "{\"tag\":\"2\"}" });
    let asked = ask(&w, &gate, args).await;

    let more = format!("{rest}    - {{ id: more, kind: file, path: /etc/more, content: hi }}\n");
    saved(&w, &state("All", &more)).await;
    let outcome = yes(&w, &gate, &asked).await;

    drop(guard);
    assert!(!outcome.ok, "{}", outcome.result);
    assert_eq!(
        outcome.sentence.as_deref(),
        Some(crate::application::tools::builtin_calendar::CHANGED_SINCE_APPROVED)
    );
    assert!(seen.await.unwrap().is_empty());
    let active = w.host_states.get(&tenant(ALICE), "motd").await.unwrap();
    assert_eq!(active.version, 2, "nothing was registered either");
}

/// A state registered before its fields were checked goes on while a step's
/// `vars` change nothing in it. A new version is held to the check.
#[tokio::test]
async fn a_registered_state_with_an_unknown_field_goes_on_and_makes_no_new_version() {
    let gate = approvals();
    let w = world_with(None, Some(gate.clone()));
    let a = enrolled(&w).await;
    let (_guard, _seen) = hub(&w, a, changed);
    let rest = r#"  vars: { tag: "1" }
  resources:
    - { id: motd, kind: file, path: /etc/motd, content: "((vars.tag))", onwer: root }
"#;
    let yaml = state("All", rest);
    let manifest = HostStateManifest::from_yaml(&yaml).unwrap();
    w.states
        .save_version(&tenant(ALICE), &yaml, &manifest, ALICE)
        .await
        .unwrap();

    let same = json!({ "name": "motd", "vars": "{\"tag\":\"1\"}" });
    let asked = ask(&w, &gate, same).await;
    let hosts = asked.card["hosts"].as_str().unwrap();
    assert!(hosts.contains(&a.to_string()), "{hosts}");

    let run = run_of(&w, ALICE).await;
    let other = json!({ "name": "motd", "vars": "{\"tag\":\"2\"}" }).to_string();
    let answer = w
        .service
        .run_host_action(&tenant(ALICE), run, None, "host_state_apply", &other)
        .await;
    assert!(!answer.ok);
    assert!(answer.result.get("approval_pending").is_none());
    let said = format!("{:?} {}", answer.sentence, answer.result);
    assert!(said.contains("did you mean owner?"), "{said}");
}

/// A step that sets `vars` makes the version it applies: its card names the
/// hosts too, and its yes keeps to them.
#[tokio::test]
async fn a_step_that_sets_vars_keeps_to_the_hosts_of_its_card() {
    let gate = approvals();
    let w = world_with(None, Some(gate.clone()));
    let a = enrolled(&w).await;
    let (guard_a, seen_a) = hub(&w, a, changed);
    let rest = r#"  vars: { tag: "1" }
  resources:
    - { id: motd, kind: file, path: /etc/motd, content: "((vars.tag))" }
"#;
    saved(&w, &state("All", rest)).await;
    let args = json!({ "name": "motd", "vars": "{\"tag\":\"2\"}" });
    let asked = ask(&w, &gate, args).await;
    let hosts = asked.card["hosts"].as_str().unwrap();
    assert!(hosts.contains(&a.to_string()), "{hosts}");
    assert!(asked.card.get("version").is_none(), "{}", asked.card);

    let b = enrolled(&w).await;
    let (guard_b, seen_b) = hub(&w, b, changed);
    let outcome = yes(&w, &gate, &asked).await;

    drop((guard_a, guard_b));
    assert!(outcome.ok, "{:?} {}", outcome.sentence, outcome.result);
    let sent = seen_a.await.unwrap();
    assert_eq!(sent[0].2["state"]["resources"][0]["content"], "2");
    assert!(seen_b.await.unwrap().is_empty());
}

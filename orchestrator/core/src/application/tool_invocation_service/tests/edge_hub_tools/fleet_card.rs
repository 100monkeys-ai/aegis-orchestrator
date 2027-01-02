// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The card of a fleet call and of a daemon release names the hosts it would
//! reach, and its yes reaches those and no other (AEGIS ADR-117). A call that
//! waited for nobody reaches the hosts its target names when it runs.

use super::fleet_contexts::{call_all, with_an_agent};
use super::*;
use crate::application::tool_approval_service::ToolApprovalService;
use crate::application::tool_invocation_service::host_states::HostActionAnswer;
use crate::domain::tool_approval::{
    RequestPage, ToolApprovalDecision, ToolApprovalId, ToolApprovalRequest,
};

/// An edge of ALICE's called `name`.
async fn enrolled(w: &World, name: &str) -> NodeId {
    let mut host = edge(&tenant(ALICE), &[]);
    host.display_name = name.to_string();
    w.edges.upsert(&host).await.unwrap();
    host.node_id
}

fn facts_of(target: &Value) -> Value {
    json!({ "target": target.to_string(), "tool": "host.facts", "hosts": "none" })
}

async fn step(w: &World, run: uuid::Uuid, action: &str, args: &Value) -> HostActionAnswer {
    w.service
        .run_host_action(&tenant(ALICE), run, None, action, &args.to_string())
        .await
}

/// The card a step of a run of ALICE's raises, and that run.
async fn ask(
    w: &World,
    gate: &ToolApprovalService,
    action: &str,
    args: Value,
) -> (uuid::Uuid, ToolApprovalRequest) {
    let run = run_of(w, ALICE).await;
    let answer = step(w, run, action, &args).await;
    let id = answer.result["approval_pending"]["approval_id"]
        .as_str()
        .unwrap_or_else(|| panic!("no card: {:?} {}", answer.sentence, answer.result))
        .to_string();
    let rows = gate.list_all(None, RequestPage::ALL).await.unwrap();
    let mut rows = rows.into_iter();
    (run, rows.find(|r| r.id.to_string() == id).unwrap())
}

/// The person says yes: what the run then reads.
async fn yes(
    w: &World,
    gate: &ToolApprovalService,
    (run, card): &(uuid::Uuid, ToolApprovalRequest),
) -> HostActionAnswer {
    gate.decide(
        card.id,
        &tenant(ALICE),
        ALICE,
        ToolApprovalDecision::Once,
        &w.service,
    )
    .await
    .unwrap();
    let outcome = json!({ "approval_id": card.id.to_string() });
    step(w, *run, "host_action_outcome", &outcome).await
}

/// The line of `card` about the host `id`.
fn line_of(card: &ToolApprovalRequest, id: NodeId) -> String {
    let hosts = card.arguments["hosts"].as_str().unwrap_or_default();
    let mut lines = hosts.lines();
    lines
        .find(|line| line.contains(&id.to_string()))
        .unwrap_or_else(|| panic!("{id} is not on the card: {hosts}"))
        .to_string()
}

/// Why `answer` left the host `id` out.
fn left_out(answer: &Value, id: NodeId) -> String {
    let skipped = answer["skipped"].as_array().cloned().unwrap_or_default();
    let of_host = |entry: &&Value| entry.to_string().contains(&id.to_string());
    let entry = skipped.iter().find(of_host);
    entry
        .unwrap_or_else(|| panic!("{id} is not named: {answer}"))
        .to_string()
}

#[tokio::test]
async fn a_host_that_joins_after_the_card_gets_no_command_and_is_named() {
    let gate = approvals();
    let w = world_with(None, Some(gate.clone()));
    let a = enrolled(&w, "node-1").await;
    let (guard_a, seen_a) = hub(&w, a, facts);

    let asked = ask(&w, &gate, "edge_fleet_invoke", facts_of(&json!("All"))).await;
    let hosts = asked.1.arguments["hosts"].as_str().unwrap_or_default();
    assert!(hosts.starts_with("1 host\n"), "{hosts}");
    assert!(line_of(&asked.1, a).contains("node-1"));

    let b = enrolled(&w, "node-2").await;
    let (guard_b, seen_b) = hub(&w, b, facts);
    let outcome = yes(&w, &gate, &asked).await;

    drop((guard_a, guard_b));
    assert!(outcome.ok, "{:?} {}", outcome.sentence, outcome.result);
    assert_eq!(seen_a.await.unwrap().len(), 1);
    assert!(
        seen_b.await.unwrap().is_empty(),
        "nobody was asked about it"
    );
    let why = left_out(&outcome.result, b);
    assert!(why.contains("not on the approval card"), "{why}");
}

#[tokio::test]
async fn a_host_that_left_after_the_card_gets_no_command_and_is_named() {
    let gate = approvals();
    let w = world_with(None, Some(gate.clone()));
    let (a, b) = (enrolled(&w, "node-1").await, enrolled(&w, "node-2").await);
    let (guard_a, seen_a) = hub(&w, a, facts);
    let (guard_b, seen_b) = hub(&w, b, facts);
    let asked = ask(&w, &gate, "edge_fleet_invoke", facts_of(&json!("All"))).await;

    w.edges.delete(&b).await.unwrap();
    let outcome = yes(&w, &gate, &asked).await;

    drop((guard_a, guard_b));
    assert!(outcome.ok, "{:?} {}", outcome.sentence, outcome.result);
    assert_eq!(seen_a.await.unwrap().len(), 1);
    assert!(seen_b.await.unwrap().is_empty());
    let why = left_out(&outcome.result, b);
    assert!(why.contains("no longer names this host"), "{why}");
}

/// Another machine may be behind the id of an edge that was enrolled again.
#[tokio::test]
async fn when_no_host_of_the_card_is_left_nothing_is_sent_and_each_is_named() {
    let gate = approvals();
    let w = world_with(None, Some(gate.clone()));
    let a = enrolled(&w, "node-1").await;
    let (guard_a, seen_a) = hub(&w, a, facts);
    let asked = ask(&w, &gate, "edge_fleet_invoke", facts_of(&json!("All"))).await;

    w.edges.0.lock()[0].enrolled_at += chrono::Duration::seconds(1);
    let b = enrolled(&w, "node-2").await;
    let (guard_b, seen_b) = hub(&w, b, facts);
    let outcome = yes(&w, &gate, &asked).await;

    drop((guard_a, guard_b));
    assert!(!outcome.ok, "{}", outcome.result);
    let said = outcome.sentence.unwrap_or_default();
    assert!(said.contains("nothing was sent"), "{said}");
    assert!(said.contains(&format!("{a}: not sent: its edge was enrolled")));
    assert!(said.contains(&b.to_string()), "{said}");
    assert!(seen_a.await.unwrap().is_empty());
    assert!(seen_b.await.unwrap().is_empty());
}

#[tokio::test]
async fn the_card_of_a_fleet_step_marks_a_host_that_is_away() {
    let gate = approvals();
    let w = world_with(None, Some(gate.clone()));
    let (here, away) = (enrolled(&w, "node-1").await, enrolled(&w, "node-2").await);
    let (_guard, _seen) = hub(&w, here, facts);
    let (_, card) = ask(&w, &gate, "edge_fleet_invoke", facts_of(&json!("All"))).await;
    assert!(line_of(&card, away).contains("away"));
    assert!(!line_of(&card, here).contains("away"));
}

/// A direct call keeps to its card too. What its caller writes as the hosts is
/// not shown.
#[tokio::test]
async fn a_direct_fleet_call_reaches_only_the_hosts_of_its_card() {
    let gate = approvals();
    let (w, agent) = with_an_agent(world_with(None, Some(gate.clone()))).await;
    let a = enrolled(&w, "node-1").await;
    let (guard_a, seen_a) = hub(&w, a, facts);
    let held = call_all(&w, &agent).await.unwrap();
    assert_eq!(held["status"], "approval_pending", "{held}");
    let summary = held["summary"].as_str().unwrap_or_default();
    assert!(summary.contains(&format!("node-1 ({a})")), "{summary}");
    assert!(!summary.contains("_approved_hosts"), "{summary}");

    let b = enrolled(&w, "node-2").await;
    let (guard_b, seen_b) = hub(&w, b, facts);
    let id = ToolApprovalId::from_string(held["approval_id"].as_str().unwrap()).unwrap();
    let once = ToolApprovalDecision::Once;
    let ran = gate
        .decide(id, &tenant(ALICE), ALICE, once, &w.service)
        .await
        .unwrap();

    drop((guard_a, guard_b));
    assert_eq!(ran.error, None);
    let answer = ran.result.unwrap_or_default();
    assert_eq!(answer["resolved"], json!([a.to_string()]), "{answer}");
    let why = left_out(&answer, b);
    assert!(why.contains("not on the approval card"), "{why}");
    assert_eq!(seen_a.await.unwrap().len(), 1);
    assert!(seen_b.await.unwrap().is_empty());
}

/// A standing "Always allow" asks nobody, so there is no card to keep to: the
/// hosts are those the target names when the call runs.
#[tokio::test]
async fn an_always_allowed_call_reaches_the_hosts_of_the_moment() {
    let gate = approvals();
    let (w, agent) = with_an_agent(world_with(None, Some(gate.clone()))).await;
    let a = enrolled(&w, "node-1").await;
    let (guard_a, seen_a) = hub(&w, a, facts);
    let held = call_all(&w, &agent).await.unwrap();
    let id = ToolApprovalId::from_string(held["approval_id"].as_str().unwrap()).unwrap();
    let always = ToolApprovalDecision::Always;
    gate.decide_acknowledging(id, &tenant(ALICE), ALICE, always, true, &w.service)
        .await
        .unwrap();

    let b = enrolled(&w, "node-2").await;
    let (guard_b, seen_b) = hub(&w, b, facts);
    let answer = call_all(&w, &agent).await.unwrap();

    drop((guard_a, guard_b));
    assert_eq!(
        answer["hosts"].as_array().map(Vec::len),
        Some(2),
        "{answer}"
    );
    assert_eq!(seen_a.await.unwrap().len(), 2, "on the yes, then again");
    assert_eq!(seen_b.await.unwrap().len(), 1);
}

/// A member behind `hub_edge` whose daemon a release can replace, with the
/// stream of its own edge.
async fn member(
    w: &World,
    hub_edge: NodeId,
    name: &str,
) -> (NodeId, crate::infrastructure::edge::EdgeConnectionGuard) {
    let id = enrolled(w, name).await;
    let mut entry = registration(name, hub_edge);
    entry["daemon"] = json!(id.to_string());
    let registered = call(w, ALICE, "aegis.edge.spoke.register", entry).await;
    assert!(registered.get("error").is_none(), "{registered}");
    store_key(w, ALICE, name).await;
    let (guard, _) = hub(w, id, facts);
    (id, guard)
}

/// A release of the hosts tagged as [`registration`] tags them.
fn release_step() -> Value {
    let target = json!({ "Selector": { "tags": [{ "Has": "appliance" }] } });
    json!({
        "target": target.to_string(),
        "url": "https://releases.example/aegis-x86_64",
        "sha256": SHA,
    })
}

#[tokio::test]
async fn a_release_reaches_only_the_hosts_of_its_card() {
    let gate = approvals();
    let w = world_with(None, Some(gate.clone()));
    let hub_edge = edge(&tenant(ALICE), &[SSH_HUB_CAPABILITY]);
    w.edges.upsert(&hub_edge).await.unwrap();
    let (guard, seen) = hub(&w, hub_edge.node_id, installed);
    let (first, _first) = member(&w, hub_edge.node_id, "member-1").await;

    let asked = ask(&w, &gate, "edge_daemon_release", release_step()).await;
    assert!(line_of(&asked.1, first).contains("member-1"));

    let (second, _second) = member(&w, hub_edge.node_id, "member-2").await;
    let outcome = yes(&w, &gate, &asked).await;

    drop(guard);
    assert!(outcome.ok, "{:?} {}", outcome.sentence, outcome.result);
    let sent = seen.await.unwrap();
    assert_eq!(sent.len(), 1, "{}", outcome.result);
    assert_eq!(sent[0].2["spoke"]["daemon"], first.to_string());
    let why = left_out(&outcome.result, second);
    assert!(why.contains("not on the approval card"), "{why}");
}

/// A release goes through a hub, and the hub is part of what was approved.
#[tokio::test]
async fn a_release_through_a_hub_enrolled_again_sends_nothing() {
    let gate = approvals();
    let w = world_with(None, Some(gate.clone()));
    let hub_edge = edge(&tenant(ALICE), &[SSH_HUB_CAPABILITY]);
    w.edges.upsert(&hub_edge).await.unwrap();
    let (guard, seen) = hub(&w, hub_edge.node_id, installed);
    let (first, _first) = member(&w, hub_edge.node_id, "member-1").await;
    let asked = ask(&w, &gate, "edge_daemon_release", release_step()).await;

    w.edges.0.lock()[0].enrolled_at += chrono::Duration::seconds(1);
    let outcome = yes(&w, &gate, &asked).await;

    drop(guard);
    assert!(!outcome.ok, "{}", outcome.result);
    let said = outcome.sentence.unwrap_or_default();
    assert!(said.contains("nothing was sent"), "{said}");
    assert!(said.contains(&first.to_string()), "{said}");
    assert!(seen.await.unwrap().is_empty());
}

#[tokio::test]
async fn nobody_is_asked_about_a_release_that_names_no_host() {
    let gate = approvals();
    let w = world_with(None, Some(gate.clone()));
    enrolled(&w, "node-1").await;
    let run = run_of(&w, ALICE).await;
    let answer = step(&w, run, "edge_daemon_release", &release_step()).await;
    assert!(!answer.ok);
    assert!(answer.result.get("approval_pending").is_none());
    let rows = gate.list_all(None, RequestPage::ALL).await.unwrap();
    assert!(rows.is_empty(), "a person was asked");
}

/// A card stored without its list of hosts, as before cards carried one, does
/// not say which hosts its yes is for.
#[tokio::test]
async fn a_fleet_card_without_its_hosts_has_to_be_asked_again() {
    let gate = approvals();
    let w = world_with(None, Some(gate.clone()));
    let a = enrolled(&w, "node-1").await;
    let (guard, seen) = hub(&w, a, facts);
    let asked = ask(&w, &gate, "edge_fleet_invoke", facts_of(&json!("All"))).await;
    let mut card = asked.1;
    card.arguments
        .as_object_mut()
        .unwrap()
        .remove("_approved_hosts");

    let answer = w.service.workflow_host_action_on_approval(&card).await;

    drop(guard);
    let answer = answer.unwrap().unwrap();
    assert_eq!(answer["ok"], false, "{answer}");
    let said = answer["sentence"].as_str().unwrap_or_default();
    assert!(said.contains("ask for the call again"), "{said}");
    assert!(seen.await.unwrap().is_empty());
}

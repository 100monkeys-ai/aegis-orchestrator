// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A run's gated host action whose node was replaced (AEGIS ADR-157): its run
//! reads the outcome from what each host recorded, or that nobody knows it.

use super::*;
use crate::application::host_apply_handoff::{
    approved_apply_id, HostApply, HostApplyStore, InMemoryHostApplyStore, MemberHost,
};
use crate::application::tool_approval_service::{
    ApprovedCallRunner, ToolApprovalService, OUTCOME_NOT_KNOWN,
};
use crate::application::tool_invocation_service::host_states::HostActionAnswer;
use crate::domain::tool_approval::{ToolApprovalId, ToolApprovalRepository, ToolApprovalStatus};
use crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository;

const MOTD: &str = "apiVersion: 100monkeys.ai/v1\nkind: HostState\nmetadata: { name: motd }\n\
                    spec:\n  target: All\n  resources:\n    \
                    - { id: motd, kind: file, path: /etc/motd, content: hi }\n";

fn gate_on(repo: &Arc<InMemoryToolApprovalRepository>) -> Arc<ToolApprovalService> {
    let events = Arc::new(crate::infrastructure::event_bus::EventBus::new(16));
    Arc::new(ToolApprovalService::new(repo.clone(), events))
}

fn in_place(_: &str, _: &Value) -> Value {
    json!({ "changed": 0, "failed": 0, "resources": [] })
}

async fn enrolled(w: &World) -> NodeId {
    let host = edge(&tenant(ALICE), &[]);
    w.edges.upsert(&host).await.unwrap();
    host.node_id
}

fn pending_id(answer: &HostActionAnswer) -> ToolApprovalId {
    let id = answer.result["approval_pending"]["approval_id"].as_str();
    let id = id.unwrap_or_else(|| panic!("no approval: {:?} {}", answer.sentence, answer.result));
    ToolApprovalId::from_string(id).unwrap()
}

/// What the run reads of its approval `id`.
async fn outcome(
    service: &ToolInvocationService,
    run: uuid::Uuid,
    id: ToolApprovalId,
) -> HostActionAnswer {
    let args = json!({ "approval_id": id.to_string() }).to_string();
    service
        .run_host_action(&tenant(ALICE), run, None, "host_action_outcome", &args)
        .await
}

/// Approved ten minutes ago, on a node that has not been heard of since.
async fn approved_on_a_node_now_gone(repo: &InMemoryToolApprovalRepository, id: ToolApprovalId) {
    let at = chrono::Utc::now() - chrono::Duration::minutes(10);
    repo.decide_pending(id, ToolApprovalStatus::ApprovedOnce, Some(ALICE), at)
        .await
        .unwrap()
        .expect("it was pending");
}

/// The apply of `motd` approved as `id` recorded the first of its two `hosts`
/// as applied, on a node that is gone.
async fn applied_on_the_first(
    applies: &InMemoryHostApplyStore,
    id: ToolApprovalId,
    hosts: [NodeId; 2],
) {
    let gone = NodeId::new();
    let mut row = HostApply::new(
        approved_apply_id(id.0),
        hosts[0].to_string(),
        tenant(ALICE),
        "motd".into(),
        1,
        gone,
        ALICE.into(),
    );
    row.planned = hosts.iter().map(|host| host.to_string()).collect();
    applies.open_once(&row).await.unwrap();
    let until = chrono::Utc::now() + chrono::Duration::seconds(60);
    let taken = applies.claim(row.apply_id, &row.host, gone, until).await;
    assert!(taken.unwrap());
    applies
        .finish(row.apply_id, &row.host, true, None, None)
        .await
        .unwrap();
}

/// The record of ALICE's run `run` says it ended as `status`.
async fn ended_as(w: &World, run: uuid::Uuid, status: ExecutionStatus) {
    let a = tenant(ALICE);
    let found = w.runs.find_by_id_for_tenant(&a, ExecutionId(run)).await;
    let mut record = found.unwrap().unwrap();
    record.status = status;
    w.runs.save_for_tenant(&a, &record).await.unwrap();
}

/// One look of a member for calls no node holds: how many it settled.
async fn look(gate: &Arc<ToolApprovalService>, service: &Arc<ToolInvocationService>) -> usize {
    let runner: Arc<dyn ApprovedCallRunner> = service.clone();
    let mut settled = 0;
    for task in gate.take_up_lost_runs(&runner).await.unwrap() {
        settled += usize::from(task.await.unwrap());
    }
    settled
}

#[tokio::test]
async fn a_run_whose_apply_lost_its_node_reads_every_host_and_the_rest_goes_on() {
    let repo = Arc::new(InMemoryToolApprovalRepository::new());
    let (gate, applies) = (gate_on(&repo), Arc::new(InMemoryHostApplyStore::default()));
    let w = world_splitting(None, Some(gate.clone()), Some(applies.clone()));
    let a = tenant(ALICE);
    let (first, second) = (enrolled(&w).await, enrolled(&w).await);
    let (guard_1, seen_1) = hub(&w, first, in_place);
    let (guard_2, seen_2) = hub(&w, second, in_place);
    w.host_states.register(&a, MOTD, ALICE).await.unwrap();
    let run = run_of(&w, ALICE).await;
    let args = json!({ "name": "motd" }).to_string();
    let step = w
        .service
        .run_host_action(&a, run, None, "host_state_apply", &args);
    let id = pending_id(&step.await);

    // The node that ran it applied the first host, then was replaced.
    approved_on_a_node_now_gone(&repo, id).await;
    applied_on_the_first(&applies, id, [first, second]).await;
    let service = Arc::new(w.service);
    let waiting = outcome(&service, run, id).await;
    assert!(waiting.result.get("approval_running").is_some());

    assert_eq!(look(&gate, &service).await, 1);

    let told = outcome(&service, run, id).await;
    assert!(told.ok, "{:?} {}", told.sentence, told.result);
    let hosts = told.result["hosts"].as_array().unwrap();
    assert_eq!(hosts.len(), 2, "{}", told.result);
    drop((guard_1, guard_2));
    assert!(seen_1.await.unwrap().is_empty(), "it had applied it");
    assert_eq!(seen_2.await.unwrap().len(), 1);
}

/// Once the run has ended, the rest of such an apply is not started: the host
/// that was applied is told, and the other one with why it was not.
#[tokio::test]
async fn the_rest_of_an_apply_whose_run_has_ended_is_not_started() {
    let repo = Arc::new(InMemoryToolApprovalRepository::new());
    let (gate, applies) = (gate_on(&repo), Arc::new(InMemoryHostApplyStore::default()));
    let w = world_splitting(None, Some(gate.clone()), Some(applies.clone()));
    let a = tenant(ALICE);
    let (first, second) = (enrolled(&w).await, enrolled(&w).await);
    let (guard_1, seen_1) = hub(&w, first, in_place);
    let (guard_2, seen_2) = hub(&w, second, in_place);
    w.host_states.register(&a, MOTD, ALICE).await.unwrap();
    let run = run_of(&w, ALICE).await;
    let args = json!({ "name": "motd" }).to_string();
    let step = w
        .service
        .run_host_action(&a, run, None, "host_state_apply", &args);
    let id = pending_id(&step.await);
    approved_on_a_node_now_gone(&repo, id).await;
    applied_on_the_first(&applies, id, [first, second]).await;
    ended_as(&w, run, ExecutionStatus::Cancelled).await;
    let service = Arc::new(w.service);

    assert_eq!(look(&gate, &service).await, 1);

    let told = outcome(&service, run, id).await;
    assert!(!told.ok, "{}", told.result);
    let hosts = told.result["hosts"].as_array().unwrap();
    assert_eq!(hosts.len(), 1, "{}", told.result);
    let left = told.result["skipped"].to_string();
    assert!(left.contains(&second.to_string()), "{}", told.result);
    assert!(left.contains("has ended"), "{}", told.result);
    drop((guard_1, guard_2));
    assert!(seen_1.await.unwrap().is_empty(), "it had applied it");
    assert!(seen_2.await.unwrap().is_empty(), "the run had ended");
}

/// A step is part of its run: once the run has ended, however it did, a yes
/// to the card of any of its host actions sends nothing and says why.
#[tokio::test]
async fn a_yes_to_a_host_actions_card_after_its_run_has_ended_sends_nothing() {
    use crate::domain::tool_approval::ToolApprovalDecision;
    let gate = approvals();
    let w = world_with(None, Some(gate.clone()));
    let a = tenant(ALICE);
    let host = enrolled(&w).await;
    let (guard, seen) = hub(&w, host, in_place);
    w.host_states.register(&a, MOTD, ALICE).await.unwrap();
    let target = format!("{{\"Node\":\"{host}\"}}");
    let release = json!({
        "target": target,
        "url": "https://releases.example/aegis-x86_64",
        "sha256": SHA,
    });
    for (action, args) in [
        ("edge_fleet_invoke", restart_on(&target)),
        ("host_state_apply", json!({ "name": "motd" }).to_string()),
        ("edge_daemon_release", release.to_string()),
    ] {
        for ended in [
            ExecutionStatus::Cancelled,
            ExecutionStatus::Failed,
            ExecutionStatus::Completed,
        ] {
            let case = format!("{action}, {ended:?}");
            let run = run_of(&w, ALICE).await;
            let step = w.service.run_host_action(&a, run, None, action, &args);
            let id = pending_id(&step.await);
            ended_as(&w, run, ended).await;

            let decided = gate
                .decide(id, &a, ALICE, ToolApprovalDecision::Once, &w.service)
                .await
                .unwrap();

            let answer = decided.result.unwrap_or_default();
            assert_eq!(answer["ok"], false, "{case}: {answer}");
            let sentence = answer["sentence"].as_str().unwrap_or_default();
            assert!(sentence.contains("has ended"), "{case}: {answer}");
        }
    }
    drop(guard);
    assert!(seen.await.unwrap().is_empty(), "nothing reached the host");
}

#[tokio::test]
async fn a_run_whose_release_lost_its_node_reads_that_nobody_knows_its_outcome() {
    let repo = Arc::new(InMemoryToolApprovalRepository::new());
    let gate = gate_on(&repo);
    let w = world_with(None, Some(gate.clone()));
    let host = enrolled(&w).await;
    let (guard, seen) = hub(&w, host, installed);
    let run = run_of(&w, ALICE).await;
    let args = json!({
        "target": format!("{{\"Node\":\"{host}\"}}"),
        "url": "https://releases.example/aegis-x86_64",
        "sha256": SHA,
    })
    .to_string();
    let a = tenant(ALICE);
    let step = w
        .service
        .run_host_action(&a, run, None, "edge_daemon_release", &args);
    let id = pending_id(&step.await);
    approved_on_a_node_now_gone(&repo, id).await;
    let service = Arc::new(w.service);

    assert_eq!(look(&gate, &service).await, 1);

    let told = outcome(&service, run, id).await;
    assert!(!told.ok);
    assert_eq!(told.sentence.as_deref(), Some(OUTCOME_NOT_KNOWN));
    assert_eq!(look(&gate, &service).await, 0);
    drop(guard);
    assert!(seen.await.unwrap().is_empty(), "it is not run again");
}

const UNATTENDED: &str = r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: nightly-motd
  version: "1.0.0"
spec:
  initial_state: APPLY
  states:
    APPLY:
      kind: Action
      action: host_state_apply
      approval: unattended
      args:
        name: motd
      transitions: []
"#;

/// An apply that asks nobody is not run inside its step's own call, which
/// would end with the node the apply replaces. The run waits for it as for
/// one a person approved, and a member runs it once.
#[tokio::test]
async fn an_unattended_apply_is_run_apart_from_its_steps_call_and_once() {
    let gate = approvals();
    let mut w = world_with(None, Some(gate.clone()));
    let a = tenant(ALICE);
    let host = enrolled(&w).await;
    let (guard, seen) = hub(&w, host, in_place);
    w.host_states.register(&a, MOTD, ALICE).await.unwrap();
    let mut workflow = WorkflowParser::parse_yaml(UNATTENDED).unwrap();
    workflow.tenant_id = a.clone();
    let run = run_of(&w, ALICE).await;
    let found = w.runs.find_by_id_for_tenant(&a, ExecutionId(run)).await;
    let mut record = found.unwrap().unwrap();
    record.workflow_id = workflow.id;
    w.runs.save_for_tenant(&a, &record).await.unwrap();
    let workflows = InMemoryWorkflowRepository::new();
    workflows.save_for_tenant(&a, &workflow).await.unwrap();
    w.service = w.service.with_workflow_repository(Arc::new(workflows));
    let args = json!({ "name": "motd" }).to_string();

    let step = w
        .service
        .run_host_action(&a, run, Some("APPLY"), "host_state_apply", &args);
    let answer = step.await;

    assert!(!answer.ok, "the step has no outcome yet");
    let id = pending_id(&answer);
    let service = Arc::new(w.service);
    let waiting = outcome(&service, run, id).await;
    assert!(
        waiting.result.get("approval_running").is_some(),
        "{}",
        waiting.result
    );
    assert_eq!(look(&gate, &service).await, 1);
    assert_eq!(look(&gate, &service).await, 0);
    let told = outcome(&service, run, id).await;
    assert!(told.ok, "{:?} {}", told.sentence, told.result);
    drop(guard);
    assert_eq!(seen.await.unwrap().len(), 1);
}

// ── AEGIS ADR-157 D6, Placement: a fleet step and the member that answers ──

/// A fleet step on `target` that restarts core, as a workflow renders it.
fn restart_on(target: &str) -> String {
    json!({
        "target": target,
        "tool": "cmd.run",
        "args": "{\"command\":\"systemctl restart aegis-core\"}",
    })
    .to_string()
}

/// Two live members, one on the host of each edge.
fn a_member_on_each(hosts: [NodeId; 2]) -> Arc<InMemoryHostApplyStore> {
    let applies = Arc::new(InMemoryHostApplyStore::default());
    applies.set_members(
        hosts
            .into_iter()
            .map(|host_edge| MemberHost {
                node_id: NodeId::new(),
                host_edge,
            })
            .collect(),
    );
    applies
}

/// A person's yes to a fleet step is taken by whichever member their request
/// reaches. The member on the step's own target runs nothing of it and leaves
/// it for a member on another server: the step has no outcome yet, its run
/// reads that it is running, and nothing reached the host from its own member.
#[tokio::test]
async fn a_yes_to_a_fleet_step_taken_on_its_own_target_is_left_for_another_member() {
    use crate::domain::tool_approval::ToolApprovalDecision;
    let repo = Arc::new(InMemoryToolApprovalRepository::new());
    let gate = gate_on(&repo);
    let a = tenant(ALICE);
    let (own, other) = (edge(&a, &[]), edge(&a, &[]));
    let applies = a_member_on_each([own.node_id, other.node_id]);
    let w = world_splitting(Some(own.node_id), Some(gate.clone()), Some(applies));
    w.edges.upsert(&own).await.unwrap();
    w.edges.upsert(&other).await.unwrap();
    let run = run_of(&w, ALICE).await;
    let args = restart_on(&format!("{{\"Node\":\"{}\"}}", own.node_id));
    // The step is asked while the host's edge is away, as on a member that
    // is not on that host: it waits for its person.
    let step = w
        .service
        .run_host_action(&a, run, None, "edge_fleet_invoke", &args);
    let id = pending_id(&step.await);
    let (guard, seen) = hub(&w, own.node_id, in_place);

    let decided = gate
        .decide(id, &a, ALICE, ToolApprovalDecision::Once, &w.service)
        .await
        .unwrap();

    assert_eq!(
        (decided.result, decided.error),
        (None, None),
        "the step was answered on its own target"
    );
    let service = Arc::new(w.service);
    let waiting = outcome(&service, run, id).await;
    assert!(
        waiting.result.get("approval_running").is_some(),
        "{:?} {}",
        waiting.sentence,
        waiting.result
    );
    assert_eq!(look(&gate, &service).await, 0, "it does not take it back");
    drop(guard);
    assert!(seen.await.unwrap().is_empty(), "nothing reached the host");
}

/// A fleet step for every server names the own host of every member, so no
/// member may run it. It is refused where it is asked, with what to write
/// instead, before any person is asked; the worker reads no placement
/// refusal, so it does not send the step from member to member.
#[tokio::test]
async fn a_fleet_step_for_every_members_host_is_refused_with_what_to_write_instead() {
    let gate = approvals();
    let a = tenant(ALICE);
    let (own, other) = (edge(&a, &[]), edge(&a, &[]));
    let applies = a_member_on_each([own.node_id, other.node_id]);
    let w = world_splitting(Some(own.node_id), Some(gate.clone()), Some(applies));
    w.edges.upsert(&own).await.unwrap();
    w.edges.upsert(&other).await.unwrap();
    let (guard_1, seen_1) = hub(&w, own.node_id, in_place);
    let (guard_2, seen_2) = hub(&w, other.node_id, in_place);
    let run = run_of(&w, ALICE).await;

    let answer = w
        .service
        .run_host_action(&a, run, None, "edge_fleet_invoke", &restart_on("All"))
        .await;

    assert!(!answer.ok);
    let sentence = answer.sentence.clone().unwrap_or_default();
    assert!(sentence.contains("one by one"), "{sentence}");
    assert!(
        answer.result.get("placement_refused").is_none(),
        "no member can take it: {}",
        answer.result
    );
    let asked = gate
        .list_all(None, crate::domain::tool_approval::RequestPage::ALL)
        .await
        .unwrap();
    assert!(asked.is_empty(), "no person was asked");
    drop((guard_1, guard_2));
    assert!(seen_1.await.unwrap().is_empty(), "nothing reached a host");
    assert!(seen_2.await.unwrap().is_empty(), "nothing reached a host");
}

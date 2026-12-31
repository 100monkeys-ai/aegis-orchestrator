// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A run's gated host action whose node was replaced (AEGIS ADR-157): its run
//! reads the outcome from what each host recorded, or that nobody knows it.

use super::*;
use crate::application::host_apply_handoff::{
    approved_apply_id, HostApply, HostApplyStore, InMemoryHostApplyStore,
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
    let gone = NodeId::new();
    let mut row = HostApply::new(
        approved_apply_id(id.0),
        first.to_string(),
        a.clone(),
        "motd".into(),
        1,
        gone,
        ALICE.into(),
    );
    row.planned = vec![first.to_string(), second.to_string()];
    applies.open_once(&row).await.unwrap();
    let until = chrono::Utc::now() + chrono::Duration::seconds(60);
    let taken = applies.claim(row.apply_id, &row.host, gone, until).await;
    assert!(taken.unwrap());
    applies
        .finish(row.apply_id, &row.host, true, None, None)
        .await
        .unwrap();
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

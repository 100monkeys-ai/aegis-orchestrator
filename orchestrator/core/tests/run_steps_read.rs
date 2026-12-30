// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A run's steps and one step's output as a reader is answered them (zaru
//! ITEM-2054, the contract's parts 2 and 3).

use aegis_orchestrator_core::application::run_steps::{
    origin_view, steps_view, OutputAsk, RunStepsReader,
};
use aegis_orchestrator_core::domain::execution::{ExecutionId, ExecutionStatus};
use aegis_orchestrator_core::domain::repository::{
    WorkflowExecutionRepository, WorkflowRepository,
};
use aegis_orchestrator_core::domain::step_log::{
    LogBatch, LogPiece, LogStream, NewTry, Server, StepEnd, StepLogs, StepPhase, TryRecord,
};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::{
    Workflow, WorkflowExecution, WorkflowExecutionEventRecord, WorkflowId,
};
use aegis_orchestrator_core::infrastructure::repositories::postgres_step_logs::InMemoryStepLogs;
use aegis_orchestrator_core::infrastructure::repositories::{
    InMemoryWorkflowExecutionRepository, InMemoryWorkflowRepository,
};
use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;
use chrono::Utc;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

fn workflow() -> Workflow {
    WorkflowParser::parse_yaml(
        r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: ci
  version: "1.0.0"
spec:
  initial_state: INSTALL
  states:
    INSTALL:
      kind: ContainerRun
      name: install
      image: "docker.io/library/node:24"
      command: ["npm", "ci"]
      transitions: []
    TEST:
      kind: ContainerRun
      name: test
      image: "docker.io/library/node:24"
      command: ["npm", "test"]
      needs: ["INSTALL"]
      transitions: []
"#,
    )
    .expect("the fixture parses")
}

fn run_of(workflow: &Workflow, status: ExecutionStatus) -> WorkflowExecution {
    let mut run = WorkflowExecution::new(
        workflow,
        ExecutionId::new(),
        json!({"password": "not for the page"}),
        "aegis-system-operator".to_string(),
    );
    run.status = status;
    run
}

fn events(of: &[(&str, Value)]) -> Vec<WorkflowExecutionEventRecord> {
    of.iter()
        .enumerate()
        .map(|(at, (event_type, payload))| WorkflowExecutionEventRecord {
            sequence: at as i64 + 1,
            event_type: event_type.to_string(),
            state_name: None,
            iteration_number: None,
            payload: payload.clone(),
            recorded_at: Utc::now(),
        })
        .collect()
}

fn entered(state: &str) -> (&'static str, Value) {
    ("WorkflowStateEntered", json!({ "state_name": state }))
}

fn exited(state: &str, status: &str) -> (&'static str, Value) {
    (
        "WorkflowStateExited",
        json!({"state_name": state, "output": {"status": status, "error": "exit code 1"}}),
    )
}

fn step<'a>(view: &'a Value, name: &str) -> &'a Value {
    view["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|step| step["name"] == name)
        .unwrap()
}

fn new_try(run: &WorkflowExecution, tenant: &TenantId, state: &str) -> NewTry {
    NewTry {
        execution_id: run.id.0,
        tenant_id: tenant.clone(),
        state_name: state.into(),
        step_name: state.to_lowercase(),
        call: None,
        taken_over: false,
        server: Server {
            id: "id-2".into(),
            name: "aegis-node-2".into(),
        },
        image: "node:24".into(),
        cpu_millis: Some(4000),
        memory: Some("8Gi".into()),
    }
}

fn tenant() -> TenantId {
    TenantId::new("u-reader").unwrap()
}

/// The tries of `run`: one of INSTALL, in `phase`, ended or not.
async fn one_try(run: &WorkflowExecution, phase: StepPhase, ended: bool) -> Vec<TryRecord> {
    let logs = InMemoryStepLogs::default();
    let begun = logs
        .begin(&new_try(run, &tenant(), "INSTALL"))
        .await
        .unwrap();
    let batch = LogBatch {
        phase: Some((phase, Utc::now())),
        end: ended.then(|| StepEnd {
            at: Utc::now(),
            exit_code: Some(1),
            error: None,
        }),
        ..Default::default()
    };
    logs.write(begun.log, &batch).await.unwrap();
    logs.tries_of(&tenant(), run.id.0).await.unwrap()
}

#[tokio::test]
async fn a_running_step_says_what_it_does_and_the_next_one_waits() {
    let workflow = workflow();
    let run = run_of(&workflow, ExecutionStatus::Running);
    let trail = events(&[
        ("WorkflowExecutionStarted", json!({})),
        entered("INSTALL"),
    ]);
    let tries = one_try(&run, StepPhase::PullingImage, false).await;

    let view = steps_view(&run, Some(&workflow), &trail, &tries);

    assert_eq!(view["status"], "running");
    assert_eq!(view["workflow_name"], "ci");
    assert!(!view.to_string().contains("not for the page"));
    let names: Vec<&Value> = view["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|step| &step["name"])
        .collect();
    assert_eq!(names, ["INSTALL", "TEST"]);
    let install = step(&view, "INSTALL");
    assert_eq!(install["kind"], "ContainerRun");
    assert_eq!(install["state"], "running");
    assert_eq!(install["doing"], "pulling_image");
    let attempt = &install["visits"][0]["attempts"][0];
    assert_eq!(attempt["server"]["name"], "aegis-node-2");
    assert_eq!(attempt["log"], tries[0].log.to_string());
    assert_eq!(attempt["exit_code"], Value::Null);
    let test = step(&view, "TEST");
    assert_eq!(test["state"], "waiting");
    assert_eq!(test["needs"], json!(["INSTALL"]));
    assert_eq!(test["visits"], json!([]));
}

#[tokio::test]
async fn before_a_server_takes_a_step_it_says_so() {
    let workflow = workflow();
    let run = run_of(&workflow, ExecutionStatus::Running);
    let view = steps_view(&run, Some(&workflow), &events(&[entered("INSTALL")]), &[]);
    assert_eq!(step(&view, "INSTALL")["doing"], "waiting_for_server");
}

#[tokio::test]
async fn a_failed_step_fails_its_run_and_the_next_one_is_skipped() {
    let workflow = workflow();
    let run = run_of(&workflow, ExecutionStatus::Failed);
    let trail = events(&[
        entered("INSTALL"),
        exited("INSTALL", "failed"),
        (
            "WorkflowExecutionFailed",
            json!({"error": "INSTALL failed (held back: TEST)"}),
        ),
    ]);
    let tries = one_try(&run, StepPhase::Running, true).await;

    let view = steps_view(&run, Some(&workflow), &trail, &tries);

    assert_eq!(view["error"], "INSTALL failed (held back: TEST)");
    assert!(view["ended_at"].is_string());
    let install = step(&view, "INSTALL");
    assert_eq!(install["state"], "failed");
    assert_eq!(install["doing"], Value::Null);
    assert_eq!(install["visits"][0]["error"], "exit code 1");
    assert_eq!(install["visits"][0]["attempts"][0]["exit_code"], 1);
    assert_eq!(step(&view, "TEST")["state"], "skipped");
}

/// A state that ran out of its time never exits: the run says why.
#[tokio::test]
async fn a_step_that_never_exited_ends_with_its_run() {
    let workflow = workflow();
    let run = run_of(&workflow, ExecutionStatus::Failed);
    let trail = events(&[
        entered("INSTALL"),
        (
            "WorkflowExecutionFailed",
            json!({"error": "state INSTALL took longer than 10m"}),
        ),
    ]);
    let view = steps_view(&run, Some(&workflow), &trail, &[]);
    let install = step(&view, "INSTALL");
    assert_eq!(install["state"], "failed");
    assert_eq!(
        install["visits"][0]["error"],
        "state INSTALL took longer than 10m"
    );
}

#[tokio::test]
async fn a_second_visit_is_listed_beside_the_first() {
    let workflow = workflow();
    let run = run_of(&workflow, ExecutionStatus::Completed);
    let trail = events(&[
        entered("INSTALL"),
        exited("INSTALL", "failed"),
        entered("INSTALL"),
        exited("INSTALL", "success"),
        ("WorkflowExecutionCompleted", json!({})),
    ]);
    let view = steps_view(&run, Some(&workflow), &trail, &[]);
    let install = step(&view, "INSTALL");
    assert_eq!(install["state"], "passed");
    assert_eq!(install["visits"].as_array().unwrap().len(), 2);
    assert_eq!(install["visits"][0]["state"], "failed");
    assert_eq!(install["visits"][1]["visit"], 2);
}

struct Fixture {
    reader: Arc<RunStepsReader>,
    logs: Arc<InMemoryStepLogs>,
    run: WorkflowExecution,
    log: uuid::Uuid,
}

async fn fixture() -> Fixture {
    let workflow = workflow();
    let run = run_of(&workflow, ExecutionStatus::Running);
    let workflows = Arc::new(InMemoryWorkflowRepository::new());
    workflows
        .save_for_tenant(&tenant(), &workflow)
        .await
        .unwrap();
    let runs = Arc::new(InMemoryWorkflowExecutionRepository::new());
    runs.save_for_tenant(&tenant(), &run).await.unwrap();
    let logs = Arc::new(InMemoryStepLogs::default());
    let begun = logs
        .begin(&new_try(&run, &tenant(), "INSTALL"))
        .await
        .unwrap();
    logs.write(begun.log, &told(0, "one\n")).await.unwrap();
    Fixture {
        reader: Arc::new(RunStepsReader::new(runs, workflows, logs.clone())),
        logs,
        run,
        log: begun.log,
    }
}

fn told(at: u64, text: &str) -> LogBatch {
    LogBatch {
        pieces: vec![LogPiece {
            at,
            stream: LogStream::Stdout,
            time: Utc::now(),
            text: text.into(),
        }],
        written: at + text.len() as u64,
        ..Default::default()
    }
}

fn ask(of: &[(&str, u64)]) -> OutputAsk {
    OutputAsk::of(|name| {
        of.iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| *value)
    })
}

#[tokio::test]
async fn a_reader_who_waits_is_answered_when_there_is_more() {
    let f = fixture().await;
    let first = f
        .reader
        .output(&tenant(), f.run.id, f.log, &ask(&[]))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first["pieces"][0]["text"], "one\n");
    assert_eq!(first["pieces"][0]["stream"], "stdout");
    assert_eq!(
        (&first["next"], &first["ended"]),
        (&json!(4), &json!(false))
    );
    assert_eq!(first["attempt"]["server"]["name"], "aegis-node-2");

    let (reader, run, log) = (f.reader.clone(), f.run.id, f.log);
    let waiting = tokio::spawn(async move {
        let ask = ask(&[("from", 4), ("wait_seconds", 15)]);
        reader.output(&tenant(), run, log, &ask).await
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!waiting.is_finished());
    f.logs.write(f.log, &told(4, "two\n")).await.unwrap();
    let more = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("answered once there is more, not after the whole wait")
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(more["pieces"][0]["text"], "two\n");
    assert_eq!(more["next"], 8);
}

#[tokio::test]
async fn a_reader_may_open_a_log_at_its_end() {
    let f = fixture().await;
    let tail = f
        .reader
        .output(&tenant(), f.run.id, f.log, &ask(&[("tail_bytes", 2)]))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tail["from"], 2);
    assert_eq!(tail["pieces"][0]["text"], "e\n");
}

#[tokio::test]
async fn another_workspace_is_answered_as_for_a_run_that_does_not_exist() {
    let f = fixture().await;
    let other = TenantId::new("u-other").unwrap();
    assert!(f.reader.steps(&other, f.run.id).await.unwrap().is_none());
    assert!(f
        .reader
        .output(&other, f.run.id, f.log, &ask(&[]))
        .await
        .unwrap()
        .is_none());
    let steps = f.reader.steps(&tenant(), f.run.id).await.unwrap().unwrap();
    assert_eq!(steps["execution_id"], f.run.id.to_string());
}

#[test]
fn a_run_says_where_it_came_from_and_nothing_else_of_its_input() {
    let workflow = workflow();
    let mut run = run_of(&workflow, ExecutionStatus::Running);
    assert_eq!(origin_view(&run), json!({"kind": "other"}));

    run.initiating_user_sub = Some("u-1".into());
    assert_eq!(origin_view(&run), json!({"kind": "person"}));

    run.input = json!({
        "password": "not for the page",
        "carbon_pipeline": {
            "run_id": "r-1",
            "event": "lane.landed",
            "tree": "repos/app",
            "revision_id": 42,
            "lane": null,
            "cut": "",
            "token": "not for the page"
        }
    });
    let origin = json!({
        "kind": "carbon_forge",
        "run_id": "r-1",
        "event": "lane.landed",
        "tree": "repos/app",
        "revision": 42
    });
    assert_eq!(origin_view(&run), origin);
    let view = steps_view(&run, Some(&workflow), &[], &[]);
    assert_eq!(view["origin"], origin);
}

#[tokio::test]
async fn the_active_runs_are_the_pending_and_the_running_ones_newest_first() {
    let workflow = workflow();
    let runs = InMemoryWorkflowExecutionRepository::new();
    let mut ids = Vec::new();
    for (minutes, status) in [
        (5, ExecutionStatus::Running),
        (4, ExecutionStatus::Completed),
        (3, ExecutionStatus::Pending),
        (2, ExecutionStatus::Failed),
        (1, ExecutionStatus::Running),
    ] {
        let mut run = run_of(&workflow, status);
        run.started_at = Utc::now() - chrono::Duration::minutes(minutes);
        runs.save_for_tenant(&tenant(), &run).await.unwrap();
        ids.push(run.id);
    }
    let elsewhere = run_of(&workflow, ExecutionStatus::Running);
    let other = TenantId::new("u-other").unwrap();
    runs.save_for_tenant(&other, &elsewhere).await.unwrap();

    let me = tenant();
    let listed = |workflow_id, limit, offset| {
        let (runs, me) = (&runs, &me);
        async move {
            let found = runs.list_active(Some(me), workflow_id, limit, offset);
            let found = found.await.unwrap();
            found.iter().map(|run| run.id).collect::<Vec<_>>()
        }
    };
    assert_eq!(listed(None, 10, 0).await, [ids[4], ids[2], ids[0]]);
    assert_eq!(listed(None, 1, 1).await, [ids[2]]);
    assert_eq!(listed(Some(workflow.id), 10, 0).await.len(), 3);
    assert!(listed(Some(WorkflowId::new()), 10, 0).await.is_empty());
    assert_eq!(runs.list_active(None, None, 10, 0).await.unwrap().len(), 4);
}

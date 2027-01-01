// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The two routes of a run's steps, called over HTTP beneath the daemon's
//! authentication layers, and what a row of the list of runs says of where
//! its run came from (zaru ITEM-2054, the contract's parts 2, 3, 5 and 8).

use std::sync::Arc;

use aegis_orchestrator_core::application::run_steps::RunStepsReader;
use aegis_orchestrator_core::domain::execution::{ExecutionId, ExecutionStatus};
use aegis_orchestrator_core::domain::repository::{
    WorkflowExecutionRepository, WorkflowRepository, WorkflowRunListRow,
};
use aegis_orchestrator_core::domain::step_log::{
    LogBatch, LogPiece, LogStream, NewTry, Server, StepLogs,
};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::{Workflow, WorkflowExecution};
use aegis_orchestrator_core::infrastructure::repositories::postgres_step_logs::InMemoryStepLogs;
use aegis_orchestrator_core::infrastructure::repositories::{
    InMemoryWorkflowExecutionRepository, InMemoryWorkflowRepository,
};
use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;
use serde_json::{json, Value};
use uuid::Uuid;

use super::{run_row, run_steps_router, RunStepsState};
use crate::daemon::handlers::test_support::{consumer, identity_provider, send, serve};

const OWNER: &str = "run-owner";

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
"#,
    )
    .expect("the fixture parses")
}

fn run_of(workflow: &Workflow, input: Value) -> WorkflowExecution {
    let mut run = WorkflowExecution::new(
        workflow,
        ExecutionId::new(),
        input,
        "aegis-system-operator".to_string(),
    );
    run.status = ExecutionStatus::Running;
    run
}

/// A daemon with one running run of [`OWNER`], whose step INSTALL has printed
/// one line and has not ended.
struct Served {
    base: String,
    run: Uuid,
    log: Uuid,
}

impl Served {
    async fn new() -> Self {
        let tenant = TenantId::for_consumer_user(OWNER).expect("the owner's tenant");
        let workflow = workflow();
        let run = run_of(&workflow, json!({"password": "not for the page"}));
        let workflows = Arc::new(InMemoryWorkflowRepository::new());
        workflows.save_for_tenant(&tenant, &workflow).await.unwrap();
        let runs = Arc::new(InMemoryWorkflowExecutionRepository::new());
        runs.save_for_tenant(&tenant, &run).await.unwrap();
        let logs = Arc::new(InMemoryStepLogs::default());
        let begun = logs
            .begin(&NewTry {
                execution_id: run.id.0,
                tenant_id: tenant.clone(),
                state_name: "INSTALL".into(),
                step_name: "install".into(),
                call: None,
                taken_over: false,
                server: Server {
                    id: "id-2".into(),
                    name: "fleet-node-2".into(),
                },
                image: "node:24".into(),
                cpu_millis: None,
                memory: None,
            })
            .await
            .unwrap();
        let printed = LogBatch {
            pieces: vec![LogPiece {
                at: 0,
                stream: LogStream::Stdout,
                time: chrono::Utc::now(),
                text: "one\n".into(),
            }],
            written: 4,
            ..Default::default()
        };
        logs.write(begun.log, &printed).await.unwrap();

        let router = run_steps_router(RunStepsState {
            reader: Arc::new(RunStepsReader::new(runs, workflows, logs)),
        });
        let both = "workflow:read workflow:logs";
        let base = serve(
            router,
            Some(identity_provider(&[
                ("owner", consumer(OWNER), both),
                ("stranger", consumer("run-stranger"), both),
                ("reads-steps", consumer(OWNER), "workflow:read"),
                ("reads-logs", consumer(OWNER), "workflow:logs"),
            ])),
            None,
        )
        .await;
        Self {
            base,
            run: run.id.0,
            log: begun.log,
        }
    }

    fn steps(&self) -> String {
        steps_of(self.run)
    }

    fn output(&self, query: &str) -> String {
        format!("{}/logs/{}{query}", self.steps(), self.log)
    }

    async fn get(&self, path: &str, bearer: Option<&str>) -> (u16, Value) {
        send(&self.base, &reqwest::Method::GET, path, &None, bearer).await
    }
}

fn steps_of(run: Uuid) -> String {
    format!("/v1/workflows/executions/{run}/steps")
}

#[tokio::test]
async fn the_steps_route_answers_each_step_with_the_log_to_follow() {
    let served = Served::new().await;
    let (status, answer) = served.get(&served.steps(), Some("owner")).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["execution_id"], served.run.to_string());
    assert_eq!(answer["workflow_name"], "ci");
    assert_eq!(answer["status"], "running");
    assert_eq!(answer["steps"][0]["name"], "INSTALL");
    let attempt = &answer["steps"][0]["visits"][0]["attempts"][0];
    assert_eq!(attempt["log"], served.log.to_string());
    assert_eq!(attempt["server"]["name"], "fleet-node-2");
    assert!(!answer.to_string().contains("not for the page"));
}

#[tokio::test]
async fn the_output_route_answers_from_the_position_that_is_asked_for() {
    let served = Served::new().await;
    let (status, first) = served.get(&served.output("?from=0"), Some("owner")).await;
    assert_eq!(status, 200, "{first}");
    assert_eq!(first["pieces"][0]["text"], "one\n");
    assert_eq!(first["pieces"][0]["stream"], "stdout");
    assert_eq!(
        (&first["next"], &first["ended"]),
        (&json!(4), &json!(false))
    );

    let (status, rest) = served.get(&served.output("?from=4"), Some("owner")).await;
    assert_eq!(status, 200, "{rest}");
    assert_eq!((&rest["pieces"], &rest["next"]), (&json!([]), &json!(4)));

    let (status, tail) = served
        .get(&served.output("?tail_bytes=2"), Some("owner"))
        .await;
    assert_eq!(status, 200, "{tail}");
    assert_eq!(tail["from"], 2);
    assert_eq!(tail["pieces"][0]["text"], "e\n");
}

/// A run of another workspace, a run that does not exist and a log that is
/// not the run's are one answer.
#[tokio::test]
async fn what_the_caller_cannot_see_is_answered_as_not_found() {
    let served = Served::new().await;
    let no_run = steps_of(Uuid::new_v4());
    let no_log = format!("{}/logs/{}", served.steps(), Uuid::new_v4());
    let elsewhere = format!("{no_run}/logs/{}", served.log);
    for (path, bearer) in [
        (served.steps(), "stranger"),
        (served.output(""), "stranger"),
        (no_run, "owner"),
        (no_log, "owner"),
        (elsewhere, "owner"),
    ] {
        let (status, answer) = served.get(&path, Some(bearer)).await;
        assert_eq!(status, 404, "{bearer} {path}: {answer}");
        assert_eq!(answer, json!({"error": "workflow execution not found"}));
    }
}

#[tokio::test]
async fn each_route_needs_a_caller_and_its_own_scope() {
    let served = Served::new().await;
    for (path, bearer, needs) in [
        (served.steps(), "reads-logs", "workflow:read"),
        (served.output(""), "reads-steps", "workflow:logs"),
    ] {
        let (status, answer) = served.get(&path, Some(bearer)).await;
        assert_eq!(status, 403, "{bearer} {path}: {answer}");
        assert_eq!(answer["required"], needs);
        let (status, _) = served.get(&path, None).await;
        assert_eq!(status, 401, "{path} with no bearer");
    }
}

/// `run` as a list holds it.
fn listed(run: &WorkflowExecution) -> WorkflowRunListRow {
    WorkflowRunListRow::of_each(vec![run.clone()], false).remove(0)
}

/// The input is what Carbon Forge dispatches a pipeline run with. The origin
/// is read from it, so a run stored before `origin` was answered has it too.
#[test]
fn a_row_of_the_list_says_where_its_run_came_from() {
    let workflow = workflow();
    let cut = run_of(
        &workflow,
        json!({
            "trees": [{"workspace": "w-1", "path": "repos/app", "revision": 42}],
            "password": "not for the page",
            "carbon_pipeline": {
                "run_id": "r-1",
                "pipeline": "ci",
                "event": "cut.prepared",
                "tree": "repos/app",
                "lane": null,
                "revision_id": 42,
                "composition_hash": null,
                "seal_hash": null,
                "cut": "app-0042",
                "snapshot_id": "s-1"
            }
        }),
    );
    let row = run_row(&listed(&cut), Some("repos/app/ci"));
    assert_eq!(
        row["origin"],
        json!({
            "kind": "carbon_forge",
            "run_id": "r-1",
            "event": "cut.prepared",
            "tree": "repos/app",
            "revision": 42,
            "cut": "app-0042"
        })
    );
    assert_eq!(row["execution_id"], cut.id.0.to_string());
    assert_eq!(row["workflow_name"], "repos/app/ci");
    assert_eq!(row["status"], "running");
    assert!(!row.to_string().contains("not for the page"));

    let mut by_a_person = run_of(&workflow, json!({}));
    by_a_person.initiating_user_sub = Some("u-1".into());
    let row = run_row(&listed(&by_a_person), None);
    assert_eq!(row["origin"], json!({"kind": "person"}));
    assert_eq!(row["workflow_name"], Value::Null);
}

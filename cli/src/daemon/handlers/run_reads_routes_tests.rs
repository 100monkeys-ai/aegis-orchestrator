// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A run, its events and its steps, read over HTTP beneath the daemon's
//! authentication layers with a token of each set of scopes: `workflow:read`
//! reads all three, and what the run's steps put out takes `workflow:logs`
//! beside it.

use std::collections::BTreeSet;
use std::sync::Arc;

use aegis_orchestrator_core::application::run_steps::RunStepsReader;
use aegis_orchestrator_core::domain::execution::{ExecutionId, ExecutionStatus};
use aegis_orchestrator_core::domain::repository::{
    EphemeralWorkflowVersion, RepositoryError, WorkflowExecutionRepository, WorkflowRepository,
};
use aegis_orchestrator_core::domain::step_log::{LogBatch, NewTry, Server, StepEnd, StepLogs};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::{
    StateName, WorkflowExecution, WorkflowExecutionEventRecord, WorkflowId,
};
use aegis_orchestrator_core::infrastructure::repositories::postgres_step_logs::InMemoryStepLogs;
use aegis_orchestrator_core::infrastructure::repositories::InMemoryWorkflowRepository;
use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;
use aegis_orchestrator_core::infrastructure::TemporalEventPayload;
use axum::routing::get;
use serde_json::{json, Value};
use uuid::Uuid;

use super::{
    get_workflow_execution_handler, get_workflow_logs_handler, run_steps_router, RunReadsState,
    RunStepsState, RunWaits,
};
use crate::daemon::handlers::test_support::{consumer, identity_provider, send, serve};

const OWNER: &str = "run-owner";
/// The name and the version of an inline spec, as a dispatch gives them.
const INLINE: (&str, &str) = (
    "repos/app/ci",
    "0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0",
);
/// What the run's step printed.
const PRINTED: &str = "printed by the step";

/// The run's workflow up to its state TEST.
const WORKFLOW: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: ci
  version: "1.0.0"
spec:
  initial_state: TEST
  states:
    TEST:
"#;

/// TEST with every text written out.
const WRITTEN: &str = r#"
      kind: ContainerRun
      name: test
      image: "docker.io/library/node:24"
      command: ["npm", "test"]
      concurrency: { group: deploy }
      transitions: []
"#;

/// TEST with its image written as a short name.
const SHORT_IMAGE: &str = r#"
      kind: ContainerRun
      name: test
      image: "node:24"
      command: ["npm", "test"]
      concurrency: { group: deploy }
      transitions: []
"#;

/// TEST with texts that are filled in from another step's output.
const FILLED_IN: &str = r#"
      kind: ContainerRun
      name: "{{PICK.output.stdout}}"
      image: "{{PICK.output.stdout}}"
      command: ["npm", "test"]
      concurrency: { group: "{{PICK.output.stdout}}" }
      transitions: []
"#;

/// TEST with two steps, of which one is filled in.
const ONE_FILLED_IN: &str = r#"
      kind: ParallelContainerRun
      completion: all_succeed
      steps:
        - name: lint
          image: "docker.io/library/node:24"
          command: ["npm", "run", "lint"]
        - name: "{{PICK.output.stdout}}"
          image: "{{PICK.output.stdout}}"
          command: ["npm", "test"]
      concurrency: { group: deploy }
      transitions: []
"#;

/// A state of each other kind that has something of its own to say of itself.
const OTHER_KINDS: &str = r#"
    ASK:
      kind: Human
      prompt: "Go on?"
      transitions: []
    CHILD:
      kind: Subworkflow
      workflow_id: deploy-app
      mode: fire_and_forget
      transitions: []
    BOTH:
      kind: ParallelContainerRun
      completion: all_succeed
      steps:
        - name: lint
          image: "docker.io/library/node:24"
          command: ["npm", "run", "lint"]
      transitions: []
"#;

/// What the run holds of TEST's texts, as they were when it came to them.
#[derive(Clone, Copy)]
struct Held {
    step: &'static str,
    image: &'static str,
    group: &'static str,
}

/// The texts of [`WRITTEN`].
const AS_WRITTEN: Held = Held {
    step: "test",
    image: "docker.io/library/node:24",
    group: "deploy",
};

/// One stored run and its events.
struct OneRun {
    tenant: TenantId,
    run: WorkflowExecution,
    events: Vec<WorkflowExecutionEventRecord>,
}

#[async_trait::async_trait]
impl WorkflowExecutionRepository for OneRun {
    async fn find_by_id_for_tenant(
        &self,
        tenant: &TenantId,
        id: ExecutionId,
    ) -> Result<Option<WorkflowExecution>, RepositoryError> {
        let found = *tenant == self.tenant && id == self.run.id;
        Ok(found.then(|| self.run.clone()))
    }

    async fn find_events_by_execution(
        &self,
        _: ExecutionId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<WorkflowExecutionEventRecord>, RepositoryError> {
        let page = self.events.iter().skip(offset).take(limit);
        Ok(page.cloned().collect())
    }

    async fn save_for_tenant(
        &self,
        _: &TenantId,
        _: &WorkflowExecution,
    ) -> Result<(), RepositoryError> {
        unreachable!("a read stores nothing")
    }

    async fn find_active_for_tenant(
        &self,
        _: &TenantId,
    ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
        unreachable!("not asked by these routes")
    }

    async fn find_by_workflow_for_tenant(
        &self,
        _: &TenantId,
        _: WorkflowId,
        _: usize,
        _: usize,
    ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
        unreachable!("not asked by these routes")
    }

    async fn list_paginated_for_tenant(
        &self,
        _: &TenantId,
        _: usize,
        _: usize,
    ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
        unreachable!("not asked by these routes")
    }

    async fn list_paginated_all(
        &self,
        _: usize,
        _: usize,
    ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
        unreachable!("not asked by these routes")
    }

    async fn count_by_workflow_for_tenant(
        &self,
        _: &TenantId,
        _: WorkflowId,
    ) -> Result<i64, RepositoryError> {
        unreachable!("not asked by these routes")
    }

    async fn add_running_state(
        &self,
        _: &TenantId,
        _: ExecutionId,
        _: &StateName,
    ) -> Result<(), RepositoryError> {
        unreachable!("a read stores nothing")
    }

    async fn remove_running_state(
        &self,
        _: &TenantId,
        _: ExecutionId,
        _: &StateName,
    ) -> Result<(), RepositoryError> {
        unreachable!("a read stores nothing")
    }

    async fn update_temporal_linkage_for_tenant(
        &self,
        _: &TenantId,
        _: ExecutionId,
        _: &str,
        _: &str,
    ) -> Result<(), RepositoryError> {
        unreachable!("a read stores nothing")
    }

    async fn append_event(
        &self,
        _: ExecutionId,
        _: i64,
        _: String,
        _: Value,
        _: Option<u8>,
    ) -> Result<(), RepositoryError> {
        unreachable!("a read stores nothing")
    }

    async fn find_tenant_id_by_execution(
        &self,
        _: ExecutionId,
    ) -> Result<Option<TenantId>, RepositoryError> {
        unreachable!("not asked by these routes")
    }
}

/// A run that waits for nothing.
struct NoWaits;

#[async_trait::async_trait]
impl RunWaits for NoWaits {
    async fn for_room(&self, _: &TenantId, _: Uuid) -> Vec<Value> {
        Vec::new()
    }

    async fn for_runner(&self, _: &TenantId, _: Uuid) -> Option<Value> {
        None
    }
}

/// The events of a run whose step TEST waited for its group, started, asked a
/// person and then failed.
fn events(run: ExecutionId, held: Held) -> Vec<WorkflowExecutionEventRecord> {
    let event = |event_type: &str| TemporalEventPayload {
        event_type: event_type.to_string(),
        execution_id: run.to_string(),
        state_name: Some("TEST".to_string()),
        timestamp: "2026-12-31T00:00:00Z".to_string(),
        ..Default::default()
    };
    let payloads = [
        TemporalEventPayload {
            group: Some(held.group.to_string()),
            holder_execution_id: Some(ExecutionId::new().to_string()),
            ..event("WorkflowConcurrencyWaiting")
        },
        event("WorkflowStateEntered"),
        TemporalEventPayload {
            name: Some(held.step.to_string()),
            image: Some(held.image.to_string()),
            ..event("ContainerRunStarted")
        },
        TemporalEventPayload {
            prompt: Some(format!("Go on after: {PRINTED}?")),
            default_response: Some(PRINTED.to_string()),
            responses: vec!["yes".to_string(), "no".to_string()],
            ..event("HumanInputRequested")
        },
        TemporalEventPayload {
            output: Some(json!({"status": "failed", "error": PRINTED})),
            ..event("WorkflowStateExited")
        },
        TemporalEventPayload {
            error: Some(format!("step TEST failed: {PRINTED}")),
            ..event("WorkflowExecutionFailed")
        },
    ];
    stored(&payloads, 1)
}

/// The events of the states of [`OTHER_KINDS`].
fn events_of_other_kinds(run: ExecutionId) -> Vec<WorkflowExecutionEventRecord> {
    let event = |event_type: &str, state: &str| TemporalEventPayload {
        event_type: event_type.to_string(),
        execution_id: run.to_string(),
        state_name: Some(state.to_string()),
        timestamp: "2026-12-31T00:00:00Z".to_string(),
        ..Default::default()
    };
    let payloads = [
        event("WorkflowStateEntered", "ASK"),
        event("HumanInputRequested", "ASK"),
        event("WorkflowStateEntered", "CHILD"),
        TemporalEventPayload {
            state_name: None,
            parent_state_name: Some("CHILD".to_string()),
            child_execution_id: Some(ExecutionId::new().to_string()),
            child_workflow_id: Some("deploy-app".to_string()),
            ..event("SubworkflowTriggered", "CHILD")
        },
        event("WorkflowStateEntered", "BOTH"),
    ];
    stored(&payloads, 101)
}

/// `payloads` as the run's events, the first of them with the sequence
/// number `first`.
fn stored(payloads: &[TemporalEventPayload], first: i64) -> Vec<WorkflowExecutionEventRecord> {
    payloads
        .iter()
        .zip(first..)
        .map(|(payload, sequence)| WorkflowExecutionEventRecord {
            sequence,
            event_type: payload.event_type.clone(),
            state_name: payload.state_name.clone(),
            iteration_number: None,
            payload: serde_json::to_value(payload).unwrap(),
            recorded_at: chrono::Utc::now(),
        })
        .collect()
}

/// A daemon with one failed run of [`OWNER`].
struct Served {
    base: String,
    run: String,
}

impl Served {
    async fn new() -> Self {
        Self::of(WRITTEN, AS_WRITTEN).await
    }

    /// One whose workflow is stored with `state` as its TEST, and whose run
    /// holds `held`. Where [`OTHER_KINDS`] follow, the run has been in them.
    async fn of(state: &str, held: Held) -> Self {
        Self::stored(state, held, None).await
    }

    /// As [`Self::of`]. The workflow is the ephemeral version `inline` names,
    /// where it names one.
    async fn stored(state: &str, held: Held, inline: Option<(&str, &str)>) -> Self {
        let tenant = TenantId::for_consumer_user(OWNER).expect("the owner's tenant");
        let source = format!("{WORKFLOW}{state}");
        let mut workflow = WorkflowParser::parse_yaml(&source).expect("the fixture parses");
        if let Some((name, version)) = inline {
            workflow.metadata.name = name.to_string();
            workflow.metadata.version = Some(version.to_string());
        }
        let mut run = WorkflowExecution::new(
            &workflow,
            ExecutionId::new(),
            json!({"carbon_pipeline": {
                "run_id": "r-1",
                "event": "cut.prepared",
                "tree": "repos/app",
                "lane": "a-lane",
                "cut": "app-0042",
                "revision_id": 42
            }}),
            "aegis-system-operator".to_string(),
        );
        run.status = ExecutionStatus::Failed;
        let output = json!({"stdout": PRINTED});
        run.blackboard.set("TEST", output.clone());
        run.record_state_output(StateName::new("TEST").unwrap(), output);
        let id = run.id;

        let logs = Arc::new(InMemoryStepLogs::default());
        let new_try = |state: &str, step: &str, image: &str| NewTry {
            execution_id: id.0,
            tenant_id: tenant.clone(),
            state_name: state.into(),
            step_name: step.into(),
            call: None,
            taken_over: false,
            server: Server {
                id: "id-2".into(),
                name: "aegis-node-2".into(),
            },
            image: image.into(),
            cpu_millis: None,
            memory: None,
        };
        let mut events = events(id, held);
        if state.ends_with(OTHER_KINDS) {
            events.extend(events_of_other_kinds(id));
            let lint = new_try("BOTH", "lint", "docker.io/library/node:24");
            logs.begin(&lint).await.unwrap();
        }
        let test = new_try("TEST", held.step, held.image);
        let begun = logs.begin(&test).await.unwrap();
        let end = LogBatch {
            end: Some(StepEnd {
                at: chrono::Utc::now(),
                exit_code: Some(1),
                error: Some(PRINTED.to_string()),
            }),
            ..Default::default()
        };
        logs.write(begun.log, &end).await.unwrap();

        let workflows = Arc::new(InMemoryWorkflowRepository::new());
        if let Some((_, version)) = inline {
            let version = EphemeralWorkflowVersion {
                workflow,
                source,
                content_sha256: version.to_string(),
                registered_by: OWNER.to_string(),
            };
            workflows
                .save_ephemeral_for_tenant(&tenant, &version)
                .await
                .unwrap();
        } else {
            workflows.save_for_tenant(&tenant, &workflow).await.unwrap();
        }
        let runs = Arc::new(OneRun {
            tenant,
            run,
            events,
        });
        let router = axum::Router::new()
            .route(
                "/v1/workflows/executions/{execution_id}",
                get(get_workflow_execution_handler),
            )
            .route(
                "/v1/workflows/executions/{execution_id}/logs",
                get(get_workflow_logs_handler),
            )
            .with_state(RunReadsState {
                workflow_execution_repo: runs.clone(),
                workflow_repo: workflows.clone(),
                db_pool: None,
                waits: Arc::new(NoWaits),
            })
            .merge(run_steps_router(RunStepsState {
                reader: Arc::new(RunStepsReader::new(runs, workflows, logs)),
            }));
        let base = serve(
            router,
            Some(identity_provider(&[
                ("reads", consumer(OWNER), "workflow:read"),
                (
                    "reads-with-output",
                    consumer(OWNER),
                    "workflow:read workflow:logs",
                ),
                ("logs-alone", consumer(OWNER), "workflow:logs"),
                ("lists", consumer(OWNER), "workflow:list"),
                (
                    "stranger",
                    consumer("run-stranger"),
                    "workflow:read workflow:logs",
                ),
            ])),
            None,
        )
        .await;
        Self {
            base,
            run: format!("/v1/workflows/executions/{}", id.0),
        }
    }

    /// The run, its events and its steps.
    fn reads(&self) -> [String; 3] {
        ["", "/logs", "/steps"].map(|read| format!("{}{read}", self.run))
    }

    async fn get(&self, path: &str, bearer: Option<&str>) -> (u16, Value) {
        send(&self.base, &reqwest::Method::GET, path, &None, bearer).await
    }
}

#[tokio::test]
async fn a_reader_without_the_logs_scope_is_answered_without_output_and_told_so() {
    let served = Served::new().await;
    let left_out = [
        json!(["blackboard", "state_outputs"]),
        json!([
            "output",
            "error",
            "stderr",
            "final_blackboard",
            "final_output",
            "code_diff",
            "prompt",
            "default_response",
            "agent_id"
        ]),
        json!(["error"]),
    ];
    for (path, fields) in served.reads().iter().zip(left_out) {
        let (status, answer) = served.get(path, Some("reads")).await;
        assert_eq!(status, 200, "{path}: {answer}");
        assert!(!answer.to_string().contains(PRINTED), "{path}: {answer}");
        assert_eq!(
            answer["left_out"],
            json!({"fields": fields, "needs": "workflow:logs"}),
            "{path}"
        );
    }
}

/// How the run went is told without the scope for its output.
#[tokio::test]
async fn a_reader_without_the_logs_scope_is_told_how_the_run_went() {
    let served = Served::new().await;
    let [run, logs, steps] = served.reads();

    let (_, answer) = served.get(&run, Some("reads")).await;
    assert_eq!(answer["status"], "failed");
    assert_eq!(answer["workflow_name"], "ci");

    let (_, answer) = served.get(&logs, Some("reads")).await;
    assert_eq!(answer["count"], 6);
    assert_eq!(answer["events"][3]["event_type"], "HumanInputRequested");
    assert_eq!(
        answer["events"][3]["details"]["responses"],
        json!(["yes", "no"])
    );
    assert_eq!(answer["events"][5]["message"], "Workflow execution failed");

    let (_, answer) = served.get(&steps, Some("reads")).await;
    assert_eq!(answer["status"], "failed");
    let visit = &answer["steps"][0]["visits"][0];
    assert_eq!(visit["state"], "failed");
    assert_eq!(visit["attempts"][0]["exit_code"], 1);
}

/// AEGIS ADR-173 D6: a run of an inline spec names the version it ran, and a
/// run of a named workflow the name alone.
#[tokio::test]
async fn a_run_of_an_inline_spec_names_its_version() {
    let inline = format!("{}@{}", INLINE.0, INLINE.1);
    for (stored, name) in [(Some(INLINE), inline.as_str()), (None, "ci")] {
        let served = Served::stored(WRITTEN, AS_WRITTEN, stored).await;
        let [run, logs, steps] = served.reads();
        let (_, answer) = served.get(&run, Some("reads")).await;
        assert_eq!(answer["workflow_name"], name, "{answer}");
        let (_, answer) = served.get(&logs, Some("reads")).await;
        assert_eq!(answer["events"][0]["workflow_name"], name, "{answer}");
        let (_, answer) = served.get(&steps, Some("reads")).await;
        assert_eq!(answer["workflow_name"], name, "{answer}");
    }
}

#[tokio::test]
async fn a_reader_with_the_logs_scope_is_answered_with_the_output() {
    let served = Served::new().await;
    let mut answers = Vec::new();
    for path in served.reads() {
        let (status, answer) = served.get(&path, Some("reads-with-output")).await;
        assert_eq!(status, 200, "{path}: {answer}");
        assert_eq!(answer.get("left_out"), None, "{path}");
        answers.push(answer);
    }
    let (run, logs, steps) = (&answers[0], &answers[1], &answers[2]);
    let reason = format!("step TEST failed: {PRINTED}");

    assert_eq!(run["blackboard"]["TEST"]["stdout"], PRINTED);
    assert_eq!(run["state_outputs"]["TEST"]["stdout"], PRINTED);
    let gate = &logs["events"][3]["details"];
    assert_eq!(gate["prompt"], format!("Go on after: {PRINTED}?"));
    assert_eq!(gate["default_response"], PRINTED);
    assert_eq!(logs["events"][5]["details"]["error"], reason);
    assert_eq!(steps["error"], reason);
    let visit = &steps["steps"][0]["visits"][0];
    assert_eq!(visit["error"], PRINTED);
    assert_eq!(visit["attempts"][0]["error"], PRINTED);
}

/// Asserts that `logs` and `steps` name the group, the step and the image
/// that `held` names.
fn assert_names(logs: &Value, steps: &Value, held: Held) {
    assert_eq!(logs["events"][0]["details"]["group"], held.group);
    let started = &logs["events"][2]["details"];
    assert_eq!(started["name"], held.step);
    assert_eq!(started["image"], held.image);
    let attempt = &steps["steps"][0]["visits"][0]["attempts"][0];
    assert_eq!(attempt["step"], held.step);
    assert_eq!(attempt["image"], held.image);
}

/// A step's name and image and a state's group are told to every reader where
/// the workflow writes them out, the image also by its short name.
#[tokio::test]
async fn a_text_the_workflow_writes_out_is_told_to_every_reader() {
    for state in [WRITTEN, SHORT_IMAGE] {
        let served = Served::of(state, AS_WRITTEN).await;
        let [_, logs, steps] = served.reads();
        for bearer in ["reads", "reads-with-output"] {
            let (_, logs) = served.get(&logs, Some(bearer)).await;
            let (_, steps) = served.get(&steps, Some(bearer)).await;
            assert_names(&logs, &steps, AS_WRITTEN);
        }
    }
}

/// A text that is filled in when the run comes to it may hold what an earlier
/// step put out, so it takes the scope for output. So does one that is not
/// what the stored workflow writes, as after the version was registered again.
#[tokio::test]
async fn a_text_filled_in_by_the_run_takes_the_logs_scope() {
    let filled_in = Held {
        step: PRINTED,
        image: PRINTED,
        group: PRINTED,
    };
    let group_written = Held {
        group: "deploy",
        ..filled_in
    };
    for (state, held) in [
        (FILLED_IN, filled_in),
        (WRITTEN, filled_in),
        (ONE_FILLED_IN, group_written),
    ] {
        let served = Served::of(state, held).await;
        let [_, logs, steps] = served.reads();

        let (status, answer) = served.get(&logs, Some("reads")).await;
        assert_eq!(status, 200, "{state}: {answer}");
        assert!(!answer.to_string().contains(PRINTED), "{state}: {answer}");
        let left_out = answer["left_out"]["fields"].as_array().unwrap();
        for (field, text) in [
            ("name", held.step),
            ("image", held.image),
            ("group", held.group),
        ] {
            let said = left_out.contains(&json!(field));
            assert_eq!(said, text == PRINTED, "{state}: {field}");
        }
        let group = &answer["events"][0]["details"]["group"];
        assert_eq!(*group == "deploy", held.group == "deploy", "{state}");

        let (status, answer) = served.get(&steps, Some("reads")).await;
        assert_eq!(status, 200, "{state}: {answer}");
        assert!(!answer.to_string().contains(PRINTED), "{state}: {answer}");
        assert_eq!(
            answer["left_out"],
            json!({"fields": ["error", "step", "image"], "needs": "workflow:logs"}),
            "{state}"
        );

        let (_, logs) = served.get(&logs, Some("reads-with-output")).await;
        let (_, steps) = served.get(&steps, Some("reads-with-output")).await;
        assert_names(&logs, &steps, held);
        assert_eq!(logs.get("left_out"), None);
        assert_eq!(steps.get("left_out"), None);
    }
}

/// The fields of a run's steps that every reader of the run is told.
const STEPS_TOLD: [&str; 49] = [
    "execution_id",
    "workflow_name",
    "status",
    "created_at",
    "started_at",
    "ended_at",
    "start",
    "origin",
    "origin.kind",
    "origin.run_id",
    "origin.event",
    "origin.tree",
    "origin.lane",
    "origin.cut",
    "origin.revision",
    "steps",
    "steps.name",
    "steps.kind",
    "steps.needs",
    "steps.transitions",
    "steps.state",
    "steps.doing",
    "steps.since",
    "steps.visits",
    "steps.visits.visit",
    "steps.visits.state",
    "steps.visits.entered_at",
    "steps.visits.ended_at",
    "steps.visits.child_execution_id",
    "steps.visits.attempts",
    "steps.visits.attempts.log",
    "steps.visits.attempts.attempt",
    "steps.visits.attempts.phase",
    "steps.visits.attempts.server",
    "steps.visits.attempts.server.id",
    "steps.visits.attempts.server.name",
    "steps.visits.attempts.container",
    "steps.visits.attempts.image_digest",
    "steps.visits.attempts.cpu_millis",
    "steps.visits.attempts.memory",
    "steps.visits.attempts.accepted_at",
    "steps.visits.attempts.started_at",
    "steps.visits.attempts.ended_at",
    "steps.visits.attempts.exit_code",
    "steps.visits.attempts.out_of_memory",
    "steps.visits.attempts.output",
    "steps.visits.attempts.output.bytes",
    "steps.visits.attempts.output.left_out",
    "steps.visits.attempts.output.ended",
];
/// Those that are told where the workflow writes them out.
const STEPS_WRITTEN: [&str; 2] = ["steps.visits.attempts.step", "steps.visits.attempts.image"];
/// Those that hold output.
const STEPS_PUT_OUT: [&str; 3] = ["error", "steps.visits.error", "steps.visits.attempts.error"];

/// The path of each field `of` has below `at`, those of its lists' members
/// included.
fn fields_of(of: &Value, at: &str, found: &mut BTreeSet<String>) {
    match of {
        Value::Object(fields) => {
            for (name, value) in fields {
                let path = match at {
                    "" => name.clone(),
                    _ => format!("{at}.{name}"),
                };
                fields_of(value, &path, found);
                found.insert(path);
            }
        }
        Value::Array(members) => {
            for member in members {
                fields_of(member, at, found);
            }
        }
        _ => {}
    }
}

/// Each field of a run's steps, of whichever kind, is in one of the three
/// lists: a new one fails here until it is.
#[tokio::test]
async fn every_field_of_a_runs_steps_is_told_or_is_output() {
    let served = Served::of(&format!("{WRITTEN}{OTHER_KINDS}"), AS_WRITTEN).await;
    let [_, _, steps] = served.reads();
    let listed = |lists: &[&[&str]]| -> BTreeSet<String> {
        lists.concat().into_iter().map(str::to_string).collect()
    };

    let (_, answer) = served.get(&steps, Some("reads-with-output")).await;
    let visited = answer["steps"].as_array().unwrap();
    assert_eq!(visited.len(), 4, "{answer}");
    for step in visited {
        assert_ne!(step["visits"], json!([]), "{step}");
    }
    let mut found = BTreeSet::new();
    fields_of(&answer, "", &mut found);
    assert_eq!(
        found,
        listed(&[&STEPS_TOLD, &STEPS_WRITTEN, &STEPS_PUT_OUT])
    );

    let (_, answer) = served.get(&steps, Some("reads")).await;
    let mut found = BTreeSet::new();
    fields_of(&answer, "", &mut found);
    let says_so = ["left_out", "left_out.fields", "left_out.needs"];
    assert_eq!(found, listed(&[&STEPS_TOLD, &STEPS_WRITTEN, &says_so]));
}

#[tokio::test]
async fn each_read_needs_a_caller_of_the_runs_workspace_with_the_read_scope() {
    let served = Served::new().await;
    for path in served.reads() {
        for bearer in ["logs-alone", "lists"] {
            let (status, answer) = served.get(&path, Some(bearer)).await;
            assert_eq!(status, 403, "{bearer} {path}: {answer}");
            assert_eq!(answer["required"], "workflow:read");
        }
        let (status, answer) = served.get(&path, Some("stranger")).await;
        assert_eq!(status, 404, "{path}: {answer}");
        let (status, _) = served.get(&path, None).await;
        assert_eq!(status, 401, "{path} with no bearer");
    }
}

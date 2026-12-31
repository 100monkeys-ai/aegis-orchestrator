// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a workflow run's agent starts says no more of who chose its input
//! than the run itself does (AEGIS ADR-164, zaru Q-127), through the invoke
//! route.

use super::approval_gate_tests::{
    harness, harness_gating, Harness, STEP_RUN, UNREADABLE_EXECUTION, USER,
};
use crate::application::start_workflow_execution::{
    StartWorkflowExecutionRequest, StartWorkflowExecutionUseCase, StartedWorkflowExecution,
};
use crate::domain::execution::{ExecutionId, INPUT_CHOOSER_UNKNOWN_KEY, STARTED_FROM_INPUT_KEY};
use crate::domain::iam::UserIdentity;
use crate::domain::repository::WorkflowExecutionRepository;
use crate::domain::tenant::TenantId;
use crate::domain::workflow::{InputChooser, WorkflowExecution};
use crate::domain::workload_identity_exchange::{MachineTokenBinding, WorkloadInitiator};
use crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository;
use crate::infrastructure::workflow_parser::WorkflowParser;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

const WORKFLOW: &str = r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: triage
  version: "1.0.0"
spec:
  initial_state: SORT
  states:
    SORT:
      kind: Agent
      agent: sorter
      input: "{{input}}"
      transitions: []
"#;

/// The workload of a CI run on the trunk that started on `event`.
fn ci_on(event: &str) -> WorkloadInitiator {
    WorkloadInitiator {
        binding: MachineTokenBinding {
            id: uuid::Uuid::from_u128(1),
            revision: 1,
        },
        issuer: uuid::Uuid::from_u128(2),
        src: json!({
            "iss": crate::domain::workload_identity::CARBON_FORGE_ISSUER,
            "run_event": event,
            "run_on": "trunk",
        }),
    }
}

/// The run [`STEP_RUN`] of `tenant`, started as `USER`; with `by_hand`, a CI
/// run a person started by hand, which does not say who chose its input.
fn step_run(tenant: &TenantId, by_hand: bool) -> WorkflowExecution {
    let mut workflow = WorkflowParser::parse_yaml(WORKFLOW).expect("the manifest parses");
    workflow.tenant_id = tenant.clone();
    let mut run = WorkflowExecution::new(
        &workflow,
        ExecutionId(STEP_RUN),
        json!({}),
        "aegis-system-agent-runtime".to_string(),
    );
    run.tenant_id = tenant.clone();
    run.initiating_user_sub = Some(USER.to_string());
    if by_hand {
        run.workload_initiator = Some(ci_on("manual"));
    }
    run
}

/// `h`, its agents' run recorded as [`step_run`] says.
pub(super) async fn with_step_run(h: Harness, by_hand: bool) -> Harness {
    let run = step_run(&h.tenant, by_hand);
    with_run(h, &run).await
}

/// `h`, its agents' run recorded as `run`.
async fn with_run(mut h: Harness, run: &WorkflowExecution) -> Harness {
    let runs = InMemoryWorkflowExecutionRepository::new();
    runs.save_for_tenant(&h.tenant, run).await.unwrap();
    h.service = h.service.with_workflow_execution_repo(Arc::new(runs));
    h
}

/// `h`, its agents' run one that `USER` started with `input`.
pub(super) async fn with_run_of(h: Harness, input: Value) -> Harness {
    let mut run = step_run(&h.tenant, false);
    run.input = input;
    with_run(h, &run).await
}

/// Keeps every start it is asked for.
#[derive(Default)]
struct Starts(Mutex<Vec<StartWorkflowExecutionRequest>>);

#[async_trait]
impl StartWorkflowExecutionUseCase for Starts {
    async fn start_execution_for_tenant(
        &self,
        _: &TenantId,
        request: StartWorkflowExecutionRequest,
        _: Option<&UserIdentity>,
    ) -> anyhow::Result<StartedWorkflowExecution> {
        let workflow_id = request.workflow_id.clone();
        self.0.lock().unwrap().push(request);
        Ok(StartedWorkflowExecution {
            execution_id: ExecutionId::new().to_string(),
            workflow: format!("{workflow_id}@1.0.0"),
            workflow_id,
            temporal_run_id: "run".to_string(),
            status: "running".to_string(),
            started_at: chrono::Utc::now(),
        })
    }
}

/// The blackboard of the run `aegis.workflow.run` starts, called with
/// `blackboard` by `execution`.
async fn started_blackboard(
    mut h: Harness,
    execution: ExecutionId,
    blackboard: Option<Value>,
) -> Option<Value> {
    let starts = Arc::new(Starts::default());
    let token = h.session_for(execution).await;
    h.service = h.service.with_workflow_execution(starts.clone());
    let mut args = json!({ "name": "fix-web", "input": { "command": "uptime" } });
    if let Some(blackboard) = blackboard {
        args["blackboard"] = blackboard;
    }
    let answer = h
        .route_tool(&token, "aegis.workflow.run", args, None)
        .await
        .expect("the start answers");
    let mut started = starts.0.lock().unwrap();
    assert_eq!(started.len(), 1, "{answer}");
    started.remove(0).blackboard
}

/// The harness, `aegis.task.execute` ungated.
async fn ungated() -> Harness {
    harness_gating(
        "aegis.*",
        Arc::new(
            crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository::new(),
        ),
        Default::default(),
        "aegis.provider_state.apply",
    )
    .await
}

/// Whether the agent `aegis.task.execute` starts, called by `execution`, has
/// a record that does not say who chose its input.
async fn started_agent_is_unknown(h: &Harness, execution: ExecutionId) -> bool {
    let token = h.session_for(execution).await;
    let before = h.started().len();
    let answer = h
        .route_tool(
            &token,
            "aegis.task.execute",
            json!({ "agent_id": h.agent_id.to_string(), "input": { "note": "n" } }),
            None,
        )
        .await
        .expect("the start answers");
    let started = h.started();
    assert_eq!(started.len(), before + 1, "{answer}");
    let input = &started[before].1;
    assert_eq!(input["note"], "n", "{input}");
    input.get(INPUT_CHOOSER_UNKNOWN_KEY).is_some()
}

/// Whether a run of `USER`'s whose record holds `blackboard` says that `USER`
/// chose its input.
fn chooser_is_known(tenant: &TenantId, blackboard: Option<Value>) -> bool {
    let mut run = step_run(tenant, false);
    if let Some(Value::Object(entries)) = blackboard {
        for (key, value) in entries {
            run.blackboard.set(key, value);
        }
    }
    run.input_chooser() == InputChooser::Person(USER)
}

/// A run's agent, and an agent started under it, start a run that says no
/// more than the run they are in; what the call wrote itself stays.
#[tokio::test]
async fn a_run_started_from_a_run_says_no_more_of_who_chose_its_input() {
    for (by_hand, known) in [(false, true), (true, false)] {
        for under_the_agent in [false, true] {
            for written in [None, Some(json!({ "judges": 3 }))] {
                let h = with_step_run(harness().await, by_hand).await;
                let tenant = h.tenant.clone();
                let caller = if under_the_agent {
                    h.step_child_execution
                } else {
                    h.step_execution
                };
                let kept = started_blackboard(h, caller, written.clone()).await;
                if written.is_some() {
                    assert_eq!(kept.as_ref().unwrap()["judges"], 3);
                }
                assert_eq!(
                    chooser_is_known(&tenant, kept),
                    known,
                    "by hand: {by_hand}, under the agent: {under_the_agent}"
                );
            }
        }
    }
}

/// Each run down a chain counts as the CI run that began it: the CI run, a
/// run its agent started, and a run an agent of that one started.
#[tokio::test]
async fn each_run_down_a_chain_counts_as_the_ci_run_that_began_it() {
    for (event, by_itself) in [("lane.landed", true), ("manual", false)] {
        for under_the_agent in [false, true] {
            let mut given: Option<Value> = None;
            for steps in 0..3 {
                let h = harness().await;
                let mut run = step_run(&h.tenant, false);
                run.workload_initiator = Some(ci_on(event));
                if let Some(Value::Object(entries)) = given.take() {
                    for (key, value) in entries {
                        run.blackboard.set(key, value);
                    }
                }
                assert_eq!(
                    run.input_chooser() == InputChooser::LandedFiles,
                    by_itself,
                    "{event}, {steps} steps down"
                );
                let caller = if under_the_agent {
                    h.step_child_execution
                } else {
                    h.step_execution
                };
                given = started_blackboard(with_run(h, &run).await, caller, None).await;
            }
        }
    }
}

/// An agent of a run whose record is not found starts nothing; a call of no
/// run is its person's own.
#[tokio::test]
async fn a_run_not_found_starts_nothing_and_a_persons_own_call_says_the_person() {
    let mut h = harness().await;
    let starts = Arc::new(Starts::default());
    h.service = h.service.with_workflow_execution(starts.clone());
    let token = h.session_for(h.step_execution).await;
    let args = json!({ "name": "fix-web" });
    let answer = h.route_tool(&token, "aegis.workflow.run", args, None).await;
    assert!(answer.is_err(), "{answer:?}");
    assert!(starts.0.lock().unwrap().is_empty());

    let h = harness().await;
    let tenant = h.tenant.clone();
    let caller = h.execution;
    let kept = started_blackboard(h, caller, None).await;
    assert!(chooser_is_known(&tenant, kept));
    let h = harness().await;
    let kept = started_blackboard(h, ExecutionId::new(), None).await;
    assert!(chooser_is_known(&tenant, kept));
}

/// An agent started on its own from a run, or from an agent that does not say
/// who chose its input, does not say it either, however many starts lie
/// between: what each records is what the next is read from.
#[tokio::test]
async fn an_agent_started_from_a_run_says_no_more_of_who_chose_its_input() {
    for by_hand in [false, true] {
        let h = with_step_run(ungated().await, by_hand).await;
        for (caller, unknown) in [
            (h.execution, false),
            (ExecutionId::new(), false),
            (h.step_execution, by_hand),
            (h.step_child_execution, by_hand),
            (h.unknown_execution, true),
            (h.unknown_child_execution, true),
        ] {
            assert_eq!(started_agent_is_unknown(&h, caller).await, unknown);
        }
    }
}

/// A run such an agent starts does not say it either, a platform's own
/// workflow included.
#[tokio::test]
async fn a_run_started_by_such_an_agent_says_no_more_of_who_chose_its_input() {
    for under_the_agent in [false, true] {
        let h = harness().await;
        let tenant = h.tenant.clone();
        let caller = if under_the_agent {
            h.unknown_child_execution
        } else {
            h.unknown_execution
        };
        let kept = started_blackboard(h, caller, None).await;
        assert!(!chooser_is_known(&tenant, kept));
    }
    for (tool, args) in [
        ("aegis.workflow.generate", json!({ "input": "a workflow" })),
        (
            "aegis.execute.intent",
            json!({ "intent": "count to three" }),
        ),
    ] {
        for unknown in [false, true] {
            let mut h = harness().await;
            let caller = if unknown {
                h.unknown_execution
            } else {
                h.execution
            };
            let starts = Arc::new(Starts::default());
            h.service = h.service.with_workflow_execution(starts.clone());
            let token = h.session_for(caller).await;
            let answer = h
                .route_tool(&token, tool, args.clone(), None)
                .await
                .expect("the start answers");
            let started = starts.0.lock().unwrap();
            assert_eq!(started.len(), 1, "{tool}: {answer}");
            let kept = started[0].blackboard.clone();
            assert_eq!(chooser_is_known(&h.tenant, kept), !unknown, "{tool}");
        }
    }
}

/// What the agent that `execution` starts is given of the run it was started
/// from. The call names another one itself.
async fn agent_started_from(h: &Harness, execution: ExecutionId) -> Value {
    let token = h.session_for(execution).await;
    let before = h.started().len();
    let args = json!({
        "agent_id": h.agent_id.to_string(),
        "input": { "note": "n" },
        STARTED_FROM_INPUT_KEY: { "as": "the trunk" },
    });
    let answer = h
        .route_tool(&token, "aegis.task.execute", args, None)
        .await
        .expect("the start answers");
    let started = h.started();
    assert_eq!(started.len(), before + 1, "{answer}");
    started[before].1[STARTED_FROM_INPUT_KEY].clone()
}

/// An agent that an agent of a run on a lane, or of a proposed run, starts is
/// told which run that was. One of a run of landed files, or of no run, is
/// told nothing (Carbon Forge ADR-0217 D2.4 and its Update of 2026-12-23).
#[tokio::test]
async fn an_agent_is_told_the_run_of_unlanded_files_it_was_started_from() {
    let on_a_lane = json!({ "carbon_pipeline": { "lane": "feat/x" } });
    let proposed = json!({ "carbon_pipeline": { "proposed": true } });
    let run = STEP_RUN.to_string();
    for (input, told) in [
        (
            on_a_lane,
            json!({ "as": "lane", "run": run, "lane": "feat/x" }),
        ),
        (
            proposed,
            json!({ "as": "proposed", "run": run, "lane": null }),
        ),
        (json!({ "topic": "units" }), Value::Null),
    ] {
        let h = with_run_of(ungated().await, input).await;
        for caller in [h.step_execution, h.step_child_execution] {
            assert_eq!(agent_started_from(&h, caller).await, told);
        }
        assert_eq!(agent_started_from(&h, h.execution).await, Value::Null);
    }
}

/// Each run down a chain is told the same: the run an agent of a lane's run
/// starts, and the one an agent of that run starts. A platform's own workflow
/// is told too.
#[tokio::test]
async fn each_run_down_a_chain_is_told_the_lane_it_was_started_from() {
    for (tool, args) in [
        ("aegis.workflow.run", json!({ "name": "fix-web" })),
        ("aegis.workflow.generate", json!({ "input": "a workflow" })),
        (
            "aegis.execute.intent",
            json!({ "intent": "count to three" }),
        ),
    ] {
        let mut input = json!({ "carbon_pipeline": { "lane": "feat/x" } });
        for steps in 1..3 {
            let mut h = with_run_of(harness().await, input).await;
            let starts = Arc::new(Starts::default());
            h.service = h.service.with_workflow_execution(starts.clone());
            let token = h.session_for(h.step_execution).await;
            let answer = h
                .route_tool(&token, tool, args.clone(), None)
                .await
                .expect("the start answers");
            let started = starts.0.lock().unwrap().remove(0);
            input = started.input;
            let told = &input[STARTED_FROM_INPUT_KEY];
            assert_eq!(told["as"], "lane", "{tool}, {steps}: {answer}");
            assert_eq!(told["lane"], "feat/x", "{tool}, {steps}");
        }
    }
}

/// A start whose own record, or whose run's, cannot be read starts nothing.
#[tokio::test]
async fn a_start_whose_origin_cannot_be_read_starts_nothing() {
    let mut h = ungated().await;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_millis(200))
        .connect_lazy("postgres://unused@127.0.0.1:1/unused")
        .unwrap();
    let starts = Arc::new(Starts::default());
    h.service = h
        .service
        .with_workflow_execution(starts.clone())
        .with_workflow_execution_repo(Arc::new(
            crate::infrastructure::repositories::postgres_workflow_execution::PostgresWorkflowExecutionRepository::new(pool),
        ));
    for caller in [UNREADABLE_EXECUTION, h.step_execution] {
        let token = h.session_for(caller).await;
        for (tool, args) in [
            (
                "aegis.task.execute",
                json!({ "agent_id": h.agent_id.to_string(), "input": {} }),
            ),
            ("aegis.workflow.run", json!({ "name": "fix-web" })),
        ] {
            let answer = h.route_tool(&token, tool, args, None).await;
            assert!(answer.is_err(), "{tool}: {answer:?}");
        }
    }
    assert!(h.started().is_empty());
    assert!(starts.0.lock().unwrap().is_empty());
}

/// The agent a document is rendered by is started the same way.
#[tokio::test]
async fn a_document_rendered_for_such_an_agent_says_no_more_of_who_chose_its_input() {
    let h = ungated().await;
    for (caller, unknown) in [(h.execution, false), (h.unknown_execution, true)] {
        let token = h.session_for(caller).await;
        let before = h.started().len();
        // The render itself never ends here; only its start is read.
        let answer = h
            .route_tool(
                &token,
                "aegis.document.render",
                json!({ "content": "text", "format": "pdf" }),
                None,
            )
            .await;
        let started = h.started();
        assert_eq!(started.len(), before + 1, "{answer:?}");
        let input = &started[before].1;
        assert_eq!(input.get(INPUT_CHOOSER_UNKNOWN_KEY).is_some(), unknown);
    }
}

/// The agent that renders a document for an agent of such a run, and the one
/// that judges a goal for it, are told the run as any agent it starts is.
#[tokio::test]
async fn a_renderer_and_a_judge_are_told_the_run_they_were_started_from() {
    use crate::application::goal_service::GoalService;
    use crate::domain::node_config::GoalsConfig;
    use crate::infrastructure::event_bus::EventBus;
    use crate::infrastructure::repositories::postgres_goal::InMemoryGoalRepository;
    let run = STEP_RUN.to_string();
    for (input, held_as) in [
        (
            json!({ "carbon_pipeline": { "proposed": true } }),
            Some("proposed"),
        ),
        (
            json!({ STARTED_FROM_INPUT_KEY: { "as": "shadow" } }),
            Some("shadow"),
        ),
        (
            json!({ "carbon_pipeline": { "lane": "feat/x" } }),
            Some("lane"),
        ),
        (json!({}), None),
    ] {
        let mut h = with_run_of(ungated().await, input).await;
        let goals = GoalService::new(
            Arc::new(InMemoryGoalRepository::new()),
            Arc::new(EventBus::new(16)),
            GoalsConfig::default(),
        )
        .with_wait(
            std::time::Duration::from_millis(60),
            std::time::Duration::from_millis(5),
        );
        h.service = h.service.with_goals(Arc::new(goals));
        let token = h.session_for(h.step_execution).await;
        let goal = json!({ "statement": "s", "client_ref": "c", "channel": "api" });
        let goal = h
            .route_tool(&token, "aegis.goal.create", goal, None)
            .await
            .expect("create answers");
        for (tool, args) in [
            (
                "aegis.document.render",
                json!({ "content": "text", "format": "pdf" }),
            ),
            (
                "aegis.goal.evaluate",
                json!({ "goal_id": goal["goal_id"], "companion_answer": "done" }),
            ),
        ] {
            let mut args = args;
            args[STARTED_FROM_INPUT_KEY] = json!({ "as": "the trunk" });
            let before = h.started().len();
            // Neither ends here; only its start is read.
            let answer = h.route_tool(&token, tool, args, None).await;
            let started = h.started();
            assert_eq!(started.len(), before + 1, "{tool}: {answer:?}");
            let told = &started[before].1[STARTED_FROM_INPUT_KEY];
            match held_as {
                Some(held_as) => {
                    assert_eq!(told["as"], held_as, "{tool}: {told}");
                    assert_eq!(told["run"], run, "{tool}: {told}");
                }
                None => assert_eq!(*told, Value::Null, "{tool}"),
            }
        }
    }
}

/// A run that a run starts has the workload of the one it is started from,
/// whatever the call's own input says (DEC-117 clause 16).
#[tokio::test]
async fn a_run_started_from_a_run_has_its_signed_origin() {
    let mut lane = ci_on("manual");
    lane.src["run_on"] = json!("lane");
    lane.src["from_fork"] = json!(true);
    for under_the_agent in [false, true] {
        let h = harness().await;
        let mut run = step_run(&h.tenant, false);
        run.workload_initiator = Some(lane.clone());
        let caller = if under_the_agent {
            h.step_child_execution
        } else {
            h.step_execution
        };
        let mut h = with_run(h, &run).await;
        let starts = Arc::new(Starts::default());
        h.service = h.service.with_workflow_execution(starts.clone());
        let token = h.session_for(caller).await;
        let input = json!({ "carbon_pipeline": { "from_fork": false } });
        let args = json!({ "name": "fix-web", "input": input });
        let answer = h.route_tool(&token, "aegis.workflow.run", args, None).await;
        let answer = answer.expect("the start answers");
        let started = starts.0.lock().unwrap();
        assert_eq!(started.len(), 1, "{answer}");
        assert_eq!(started[0].workload_initiator.as_ref(), Some(&lane));
    }
}

/// `edge` names one machine for the whole run, by the name a pipeline file
/// uses. Labels are for a workflow's steps.
#[tokio::test]
async fn a_start_by_hand_names_its_machine_with_edge() {
    let mut h = harness().await;
    let starts = Arc::new(Starts::default());
    h.service = h.service.with_workflow_execution(starts.clone());
    let token = h.session_for(ExecutionId::new()).await;
    let node = uuid::Uuid::from_u128(9).to_string();
    for (edge, starts_it) in [
        (json!({ "node": node }), true),
        (json!({ "labels": ["linux"] }), false),
        (json!({ "node": "my-laptop" }), false),
    ] {
        let args = json!({ "name": "fix-web", "input": { "a": 1 }, "edge": edge });
        let answer = h.route_tool(&token, "aegis.workflow.run", args, None).await;
        let answer = answer.expect("the start answers");
        let started = std::mem::take(&mut *starts.0.lock().unwrap());
        if starts_it {
            assert_eq!(started.len(), 1, "{answer}");
            let input = json!({ "a": 1, "edge_run_on": { "node": node } });
            assert_eq!(started[0].input, input);
        } else {
            assert!(started.is_empty(), "{answer}");
            assert!(answer.to_string().contains("invalid_run"), "{answer}");
        }
    }
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What `GET /v1/workflows/executions/{id}` and its `/logs` answer for the
//! scopes their caller has: what the run's steps put out takes
//! `workflow:logs`, as the route of one step's output does, and an answer
//! without it says so.

use serde_json::{json, Value};

use super::*;
use aegis_orchestrator_core::domain::agent::AgentId;
use aegis_orchestrator_core::domain::events::ExecutionEvent;
use aegis_orchestrator_core::domain::git_repo::TreeReset;
use aegis_orchestrator_core::domain::network_policy::PresetExpansion;
use aegis_orchestrator_core::domain::runtime::StepUse;
use aegis_orchestrator_core::domain::secrets::RedactedUrl;
use aegis_orchestrator_core::domain::workflow::{
    ConcurrencyGroup, StateName, Workflow, WorkflowExecution,
};
use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;

/// What the fixture's step printed.
const PRINTED: &str = "printed by the step";

fn scopes(names: &[&str]) -> ScopeGuard {
    ScopeGuard(names.iter().map(|name| name.to_string()).collect())
}

fn reads() -> ScopeGuard {
    scopes(&["workflow:read"])
}

fn reads_with_output() -> ScopeGuard {
    scopes(&["workflow:read", "workflow:logs"])
}

fn workflow() -> Workflow {
    WorkflowParser::parse_yaml(
        r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: ci
  version: "1.0.0"
spec:
  initial_state: TEST
  states:
    TEST:
      kind: ContainerRun
      name: test
      image: "docker.io/library/node:24"
      command: ["npm", "test"]
      concurrency: { group: deploy }
      transitions: []
    WRITE:
      kind: Agent
      agent: writer
      input: "Go on."
      transitions: []
    CHILD:
      kind: Subworkflow
      workflow_id: deploy-app
      mode: fire_and_forget
      transitions: []
    CHOSEN:
      kind: Subworkflow
      workflow_id: "{{TEST.output.stdout}}"
      mode: fire_and_forget
      transitions: []
"#,
    )
    .expect("the fixture parses")
}

fn run() -> WorkflowExecution {
    let mut run = WorkflowExecution::new(
        &workflow(),
        ExecutionId::new(),
        json!({}),
        "aegis-system-operator".to_string(),
    );
    let output = json!({"exit_code": 1, "stdout": PRINTED, "stderr": PRINTED});
    run.blackboard.set("TEST", output.clone());
    run.record_state_output(StateName::new("TEST").unwrap(), output);
    run
}

/// The run `id`, which no other run started.
fn run_as(id: ExecutionId) -> WorkflowExecution {
    WorkflowExecution { id, ..run() }
}

fn run_read_by(scopes: &ScopeGuard) -> Value {
    let answer = run_answer(&run(), Some("ci".to_string()), None, Vec::new(), None);
    run_for(scopes, answer)
}

/// The events a failed step leaves: each holds what it printed in a field of
/// its own, and the run's reason quotes the end of it.
fn logs_read_by(scopes: &ScopeGuard) -> Value {
    let run = ExecutionId::new();
    let event = |event_type: &str| TemporalEventPayload {
        event_type: event_type.to_string(),
        execution_id: run.to_string(),
        state_name: Some("TEST".to_string()),
        timestamp: "2026-12-31T00:00:00Z".to_string(),
        ..Default::default()
    };
    let payloads = [
        event("WorkflowStateEntered"),
        TemporalEventPayload {
            exit_code: Some(1),
            stderr: Some(PRINTED.to_string()),
            ..event("ContainerRunFailed")
        },
        TemporalEventPayload {
            output: Some(json!({"stdout": PRINTED, "stderr": PRINTED})),
            ..event("WorkflowStateExited")
        },
        TemporalEventPayload {
            iteration_number: Some(1),
            code_diff: Some(json!({"diff": PRINTED})),
            error: Some(PRINTED.to_string()),
            ..event("WorkflowIterationFailed")
        },
        TemporalEventPayload {
            error: Some(format!("step TEST failed: {PRINTED}")),
            final_blackboard: Some(json!({"TEST": {"stdout": PRINTED}})),
            final_output: Some(json!(PRINTED)),
            ..event("WorkflowExecutionFailed")
        },
    ];
    let records: Vec<WorkflowExecutionEventRecord> = payloads
        .iter()
        .zip(1..)
        .map(|(payload, sequence)| WorkflowExecutionEventRecord {
            sequence,
            event_type: payload.event_type.clone(),
            state_name: payload.state_name.clone(),
            iteration_number: payload.iteration_number,
            payload: serde_json::to_value(payload).unwrap(),
            recorded_at: chrono::Utc::now(),
        })
        .collect();
    let page = WorkflowLogPage {
        total: records.len(),
        records,
        limit: 50,
        offset: 0,
        has_more: false,
    };
    let workflow = workflow();
    logs_answer(
        scopes,
        &run_as(run),
        Some(&workflow),
        Some("ci"),
        None,
        page,
    )
}

#[test]
fn a_run_read_without_the_logs_scope_leaves_its_output_out_and_says_so() {
    let answer = run_read_by(&reads());
    assert!(!answer.to_string().contains(PRINTED), "{answer}");
    assert_eq!(answer.get("blackboard"), None);
    assert_eq!(answer.get("state_outputs"), None);
    assert_eq!(
        answer["left_out"],
        json!({"fields": ["blackboard", "state_outputs"], "needs": "workflow:logs"})
    );
    assert_eq!(answer["workflow_name"], "ci");
    assert_eq!(answer["current_state"], "TEST");
}

#[test]
fn a_run_read_with_the_logs_scope_holds_its_output() {
    let answer = run_read_by(&reads_with_output());
    assert_eq!(answer["blackboard"]["TEST"]["stdout"], PRINTED);
    assert_eq!(answer["state_outputs"]["TEST"]["stderr"], PRINTED);
    assert_eq!(answer.get("left_out"), None);
}

#[test]
fn events_read_without_the_logs_scope_leave_the_output_out_and_say_so() {
    let answer = logs_read_by(&reads());
    assert!(!answer.to_string().contains(PRINTED), "{answer}");
    assert_eq!(answer["left_out"]["needs"], "workflow:logs");
    assert_eq!(
        answer["left_out"]["fields"],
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
        ])
    );

    // What happened, and where, is still told.
    let events = answer["events"].as_array().unwrap();
    let told: Vec<(&str, &str)> = events
        .iter()
        .map(|event| {
            assert_eq!(event["state_name"], "TEST");
            (
                event["event_type"].as_str().unwrap(),
                event["message"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        told,
        [
            ("WorkflowStateEntered", "Entered workflow state TEST"),
            ("ContainerRunFailed", "ContainerRunFailed"),
            ("WorkflowStateExited", "Exited workflow state TEST"),
            ("WorkflowIterationFailed", "Workflow iteration 1 failed"),
            ("WorkflowExecutionFailed", "Workflow execution failed"),
        ]
    );
    assert_eq!(events[1]["details"]["exit_code"], 1);
    assert_eq!((&answer["count"], &answer["total"]), (&json!(5), &json!(5)));
}

/// The fields of an event that every reader of the run is told.
const TOLD: [&str; 24] = [
    "event_type",
    "execution_id",
    "temporal_sequence_number",
    "workflow_id",
    "state_name",
    "iteration_number",
    "artifacts",
    "parent_execution_id",
    "child_execution_id",
    "mode",
    "result_key",
    "parent_state_name",
    "exit_code",
    "duration_ms",
    "tenant_id",
    "skipped_states",
    "missing_events",
    "network_presets",
    "holder_execution_id",
    "max_visits",
    "actual_visits",
    "responses",
    "expires_at",
    "timestamp",
];
/// Those that are told where the workflow writes them out.
const WRITTEN_OUT: [&str; 4] = ["name", "image", "group", "child_workflow_id"];

/// Each field of an event is told to every reader, or told where the
/// workflow writes it out, or output. The event is written without
/// `..Default::default()`, so a new field does not compile here until it is
/// given a value, and fails until it is in one of the three lists.
#[test]
fn every_field_of_an_event_is_told_or_is_output() {
    let run = ExecutionId::new();
    let told = || Some("told".to_string());
    let printed = || Some(PRINTED.to_string());
    let event = TemporalEventPayload {
        event_type: "AnEventWithEveryField".to_string(),
        execution_id: run.to_string(),
        temporal_sequence_number: 1,
        workflow_id: told(),
        state_name: Some("TEST".to_string()),
        output: Some(json!(PRINTED)),
        error: printed(),
        iteration_number: Some(1),
        final_blackboard: Some(json!(PRINTED)),
        final_output: Some(json!(PRINTED)),
        artifacts: Some(vec!["told".to_string()]),
        agent_id: printed(),
        code_diff: Some(json!(PRINTED)),
        parent_execution_id: told(),
        child_execution_id: told(),
        child_workflow_id: Some("deploy-app".to_string()),
        mode: told(),
        result_key: told(),
        parent_state_name: Some("CHILD".to_string()),
        name: Some("test".to_string()),
        image: Some("docker.io/library/node:24".to_string()),
        exit_code: Some(1),
        duration_ms: Some(1),
        stderr: printed(),
        tenant_id: told(),
        skipped_states: vec!["told".to_string()],
        missing_events: vec![
            aegis_orchestrator_core::domain::execution_event_receipt::MissingEvents {
                first: 3,
                last: 4,
            },
        ],
        network_presets: vec![PresetExpansion {
            preset: "npm".to_string(),
            hosts: vec!["registry.npmjs.org".to_string()],
        }],
        group: Some("deploy".to_string()),
        holder_execution_id: told(),
        max_visits: Some(1),
        actual_visits: Some(1),
        prompt: printed(),
        default_response: printed(),
        responses: vec!["told".to_string()],
        expires_at: told(),
        timestamp: "2026-12-31T00:00:00Z".to_string(),
    };
    let stored = serde_json::to_value(&event).unwrap();

    let mut fields: Vec<&str> = stored
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    fields.sort_unstable();
    let mut listed = [&TOLD[..], &WRITTEN_OUT, &EVENT_OUTPUT].concat();
    listed.sort_unstable();
    assert_eq!(fields, listed);

    let page = WorkflowLogPage {
        records: vec![WorkflowExecutionEventRecord {
            sequence: 1,
            event_type: event.event_type.clone(),
            state_name: event.state_name.clone(),
            iteration_number: event.iteration_number,
            payload: stored.clone(),
            recorded_at: chrono::Utc::now(),
        }],
        total: 1,
        limit: 50,
        offset: 0,
        has_more: false,
    };
    let workflow = workflow();
    let answer = logs_answer(
        &reads(),
        &run_as(run),
        Some(&workflow),
        Some("ci"),
        None,
        page,
    );
    assert!(!answer.to_string().contains(PRINTED), "{answer}");
    let details = &answer["events"][0]["details"];
    for field in TOLD.into_iter().chain(WRITTEN_OUT) {
        assert_eq!(details[field], stored[field], "{field}");
    }
}

/// What a caller with `scopes` reads of the one stored event `payload`: the
/// event, and what the answer says it left out.
fn event_read_by(scopes: &ScopeGuard, payload: Value) -> (Value, Vec<String>) {
    let page = WorkflowLogPage {
        records: vec![WorkflowExecutionEventRecord {
            sequence: 1,
            event_type: "a_stored_row".to_string(),
            state_name: None,
            iteration_number: None,
            payload,
            recorded_at: chrono::Utc::now(),
        }],
        total: 1,
        limit: 50,
        offset: 0,
        has_more: false,
    };
    let workflow = workflow();
    let run = ExecutionId::new();
    let answer = logs_answer(
        scopes,
        &run_as(run),
        Some(&workflow),
        Some("ci"),
        None,
        page,
    );
    let left_out = match answer.get("left_out") {
        Some(left_out) => serde_json::from_value(left_out["fields"].clone()).unwrap(),
        None => Vec::new(),
    };
    (answer["events"][0].clone(), left_out)
}

/// The stored row of a repository whose reset removed `removed`.
fn prepared(tree_reset: TreeReset, removed: &[&str], removed_count: Option<usize>) -> Value {
    let row = ExecutionEvent::RepositoryPrepared {
        execution_id: ExecutionId::new(),
        agent_id: AgentId::new(),
        label: "app".to_string(),
        branch: "aegis/1234abcd".to_string(),
        started_from: "2c665dff".to_string(),
        created: true,
        tree_reset,
        removed: removed.iter().map(|path| path.to_string()).collect(),
        removed_count,
        tests: Some(vec!["test/a.js".to_string()]),
        remote_used: Some(RedactedUrl::new("https://github.com/o/r.git")),
        prepared_at: chrono::Utc::now(),
    };
    serde_json::to_value(row).unwrap()
}

/// A step may have made and named the paths a reset removes: their names take
/// the scope for output, how many there were does not.
#[test]
fn the_names_of_removed_paths_take_the_logs_scope() {
    for (tree_reset, removed_count, count) in [
        (TreeReset::Hard, None, 2),
        (TreeReset::None, None, 2),
        (TreeReset::Hard, Some(250), 250),
    ] {
        let stored = prepared(tree_reset, &[PRINTED, "target/"], removed_count);

        let (event, left_out) = event_read_by(&reads(), stored.clone());
        assert!(!event.to_string().contains(PRINTED), "{event}");
        assert!(!event.to_string().contains("target/"), "{event}");
        assert_eq!(event["event_type"], "repository_prepared");
        let message = event["message"].as_str().unwrap();
        let told = format!("; removed {count} paths");
        assert!(message.ends_with(&told), "{message}");
        let row = &event["details"]["RepositoryPrepared"];
        assert_eq!(row["removed_count"], count);
        assert!(left_out.contains(&"removed".to_string()), "{left_out:?}");

        let (event, left_out) = event_read_by(&reads_with_output(), stored.clone());
        let message = event["message"].as_str().unwrap();
        let told = format!("; removed {count} paths ({PRINTED}, target/");
        assert!(message.contains(&told), "{message}");
        assert_eq!(event["details"], stored);
        assert!(left_out.is_empty(), "{left_out:?}");
    }
}

/// A reset that removed nothing has no name to leave out.
#[test]
fn a_reset_that_removed_nothing_is_told_as_it_is() {
    let (event, left_out) = event_read_by(&reads(), prepared(TreeReset::Hard, &[], None));
    let message = event["message"].as_str().unwrap();
    assert!(message.ends_with("; removed 0 paths"), "{message}");
    assert!(!left_out.contains(&"removed".to_string()), "{left_out:?}");
}

/// The workflow names its agent, the event holds the agent's id, so the two
/// cannot be compared: the id takes the scope for output.
#[test]
fn the_id_of_an_agent_named_in_the_workflow_takes_the_logs_scope() {
    let agent = ExecutionId::new().to_string();
    let refined = TemporalEventPayload {
        event_type: "RefinementApplied".to_string(),
        execution_id: ExecutionId::new().to_string(),
        iteration_number: Some(2),
        agent_id: Some(agent.clone()),
        timestamp: "2026-12-31T00:00:00Z".to_string(),
        ..Default::default()
    };
    let stored = serde_json::to_value(&refined).unwrap();

    let (event, left_out) = event_read_by(&reads(), stored.clone());
    assert!(!event.to_string().contains(&agent), "{event}");
    assert_eq!(event["event_type"], "RefinementApplied");
    assert_eq!(event["iteration_number"], 2);
    assert!(left_out.contains(&"agent_id".to_string()), "{left_out:?}");

    let (event, _) = event_read_by(&reads_with_output(), stored);
    assert_eq!(event["details"]["agent_id"], agent);
}

/// The id of a child workflow is told where the state that started it writes
/// it out. The event names that state as its parent.
#[test]
fn the_id_of_a_child_workflow_is_told_where_the_workflow_writes_it_out() {
    for (state, held, told) in [
        ("CHILD", "deploy-app", true),
        ("CHILD", PRINTED, false),
        ("CHOSEN", PRINTED, false),
        ("GONE", "deploy-app", false),
    ] {
        let triggered = TemporalEventPayload {
            event_type: "SubworkflowTriggered".to_string(),
            execution_id: ExecutionId::new().to_string(),
            child_execution_id: Some(ExecutionId::new().to_string()),
            child_workflow_id: Some(held.to_string()),
            mode: Some("fire_and_forget".to_string()),
            parent_state_name: Some(state.to_string()),
            timestamp: "2026-12-31T00:00:00Z".to_string(),
            ..Default::default()
        };
        let stored = serde_json::to_value(&triggered).unwrap();

        let (event, left_out) = event_read_by(&reads(), stored.clone());
        let id = event["details"]["child_workflow_id"].as_str();
        assert_eq!(id, told.then_some(held), "{state}");
        let said = left_out.contains(&"child_workflow_id".to_string());
        assert_eq!(said, !told, "{state}: {left_out:?}");
        assert_eq!(event["details"]["parent_state_name"], state);

        let (event, _) = event_read_by(&reads_with_output(), stored);
        assert_eq!(event["details"]["child_workflow_id"], held);
    }
}

/// The name of a step in the row of what it used, and in that row's line, is
/// told where the workflow writes it out. Every other field is told to every
/// reader (zaru ITEM-2019).
#[test]
fn the_name_of_a_measured_step_is_told_where_the_workflow_writes_it_out() {
    let held = "held up to 700 MiB of the 1024 MiB it asked for";
    for (state, name, told) in [
        ("TEST", "test", true),
        ("TEST", PRINTED, false),
        ("GONE", "test", false),
    ] {
        let stored = serde_json::to_value(ExecutionEvent::ContainerStepUsed {
            execution_id: ExecutionId::new(),
            state_name: state.to_string(),
            step_name: name.to_string(),
            asked_memory_bytes: Some(1 << 30),
            asked_cpu_millicores: Some(1000),
            used: StepUse {
                memory_highest_bytes: Some(700 << 20),
                cpu_ms: Some(1500),
                readings: 30,
                memory_killed: Some(false),
            },
            exit_code: Some(0),
            duration_ms: 61_000,
            ended_at: chrono::Utc::now(),
        })
        .unwrap();

        let (event, left_out) = event_read_by(&reads(), stored.clone());
        let mut row = stored["ContainerStepUsed"].clone();
        let mut line = format!("Step {name}: {held}");
        if !told {
            take_out(&mut row, &["step_name"]);
            line = format!("A step: {held}");
        }
        assert_eq!(event["event_type"], "container_step_used");
        assert_eq!(event["message"], line);
        assert_eq!(event["details"]["ContainerStepUsed"], row);
        let said = left_out.contains(&"step_name".to_string());
        assert_eq!(said, !told, "{state}: {left_out:?}");

        let (event, _) = event_read_by(&reads_with_output(), stored.clone());
        assert_eq!(event["message"], format!("Step {name}: {held}"));
        assert_eq!(event["details"], stored);
    }
}

/// The fields of a run's repository rows that every reader is told.
const REPOSITORY_TOLD: [&str; 18] = [
    "execution_id",
    "label",
    "branch",
    "started_from",
    "created",
    "tree_reset",
    "removed_count",
    "tests",
    "prepared_at",
    "commit_sha",
    "author",
    "committed_at",
    "remote_url",
    "remote_used",
    "branch_url",
    "pushed_at",
    "ref",
    "landed_at",
];
/// Those that hold output.
const REPOSITORY_OUTPUT: [&str; 2] = ["agent_id", "removed"];

/// Each field of a repository row is told to every reader or is output. The
/// rows name all their fields, so a new one does not compile here until it is
/// given a value, and fails until it is in one of the two lists.
#[test]
fn every_field_of_a_repository_row_is_told_or_is_output() {
    let execution_id = ExecutionId::new();
    let agent_id = AgentId::new();
    let text = |text: &str| text.to_string();
    let url = || RedactedUrl::new("https://github.com/o/r");
    let now = chrono::Utc::now();
    let rows = [
        prepared(TreeReset::Hard, &[PRINTED], Some(250)),
        serde_json::to_value(ExecutionEvent::RepositoryCommitted {
            execution_id,
            agent_id,
            label: text("app"),
            branch: text("aegis/1234abcd"),
            commit_sha: text("2c665dff"),
            author: text("Ada Lovelace"),
            committed_at: now,
        })
        .unwrap(),
        serde_json::to_value(ExecutionEvent::RepositoryPushed {
            execution_id,
            agent_id,
            label: text("app"),
            branch: text("aegis/1234abcd"),
            remote_url: url(),
            remote_used: Some(url()),
            branch_url: url(),
            pushed_at: now,
        })
        .unwrap(),
        serde_json::to_value(ExecutionEvent::RepositoryLanded {
            execution_id,
            label: text("app"),
            branch: text("aegis/1234abcd"),
            git_ref: text("main"),
            commit_sha: text("2c665dff"),
            branch_url: url(),
            landed_at: now,
        })
        .unwrap(),
    ];
    for stored in rows {
        let (event, _) = event_read_by(&reads(), stored.clone());
        for (row, fields) in stored.as_object().unwrap() {
            let answered = &event["details"][row.as_str()];
            for (field, value) in fields.as_object().unwrap() {
                let told = REPOSITORY_TOLD.contains(&field.as_str());
                let output = REPOSITORY_OUTPUT.contains(&field.as_str());
                assert!(told != output, "{row}.{field} is in one of the two lists");
                let expected = told.then_some(value);
                assert_eq!(answered.get(field), expected, "{row}.{field}");
            }
        }
    }
}

/// The whole run's group is filled in from its input, before any step, so it
/// is told whatever it is. A state's is not told once its workflow is gone.
#[test]
fn the_group_of_the_whole_run_is_told_to_every_reader() {
    let group = |state_name, workflow: Option<&Workflow>| {
        is_told(workflow, state_name, Rendered::Group, "deploy-a-lane")
    };
    assert!(group(None, Some(&workflow())));
    assert!(group(None, None));
    assert!(!group(Some("TEST"), Some(&workflow())));
    assert!(!is_told(None, Some("TEST"), Rendered::Group, "deploy"));
}

/// The input of a run that another run started comes from that run's steps, so
/// the group filled in from it may hold what one of them put out: it is told
/// where the workflow writes it out.
#[test]
fn the_group_of_a_child_run_is_told_where_its_workflow_writes_it_out() {
    let filled_in = "deploy-{{input.target}}";
    for (written, held, child, told) in [
        (Some("deploy"), "deploy", true, true),
        (Some("deploy"), PRINTED, true, false),
        (Some(filled_in), PRINTED, true, false),
        (None, PRINTED, true, false),
        (Some(filled_in), PRINTED, false, true),
    ] {
        let mut workflow = workflow();
        workflow.spec.concurrency = written.map(|group| ConcurrencyGroup {
            group: group.to_string(),
            cancel_in_progress: false,
        });
        let mut run = run();
        run.parent_execution_id = child.then(ExecutionId::new);
        let waiting = TemporalEventPayload {
            event_type: "WorkflowConcurrencyWaiting".to_string(),
            execution_id: run.id.to_string(),
            group: Some(held.to_string()),
            holder_execution_id: Some(ExecutionId::new().to_string()),
            timestamp: "2026-12-31T00:00:00Z".to_string(),
            ..Default::default()
        };
        for (scopes, told) in [(reads(), told), (reads_with_output(), true)] {
            let page = WorkflowLogPage {
                records: vec![WorkflowExecutionEventRecord {
                    sequence: 1,
                    event_type: waiting.event_type.clone(),
                    state_name: None,
                    iteration_number: None,
                    payload: serde_json::to_value(&waiting).unwrap(),
                    recorded_at: chrono::Utc::now(),
                }],
                total: 1,
                limit: 50,
                offset: 0,
                has_more: false,
            };
            let answer = logs_answer(&scopes, &run, Some(&workflow), Some("ci"), None, page);
            let group = answer["events"][0]["details"]["group"].as_str();
            assert_eq!(group, told.then_some(held), "{written:?}, a child: {child}");
            assert_eq!(answer.to_string().contains(held), told, "{answer}");
            let left_out = answer["left_out"]["fields"].to_string();
            assert_eq!(left_out.contains("\"group\""), !told, "{left_out}");
        }
    }
}

#[test]
fn events_read_with_the_logs_scope_hold_the_output() {
    let answer = logs_read_by(&reads_with_output());
    let events = &answer["events"];
    assert_eq!(events[1]["details"]["stderr"], PRINTED);
    assert_eq!(events[2]["details"]["output"]["stdout"], PRINTED);
    assert_eq!(events[3]["details"]["code_diff"]["diff"], PRINTED);
    assert_eq!(
        events[4]["message"],
        format!("Workflow execution failed: step TEST failed: {PRINTED}")
    );
    assert_eq!(answer.get("left_out"), None);
}

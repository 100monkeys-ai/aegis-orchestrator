// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The orchestrator's side of `ExecutionEvents` (AEGIS ADR-170 D2,
//! CLAUSE-973): each event the worker publishes is applied once per
//! (execution, sequence), a repeat is answered as the first was, and an event
//! ahead of the sequence waits for the one before it. The request names the
//! run's tenant, and a run of another tenant is refused (ADR-171 D3). States
//! entered and exited keep the run's running states (ADR-015 Update of
//! 2026-12-19, item 9), a cancellation the worker reports ends the run
//! cancelled (ADR-050 Update E4), and a step's output chunk is published once
//! (E5).

use aegis_orchestrator_core::application::execution_events::{
    Applied, ExecutionEventIntake, IntakeError,
};
use aegis_orchestrator_core::domain::events::ContainerRunEvent;
use aegis_orchestrator_core::domain::execution::{ExecutionId, ExecutionStatus};
use aegis_orchestrator_core::domain::execution_event_receipt::{OutputChunk, OutputStream};
use aegis_orchestrator_core::domain::repository::WorkflowExecutionRepository;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::{
    StateKind, StateName, TransitionCondition, TransitionRule, Workflow, WorkflowExecution,
    WorkflowMetadata, WorkflowSpec, WorkflowState,
};
use aegis_orchestrator_core::infrastructure::event_bus::{DomainEvent, EventBus};
use aegis_orchestrator_core::infrastructure::repositories::{
    InMemoryExecutionEventReceipts, InMemoryWorkflowExecutionRepository,
};
use aegis_orchestrator_core::infrastructure::{TemporalEventListener, TemporalEventPayload};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;

fn system_state(target: Option<&str>) -> WorkflowState {
    WorkflowState {
        kind: StateKind::System {
            command: "true".to_string(),
            env: HashMap::new(),
            workdir: None,
        },
        transitions: target
            .map(|target| {
                vec![TransitionRule {
                    condition: TransitionCondition::Always,
                    target: StateName::new(target).unwrap(),
                    feedback: None,
                }]
            })
            .unwrap_or_default(),
        timeout: None,
        max_state_visits: None,
        outcome: Default::default(),
        needs: Vec::new(),
        concurrency: None,
        services: Vec::new(),
        artifacts: None,
        cache: None,
        environment: None,
    }
}

fn workflow() -> Workflow {
    let mut states = HashMap::new();
    states.insert(StateName::new("BUILD").unwrap(), system_state(Some("END")));
    states.insert(StateName::new("LINT").unwrap(), system_state(Some("END")));
    states.insert(StateName::new("END").unwrap(), system_state(None));
    Workflow::new(
        WorkflowMetadata {
            name: "execution-events".to_string(),
            version: Some("1.0.0".to_string()),
            description: None,
            labels: HashMap::new(),
            annotations: HashMap::new(),
            input_schema: None,
            output_schema: None,
            output_template: None,
        },
        WorkflowSpec {
            initial_state: StateName::new("BUILD").unwrap(),
            context: HashMap::new(),
            states,
            storage: Default::default(),
            max_total_transitions: None,
            timeout: None,
            default_schedule: None,
            repositories: None,
            profile: None,
            approvals: Vec::new(),
            network: None,
            concurrency: None,
        },
    )
    .unwrap()
}

struct Run {
    tenant: TenantId,
    execution_id: ExecutionId,
    repo: Arc<InMemoryWorkflowExecutionRepository>,
    bus: Arc<EventBus>,
    intake: ExecutionEventIntake,
}

async fn a_run() -> Run {
    let tenant = TenantId::from_string("tenant-acme").unwrap();
    let workflow = workflow();
    let execution_id = ExecutionId::new();
    let execution = WorkflowExecution::new(
        &workflow,
        execution_id,
        json!({}),
        "aegis-system-operator".to_string(),
    );
    let repo = Arc::new(InMemoryWorkflowExecutionRepository::new());
    repo.save_for_tenant(&tenant, &execution).await.unwrap();
    let bus = Arc::new(EventBus::new(64));
    let listener = Arc::new(TemporalEventListener::new(bus.clone(), repo.clone()));
    let intake = ExecutionEventIntake::new(
        listener,
        repo.clone(),
        Arc::new(InMemoryExecutionEventReceipts::default()),
        bus.clone(),
    );
    Run {
        tenant,
        execution_id,
        repo,
        bus,
        intake,
    }
}

fn event(
    run: &Run,
    sequence: i64,
    event_type: &str,
    extra: serde_json::Value,
) -> TemporalEventPayload {
    let mut body = json!({
        "event_type": event_type,
        "execution_id": run.execution_id.to_string(),
        "temporal_sequence_number": sequence,
        "timestamp": "2026-12-19T21:04:05.123Z",
    });
    for (key, value) in extra.as_object().unwrap() {
        body[key] = value.clone();
    }
    serde_json::from_value(body).unwrap()
}

async fn running(run: &Run) -> Vec<String> {
    let mut names: Vec<String> = run
        .repo
        .find_by_id_for_tenant(&run.tenant, run.execution_id)
        .await
        .unwrap()
        .unwrap()
        .running_states
        .iter()
        .map(|s| s.as_str().to_string())
        .collect();
    names.sort();
    names
}

/// The domain events published on the bus so far, without waiting.
fn published(
    receiver: &mut aegis_orchestrator_core::infrastructure::event_bus::EventReceiver,
) -> Vec<DomainEvent> {
    let mut events = Vec::new();
    while let Ok(event) = receiver.try_recv() {
        events.push(event);
    }
    events
}

#[tokio::test]
async fn an_event_is_applied_once_per_execution_and_sequence() {
    let run = a_run().await;
    let mut receiver = run.bus.subscribe();
    let entered = event(
        &run,
        1,
        "WorkflowStateEntered",
        json!({"state_name": "BUILD"}),
    );

    assert_eq!(
        run.intake
            .publish("tenant-acme", entered.clone())
            .await
            .unwrap(),
        Applied::First
    );
    assert_eq!(
        run.intake.publish("tenant-acme", entered).await.unwrap(),
        Applied::Repeated
    );

    let entries = published(&mut receiver)
        .into_iter()
        .filter(|event| format!("{event:?}").contains("WorkflowStateEntered"))
        .count();
    assert_eq!(entries, 1, "a repeat publishes nothing");
    assert_eq!(running(&run).await, vec!["BUILD"]);
}

#[tokio::test]
async fn an_event_ahead_of_the_sequence_waits_for_the_one_before_it() {
    let run = a_run().await;
    let second = event(
        &run,
        2,
        "WorkflowStateEntered",
        json!({"state_name": "LINT"}),
    );

    let refused = run
        .intake
        .publish("tenant-acme", second.clone())
        .await
        .unwrap_err();
    assert_eq!(refused, IntakeError::Ahead { sequence: 2 });
    assert_eq!(
        refused.to_string(),
        "event 2 is ahead of the sequence: event 1 has not been applied"
    );
    assert!(running(&run).await.is_empty(), "nothing was applied");

    run.intake
        .publish(
            "tenant-acme",
            event(
                &run,
                1,
                "WorkflowStateEntered",
                json!({"state_name": "BUILD"}),
            ),
        )
        .await
        .unwrap();
    assert_eq!(
        run.intake.publish("tenant-acme", second).await.unwrap(),
        Applied::First
    );
    assert_eq!(running(&run).await, vec!["BUILD", "LINT"]);
}

async fn recorded(run: &Run) -> WorkflowExecution {
    run.repo
        .find_by_id_for_tenant(&run.tenant, run.execution_id)
        .await
        .unwrap()
        .unwrap()
}

/// The run's stored events, each with its sequence.
async fn trail(run: &Run) -> Vec<(i64, serde_json::Value)> {
    run.repo
        .find_events_by_execution(run.execution_id, 100, 0)
        .await
        .unwrap()
        .into_iter()
        .map(|row| (row.sequence, row.payload))
        .collect()
}

/// A run whose events 3 and 4 did not arrive, and whose end is event 5 (zaru
/// ITEM-2062).
async fn a_run_that_ended_with_a_gap() -> Run {
    let run = a_run().await;
    for (sequence, state) in [(1, "BUILD"), (2, "LINT")] {
        let entered = event(
            &run,
            sequence,
            "WorkflowStateEntered",
            json!({"state_name": state}),
        );
        run.intake.publish("tenant-acme", entered).await.unwrap();
    }
    let ahead = run
        .intake
        .publish("tenant-acme", exited(&run))
        .await
        .unwrap_err();
    assert_eq!(ahead, IntakeError::Ahead { sequence: 4 });
    assert_eq!(
        run.intake.publish("tenant-acme", failed(&run)).await,
        Ok(Applied::First),
        "the end is taken"
    );
    run
}

fn exited(run: &Run) -> TemporalEventPayload {
    event(
        run,
        4,
        "WorkflowStateExited",
        json!({"state_name": "BUILD", "output": {"status": "failed"}}),
    )
}

fn failed(run: &Run) -> TemporalEventPayload {
    event(
        run,
        5,
        "WorkflowExecutionFailed",
        json!({"error": "BUILD failed"}),
    )
}

#[tokio::test]
async fn the_end_of_a_run_is_taken_although_events_before_it_are_missing() {
    let run = a_run_that_ended_with_a_gap().await;

    let ended = recorded(&run).await;
    assert_eq!(ended.status, ExecutionStatus::Failed);
    assert!(ended.running_states.is_empty());
    let trail = trail(&run).await;
    let (sequence, end) = trail.last().unwrap();
    assert_eq!(*sequence, 5);
    assert_eq!(end["missing_events"], json!([{"first": 3, "last": 4}]));
    assert_eq!(
        run.intake.publish("tenant-acme", failed(&run)).await,
        Ok(Applied::Repeated)
    );
}

#[tokio::test]
async fn an_event_that_comes_after_the_end_takes_its_place_and_undoes_nothing() {
    let run = a_run_that_ended_with_a_gap().await;
    let entered = event(
        &run,
        3,
        "WorkflowStateEntered",
        json!({"state_name": "LINT"}),
    );
    // The run is over, so neither waits for the other.
    for late in [exited(&run), entered] {
        assert_eq!(
            run.intake.publish("tenant-acme", late.clone()).await,
            Ok(Applied::First)
        );
        assert_eq!(
            run.intake.publish("tenant-acme", late).await,
            Ok(Applied::Repeated)
        );
    }

    let ended = recorded(&run).await;
    assert_eq!(ended.status, ExecutionStatus::Failed);
    assert!(ended.running_states.is_empty());
    let sequences: Vec<i64> = trail(&run).await.iter().map(|(at, _)| *at).collect();
    assert_eq!(sequences, vec![1, 2, 3, 4, 5]);
}

#[tokio::test]
async fn every_kind_of_end_is_taken_ahead_of_the_sequence() {
    for (event_type, extra, status) in [
        (
            "WorkflowExecutionCompleted",
            json!({"final_blackboard": {}}),
            ExecutionStatus::Completed,
        ),
        (
            "WorkflowExecutionFailed",
            json!({"error": "BUILD failed"}),
            ExecutionStatus::Failed,
        ),
        (
            "WorkflowExecutionCancelled",
            json!({"error": "cancelled"}),
            ExecutionStatus::Cancelled,
        ),
        (
            "WorkflowStateVisitLimitExceeded",
            json!({"state_name": "BUILD", "max_visits": 3}),
            ExecutionStatus::Failed,
        ),
    ] {
        let run = a_run().await;
        let end = event(&run, 3, event_type, extra);
        assert_eq!(
            run.intake.publish("tenant-acme", end).await,
            Ok(Applied::First),
            "{event_type}"
        );
        assert_eq!(recorded(&run).await.status, status, "{event_type}");
        assert_eq!(
            trail(&run).await[0].1["missing_events"],
            json!([{"first": 1, "last": 2}]),
            "{event_type}"
        );
    }
}

#[tokio::test]
async fn an_end_that_misses_nothing_says_nothing_of_a_gap() {
    let run = a_run().await;
    let end = event(
        &run,
        1,
        "WorkflowExecutionFailed",
        json!({"error": "BUILD failed"}),
    );
    run.intake.publish("tenant-acme", end).await.unwrap();
    assert_eq!(trail(&run).await[0].1.get("missing_events"), None);
}

/// An event read the record before the end was saved, and saves it after.
#[tokio::test]
async fn a_record_read_before_the_end_is_not_saved_over_it() {
    let run = a_run().await;
    let read_before = recorded(&run).await;
    assert!(run
        .repo
        .save_unfinished(&run.tenant, &read_before)
        .await
        .unwrap());
    let end = event(
        &run,
        1,
        "WorkflowExecutionFailed",
        json!({"error": "BUILD failed"}),
    );
    run.intake.publish("tenant-acme", end).await.unwrap();
    assert!(!run
        .repo
        .save_unfinished(&run.tenant, &read_before)
        .await
        .unwrap());
    assert_eq!(recorded(&run).await.status, ExecutionStatus::Failed);
}

#[tokio::test]
async fn a_run_of_another_tenant_or_of_no_one_is_refused() {
    let run = a_run().await;
    let entered = event(
        &run,
        1,
        "WorkflowStateEntered",
        json!({"state_name": "BUILD"}),
    );

    let other = run
        .intake
        .publish("tenant-other", entered.clone())
        .await
        .unwrap_err();
    assert_eq!(
        other.to_string(),
        format!(
            "execution {} is not a run of tenant tenant-other",
            run.execution_id
        )
    );

    let mut unknown = entered;
    let nobody = ExecutionId::new();
    unknown.execution_id = nobody.to_string();
    let refused = run
        .intake
        .publish("tenant-acme", unknown)
        .await
        .unwrap_err();
    assert_eq!(refused.to_string(), format!("no run {nobody} is recorded"));
    assert!(running(&run).await.is_empty());
}

#[tokio::test]
async fn states_entered_and_exited_keep_the_runs_running_states() {
    let run = a_run().await;
    for (sequence, event_type, extra) in [
        (1, "WorkflowStateEntered", json!({"state_name": "BUILD"})),
        (2, "WorkflowStateEntered", json!({"state_name": "LINT"})),
        (
            3,
            "WorkflowStateExited",
            json!({"state_name": "BUILD", "output": {"status": "success"}}),
        ),
    ] {
        run.intake
            .publish("tenant-acme", event(&run, sequence, event_type, extra))
            .await
            .unwrap();
    }
    assert_eq!(running(&run).await, vec!["LINT"]);
}

#[tokio::test]
async fn a_cancellation_the_worker_reports_ends_the_run_cancelled() {
    let run = a_run().await;
    run.intake
        .publish(
            "tenant-acme",
            event(
                &run,
                1,
                "WorkflowStateEntered",
                json!({"state_name": "BUILD"}),
            ),
        )
        .await
        .unwrap();
    run.intake
        .publish(
            "tenant-acme",
            event(
                &run,
                2,
                "WorkflowExecutionCancelled",
                json!({"error": "superseded by 9d8c7b6a-5f4e-4d3c-8b2a-1f0e9d8c7b6a"}),
            ),
        )
        .await
        .unwrap();
    let ended = run
        .repo
        .find_by_id_for_tenant(&run.tenant, run.execution_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ended.status, ExecutionStatus::Cancelled);
    assert!(ended.running_states.is_empty());
}

#[tokio::test]
async fn an_output_chunk_is_published_once() {
    let run = a_run().await;
    let mut receiver = run.bus.subscribe();
    let chunk = OutputChunk {
        state_name: "BUILD".to_string(),
        visit: 1,
        step_name: "compile".to_string(),
        attempt: 1,
        stream: OutputStream::Stderr,
        sequence: 1,
        data: b"warning: unused".to_vec(),
    };

    let execution = run.execution_id.to_string();
    assert_eq!(
        run.intake
            .publish_output("tenant-acme", &execution, chunk.clone())
            .await
            .unwrap(),
        Applied::First
    );
    assert_eq!(
        run.intake
            .publish_output("tenant-acme", &execution, chunk)
            .await
            .unwrap(),
        Applied::Repeated
    );

    let outputs: Vec<ContainerRunEvent> = published(&mut receiver)
        .into_iter()
        .filter_map(|event| match event {
            DomainEvent::ContainerRun(run_event @ ContainerRunEvent::ContainerRunOutput { .. }) => {
                Some(run_event)
            }
            _ => None,
        })
        .collect();
    assert_eq!(outputs.len(), 1);
    let ContainerRunEvent::ContainerRunOutput {
        step_name,
        stream,
        data,
        ..
    } = &outputs[0]
    else {
        unreachable!()
    };
    assert_eq!(step_name, "compile");
    assert_eq!(stream, "stderr");
    assert_eq!(data, b"warning: unused");

    let refused = run
        .intake
        .publish_output(
            "tenant-other",
            &execution,
            OutputChunk {
                state_name: "BUILD".to_string(),
                visit: 1,
                step_name: "compile".to_string(),
                attempt: 1,
                stream: OutputStream::Stdout,
                sequence: 2,
                data: Vec::new(),
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(refused, IntakeError::NotTheTenants { .. }));
}

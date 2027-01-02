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
//! (E5). An event the store failed on is answered as one to send again, and
//! counts once when it comes again; only an event wrong in itself is refused.

use aegis_orchestrator_core::application::execution_events::{
    Applied, ExecutionEventIntake, IntakeError,
};
use aegis_orchestrator_core::domain::events::ContainerRunEvent;
use aegis_orchestrator_core::domain::execution::{ExecutionId, ExecutionStatus};
use aegis_orchestrator_core::domain::execution_event_receipt::{OutputChunk, OutputStream};
use aegis_orchestrator_core::domain::repository::{RepositoryError, WorkflowExecutionRepository};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::{
    StateKind, StateName, TransitionCondition, TransitionRule, Workflow, WorkflowExecution,
    WorkflowExecutionEventRecord, WorkflowId, WorkflowMetadata, WorkflowSpec, WorkflowState,
};
use aegis_orchestrator_core::infrastructure::event_bus::{DomainEvent, EventBus};
use aegis_orchestrator_core::infrastructure::repositories::{
    InMemoryExecutionEventReceipts, InMemoryWorkflowExecutionRepository,
};
use aegis_orchestrator_core::infrastructure::{TemporalEventListener, TemporalEventPayload};
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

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
            carbon_forge: None,
        },
    )
    .unwrap()
}

/// A store that loses its connection once at each call named in `fails_at`, in
/// that order. An end is written before `save_end` fails: only its answer is
/// lost.
struct FailsOnce {
    inner: Arc<InMemoryWorkflowExecutionRepository>,
    fails_at: Mutex<Vec<&'static str>>,
}

impl FailsOnce {
    fn reach(&self, call: &'static str) -> Result<(), RepositoryError> {
        let mut fails_at = self.fails_at.lock().unwrap();
        if fails_at.first() == Some(&call) {
            fails_at.remove(0);
            return Err(RepositoryError::Database("connection reset".to_string()));
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl WorkflowExecutionRepository for FailsOnce {
    async fn save_for_tenant(
        &self,
        tenant_id: &TenantId,
        execution: &WorkflowExecution,
    ) -> Result<(), RepositoryError> {
        self.inner.save_for_tenant(tenant_id, execution).await
    }

    async fn save_unfinished(
        &self,
        tenant_id: &TenantId,
        execution: &WorkflowExecution,
    ) -> Result<bool, RepositoryError> {
        self.reach("save_unfinished")?;
        self.inner.save_unfinished(tenant_id, execution).await
    }

    async fn save_end(
        &self,
        tenant_id: &TenantId,
        execution: &WorkflowExecution,
    ) -> Result<bool, RepositoryError> {
        let wrote = self.save_unfinished(tenant_id, execution).await?;
        self.reach("save_end")?;
        Ok(wrote)
    }

    async fn add_running_state(
        &self,
        tenant_id: &TenantId,
        execution_id: ExecutionId,
        state: &StateName,
    ) -> Result<(), RepositoryError> {
        self.reach("add_running_state")?;
        self.inner
            .add_running_state(tenant_id, execution_id, state)
            .await
    }

    async fn remove_running_state(
        &self,
        tenant_id: &TenantId,
        execution_id: ExecutionId,
        state: &StateName,
    ) -> Result<(), RepositoryError> {
        self.inner
            .remove_running_state(tenant_id, execution_id, state)
            .await
    }

    async fn find_tenant_id_by_execution(
        &self,
        id: ExecutionId,
    ) -> Result<Option<TenantId>, RepositoryError> {
        self.inner.find_tenant_id_by_execution(id).await
    }

    async fn find_by_id_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<Option<WorkflowExecution>, RepositoryError> {
        self.reach("find_by_id_for_tenant")?;
        self.inner.find_by_id_for_tenant(tenant_id, id).await
    }

    async fn find_active_for_tenant(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
        self.inner.find_active_for_tenant(tenant_id).await
    }

    async fn find_by_workflow_for_tenant(
        &self,
        tenant_id: &TenantId,
        workflow_id: WorkflowId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
        self.inner
            .find_by_workflow_for_tenant(tenant_id, workflow_id, limit, offset)
            .await
    }

    async fn update_temporal_linkage_for_tenant(
        &self,
        tenant_id: &TenantId,
        execution_id: ExecutionId,
        temporal_workflow_id: &str,
        temporal_run_id: &str,
    ) -> Result<(), RepositoryError> {
        self.inner
            .update_temporal_linkage_for_tenant(
                tenant_id,
                execution_id,
                temporal_workflow_id,
                temporal_run_id,
            )
            .await
    }

    async fn append_event(
        &self,
        execution_id: ExecutionId,
        sequence_number: i64,
        event_type: String,
        payload: serde_json::Value,
        iteration_number: Option<u8>,
    ) -> Result<(), RepositoryError> {
        self.reach("append_event")?;
        self.inner
            .append_event(
                execution_id,
                sequence_number,
                event_type,
                payload,
                iteration_number,
            )
            .await
    }

    async fn find_events_by_execution(
        &self,
        id: ExecutionId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<WorkflowExecutionEventRecord>, RepositoryError> {
        self.inner.find_events_by_execution(id, limit, offset).await
    }

    async fn count_by_workflow_for_tenant(
        &self,
        tenant_id: &TenantId,
        workflow_id: WorkflowId,
    ) -> Result<i64, RepositoryError> {
        self.inner
            .count_by_workflow_for_tenant(tenant_id, workflow_id)
            .await
    }

    async fn list_paginated_for_tenant(
        &self,
        tenant_id: &TenantId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
        self.inner
            .list_paginated_for_tenant(tenant_id, limit, offset)
            .await
    }

    async fn list_paginated_all(
        &self,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
        self.inner.list_paginated_all(limit, offset).await
    }
}

struct Run {
    tenant: TenantId,
    execution_id: ExecutionId,
    repo: Arc<InMemoryWorkflowExecutionRepository>,
    bus: Arc<EventBus>,
    intake: ExecutionEventIntake,
}

async fn a_run() -> Run {
    a_run_whose_store_fails_once_at(&[]).await
}

async fn a_run_whose_store_fails_once_at(calls: &[&'static str]) -> Run {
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
    let store = Arc::new(FailsOnce {
        inner: repo.clone(),
        fails_at: Mutex::new(calls.to_vec()),
    });
    let listener = Arc::new(TemporalEventListener::new(bus.clone(), store.clone()));
    let intake = ExecutionEventIntake::new(
        listener,
        store,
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

/// Send `sent` to a run whose store fails once at each of `calls`, then again,
/// then once more. Answers the run and how often its bus was told of `told`.
async fn sent_again_after_the_store_failed(
    calls: &[&'static str],
    sent: impl Fn(&Run) -> TemporalEventPayload,
    told: &str,
) -> (Run, usize) {
    let run = a_run_whose_store_fails_once_at(calls).await;
    let mut receiver = run.bus.subscribe();
    let failed = run.intake.publish("tenant-acme", sent(&run)).await;
    assert!(
        matches!(&failed, Err(IntakeError::Store(why)) if why.contains("connection reset")),
        "{calls:?}: {failed:?}"
    );
    assert_eq!(
        run.intake.publish("tenant-acme", sent(&run)).await,
        Ok(Applied::First),
        "{calls:?}"
    );
    assert_eq!(
        run.intake.publish("tenant-acme", sent(&run)).await,
        Ok(Applied::Repeated),
        "{calls:?}"
    );
    let times = published(&mut receiver)
        .into_iter()
        .filter(|event| format!("{event:?}").contains(told))
        .count();
    (run, times)
}

/// ITEM-691: one lost database connection failed a healthy run, because the
/// worker never sends a refused event again. The calls are those an entered
/// state makes, in order, so the later ones leave the event half applied.
#[tokio::test]
async fn an_event_the_store_failed_on_is_sent_again_and_counts_once() {
    for call in [
        "append_event",
        "find_by_id_for_tenant",
        "save_unfinished",
        "add_running_state",
    ] {
        let entered = |run: &Run| {
            event(
                run,
                1,
                "WorkflowStateEntered",
                json!({"state_name": "LINT"}),
            )
        };
        let (run, times) =
            sent_again_after_the_store_failed(&[call], entered, "WorkflowStateEntered").await;
        assert_eq!(times, 1, "{call}");
        assert_eq!(trail(&run).await.len(), 1, "{call}");
        assert_eq!(running(&run).await, vec!["LINT"], "{call}");
        assert_eq!(recorded(&run).await.current_state.as_str(), "LINT");
    }
}

#[tokio::test]
async fn an_end_the_store_failed_on_is_sent_again_and_ends_the_run_once() {
    for call in ["append_event", "find_by_id_for_tenant", "save_unfinished"] {
        let (run, times) =
            sent_again_after_the_store_failed(&[call], failed, "WorkflowExecutionFailed").await;
        assert_eq!(times, 1, "{call}");
        assert_eq!(trail(&run).await.len(), 1, "{call}");
        assert_eq!(recorded(&run).await.status, ExecutionStatus::Failed);
    }
}

/// ITEM-695: the end was written and only the answer to that was lost. The
/// record says so, and the end is told in the same call.
#[tokio::test]
async fn an_end_that_was_written_is_told_although_its_answer_was_lost() {
    let run = a_run_whose_store_fails_once_at(&["save_end"]).await;
    let mut receiver = run.bus.subscribe();
    assert_eq!(
        run.intake.publish("tenant-acme", failed(&run)).await,
        Ok(Applied::First)
    );
    assert_eq!(
        run.intake.publish("tenant-acme", failed(&run)).await,
        Ok(Applied::Repeated)
    );
    let told = published(&mut receiver);
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(format!("{told:?}").contains("WorkflowExecutionFailed"));
    assert_eq!(recorded(&run).await.status, ExecutionStatus::Failed);
}

/// ITEM-695: the record could not be read back either, as when core stops
/// after the write. The worker sends the end again, and it is told then.
#[tokio::test]
async fn an_end_that_was_written_and_not_told_is_told_when_it_is_sent_again() {
    let calls = ["save_end", "find_by_id_for_tenant"];
    let (run, times) =
        sent_again_after_the_store_failed(&calls, failed, "WorkflowExecutionFailed").await;
    assert_eq!(times, 1);
    assert_eq!(trail(&run).await.len(), 1);
    assert_eq!(recorded(&run).await.status, ExecutionStatus::Failed);
}

/// PostgreSQL holds no NUL character, and a step can print one: it is
/// replaced where the event comes in, in values and in names.
#[tokio::test]
async fn a_nul_character_in_an_event_is_replaced_before_the_event_is_kept() {
    let run = a_run().await;
    let mut receiver = run.bus.subscribe();
    for sent in [
        event(
            &run,
            1,
            "WorkflowStateExited",
            json!({"state_name": "BUILD", "output": {"stdout": "a\0b", "tries": ["\0"]}}),
        ),
        event(
            &run,
            2,
            "WorkflowExecutionFailed",
            json!({"error": "no\0", "final_blackboard": {"k\0": "v\0"}}),
        ),
    ] {
        assert_eq!(
            run.intake.publish("tenant-acme", sent).await,
            Ok(Applied::First)
        );
    }
    let trail = trail(&run).await;
    assert_eq!(
        trail[0].1["output"],
        json!({"stdout": "a\u{FFFD}b", "tries": ["\u{FFFD}"]})
    );
    assert_eq!(trail[1].1["error"], "no\u{FFFD}");
    assert_eq!(
        recorded(&run).await.blackboard.get("k\u{FFFD}"),
        Some(&json!("v\u{FFFD}"))
    );
    let told = serde_json::to_string(&published(&mut receiver)).unwrap();
    assert!(!told.contains("\\u0000"), "{told}");
}

/// Sent again, such an event would be wrong again: it is refused for good,
/// and nothing of it is kept.
#[tokio::test]
async fn an_event_wrong_in_itself_is_refused_and_leaves_nothing() {
    for (event_type, extra) in [
        ("NoSuchEvent", json!({})),
        ("WorkflowStateEntered", json!({})),
        ("WorkflowStateEntered", json!({"state_name": ""})),
        (
            "WorkflowStateExited",
            json!({"state_name": "", "output": {}}),
        ),
        (
            "WorkflowExecutionCompleted",
            json!({"state_name": "", "final_blackboard": {}}),
        ),
        (
            "WorkflowExecutionFailed",
            json!({"error": "BUILD failed", "timestamp": "yesterday"}),
        ),
        ("RefinementApplied", json!({"iteration_number": 1})),
        ("WorkflowConcurrencyWaiting", json!({})),
        ("ContainerRunStarted", json!({"timestamp": "yesterday"})),
    ] {
        let run = a_run().await;
        let answer = run
            .intake
            .publish("tenant-acme", event(&run, 1, event_type, extra.clone()))
            .await;
        assert!(
            matches!(answer, Err(IntakeError::Refused(_))),
            "{event_type} {extra}: {answer:?}"
        );
        assert!(trail(&run).await.is_empty(), "{event_type} {extra}");
        assert_eq!(recorded(&run).await.status, ExecutionStatus::Running);
    }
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

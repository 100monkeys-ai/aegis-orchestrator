// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A run its workflow engine ended without a word ends on record too.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::Mutex;
use uuid::Uuid;

use super::complete_workflow_execution::tests::{seed_execution, EndedAfterTheRead};
use super::ended_runs::{EndedRuns, EngineClose, EngineEnd, EngineRun, EngineRuns, UnfinishedRuns};
use crate::domain::events::WorkflowEvent;
use crate::domain::execution::{ExecutionId, ExecutionStatus};
use crate::domain::repository::WorkflowExecutionRepository;
use crate::domain::tenant::TenantId;
use crate::domain::workflow::WorkflowExecution;
use crate::infrastructure::event_bus::{DomainEvent, EventBus};
use crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository;
use crate::infrastructure::temporal_event_listener::{TemporalEventListener, TemporalEventPayload};
use crate::infrastructure::workflow_parser::WorkflowParser;

const WORKFLOW: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: sized
  version: "1.0.0"
spec:
  initial_state: CHECK
  states:
    CHECK:
      kind: ContainerRun
      name: check
      image: "docker.io/library/busybox:1"
      command: ["true"]
      transitions: []
"#;

struct Asked(Vec<Uuid>);

#[async_trait]
impl UnfinishedRuns for Asked {
    async fn unfinished(&self) -> anyhow::Result<Vec<Uuid>> {
        Ok(self.0.clone())
    }
}

/// What the engine says of a run; `None` is an engine that does not answer.
#[derive(Default)]
struct Engine(Mutex<HashMap<Uuid, Option<EngineRun>>>);

impl Engine {
    fn says(&self, run: ExecutionId, said: Option<EngineRun>) {
        self.0.lock().insert(run.0, said);
    }
}

#[async_trait]
impl EngineRuns for Engine {
    async fn run(&self, run: ExecutionId) -> anyhow::Result<EngineRun> {
        self.0
            .lock()
            .get(&run.0)
            .cloned()
            .flatten()
            .ok_or_else(|| anyhow::anyhow!("no answer"))
    }
}

/// A run the engine closed as `close`, for `reason`, and kept nothing else of.
fn closed(close: EngineClose, reason: Option<&str>) -> Option<EngineRun> {
    Some(EngineRun::Ended(EngineEnd {
        close,
        reason: reason.map(str::to_string),
        final_blackboard: None,
        final_output: None,
    }))
}

/// An engine that is asked and never answers.
#[derive(Default)]
struct Silent(Mutex<usize>);

#[async_trait]
impl EngineRuns for Silent {
    async fn run(&self, _: ExecutionId) -> anyhow::Result<EngineRun> {
        *self.0.lock() += 1;
        std::future::pending().await
    }
}

struct World {
    tenant: TenantId,
    run: ExecutionId,
    records: Arc<InMemoryWorkflowExecutionRepository>,
    bus: Arc<EventBus>,
    listener: Arc<TemporalEventListener>,
    engine: Arc<Engine>,
    ended: EndedRuns,
}

impl World {
    async fn new() -> Self {
        let tenant = TenantId::from_string("tenant-blue").unwrap();
        let workflow = WorkflowParser::parse_yaml(WORKFLOW).expect("the workflow parses");
        let run = ExecutionId::new();
        let mut execution = WorkflowExecution::new(
            &workflow,
            run,
            serde_json::json!({}),
            "aegis-system-operator".to_string(),
        );
        execution.status = ExecutionStatus::Running;
        let records = Arc::new(InMemoryWorkflowExecutionRepository::new());
        records.save_for_tenant(&tenant, &execution).await.unwrap();
        let bus = Arc::new(EventBus::new(16));
        let listener = Arc::new(TemporalEventListener::new(bus.clone(), records.clone()));
        let engine = Arc::new(Engine::default());
        let ended = EndedRuns::new(
            Arc::new(Asked(vec![run.0])),
            engine.clone(),
            listener.clone(),
        );
        Self {
            tenant,
            run,
            records,
            bus,
            listener,
            engine,
            ended,
        }
    }

    async fn record(&self) -> WorkflowExecution {
        self.records
            .find_by_id_for_tenant(&self.tenant, self.run)
            .await
            .unwrap()
            .unwrap()
    }

    async fn status(&self) -> ExecutionStatus {
        self.record().await.status
    }
}

/// A run the engine does not know at all: nothing says how it ended.
#[tokio::test]
async fn a_run_its_engine_ended_without_a_word_is_failed_once_and_says_why() {
    let world = World::new().await;
    let mut events = world.bus.subscribe();
    world.engine.says(world.run, Some(EngineRun::Unknown));

    world.ended.sweep().await;
    assert_eq!(
        world.status().await,
        ExecutionStatus::Running,
        "its own last word may still be on its way"
    );
    world.ended.sweep().await;
    assert_eq!(world.status().await, ExecutionStatus::Failed);
    match events.recv().await.unwrap() {
        DomainEvent::Workflow(WorkflowEvent::WorkflowExecutionFailed {
            execution_id,
            reason,
            ..
        }) => {
            assert_eq!(execution_id, world.run);
            assert_eq!(
                reason,
                "This run stopped without reporting its end. Some or all of its steps may have \
                 finished. Check them before you run it again."
            );
        }
        other => panic!("expected WorkflowExecutionFailed, got {other:?}"),
    }

    world.ended.sweep().await;
    world.ended.sweep().await;
    assert!(events.try_recv().is_err(), "it ends once");
}

#[tokio::test]
async fn an_open_run_and_one_the_engine_does_not_answer_for_are_left_alone() {
    let world = World::new().await;
    let open = || Some(EngineRun::Open);
    let gone = || Some(EngineRun::Unknown);
    for answer in [
        open(),
        open(),
        None,
        None,
        gone(),
        None,
        closed(EngineClose::Completed, None),
        None,
        gone(),
    ] {
        world.engine.says(world.run, answer.clone());
        world.ended.sweep().await;
        assert_eq!(world.status().await, ExecutionStatus::Running, "{answer:?}");
    }
    world.ended.sweep().await;
    assert_eq!(
        world.status().await,
        ExecutionStatus::Failed,
        "gone in two passes that follow each other"
    );
}

#[tokio::test(start_paused = true)]
async fn an_engine_that_never_answers_ends_the_pass_and_no_run() {
    let world = World::new().await;
    let silent = Arc::new(Silent::default());
    let ended = EndedRuns::new(
        Arc::new(Asked(vec![world.run.0, Uuid::new_v4()])),
        silent.clone(),
        world.listener.clone(),
    );
    for passes in 1..=3 {
        tokio::time::timeout(std::time::Duration::from_secs(60), ended.sweep())
            .await
            .expect("the pass ends");
        assert_eq!(*silent.0.lock(), passes, "one question to a pass");
    }
    assert_eq!(world.status().await, ExecutionStatus::Running);
}

#[tokio::test]
async fn a_run_that_reported_its_own_end_keeps_it() {
    let world = World::new().await;
    world
        .engine
        .says(world.run, closed(EngineClose::Failed, Some("too late")));
    world.ended.sweep().await;
    world
        .listener
        .handle_event(TemporalEventPayload {
            event_type: "WorkflowExecutionCompleted".to_string(),
            execution_id: world.run.to_string(),
            temporal_sequence_number: 9,
            timestamp: "2026-12-25T12:00:00Z".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut events = world.bus.subscribe();
    world.ended.sweep().await;
    assert_eq!(world.status().await, ExecutionStatus::Completed);
    assert!(events.try_recv().is_err(), "nothing more is said of it");
}

/// zaru ITEM-2062: a run that completed while its end was lost is completed
/// on record, with the blackboard and the output it ended with, and never
/// failed.
#[tokio::test]
async fn a_run_the_engine_completed_is_completed_on_record_with_what_it_ended_with() {
    let world = World::new().await;
    let mut events = world.bus.subscribe();
    world.engine.says(
        world.run,
        Some(EngineRun::Ended(EngineEnd {
            close: EngineClose::Completed,
            reason: None,
            final_blackboard: Some(serde_json::json!({"CHECK": {"status": "success"}})),
            final_output: Some(serde_json::json!({"answer": 42})),
        })),
    );

    world.ended.sweep().await;
    assert_eq!(
        world.status().await,
        ExecutionStatus::Running,
        "its own last word may still be on its way"
    );
    world.ended.sweep().await;
    let record = world.record().await;
    assert_eq!(record.status, ExecutionStatus::Completed);
    assert_eq!(
        record.blackboard.get("CHECK"),
        Some(&serde_json::json!({"status": "success"}))
    );
    assert_eq!(record.final_output, Some(serde_json::json!({"answer": 42})));
    match events.recv().await.unwrap() {
        DomainEvent::Workflow(WorkflowEvent::WorkflowExecutionCompleted {
            execution_id, ..
        }) => assert_eq!(execution_id, world.run),
        other => panic!("expected WorkflowExecutionCompleted, got {other:?}"),
    }

    world.ended.sweep().await;
    world.ended.sweep().await;
    assert!(events.try_recv().is_err(), "it ends once");
}

/// The run, as long as its record has no end.
struct WhileUnfinished {
    records: Arc<EndedAfterTheRead>,
    tenant: TenantId,
    run: ExecutionId,
}

#[async_trait]
impl UnfinishedRuns for WhileUnfinished {
    async fn unfinished(&self) -> anyhow::Result<Vec<Uuid>> {
        let records = &self.records.inner;
        let record = records
            .find_by_id_for_tenant(&self.tenant, self.run)
            .await?;
        let goes_on = record.is_some_and(|run| run.status == ExecutionStatus::Running);
        Ok(goes_on.then_some(self.run.0).into_iter().collect())
    }
}

/// ITEM-695: the end of such a run was written, the answer to that was lost
/// and the record could not be read back. The run is not unfinished any more,
/// and nobody sends its end again: the next pass tells it, once.
#[tokio::test]
async fn an_end_that_was_written_and_not_told_is_told_in_the_next_pass() {
    let tenant = TenantId::from_string("tenant-blue").unwrap();
    let records = Arc::new(EndedAfterTheRead {
        inner: InMemoryWorkflowExecutionRepository::new(),
        other_end: std::sync::Mutex::default(),
        fails_at: std::sync::Mutex::new(vec!["save_end", "find_by_id_for_tenant"]),
    });
    let run = seed_execution(&records.inner, &tenant, "lost-answer").await;
    let bus = Arc::new(EventBus::new(16));
    let mut events = bus.subscribe();
    let engine = Arc::new(Engine::default());
    engine.says(run, closed(EngineClose::Failed, Some("it did not pass")));
    let ended = EndedRuns::new(
        Arc::new(WhileUnfinished {
            records: records.clone(),
            tenant: tenant.clone(),
            run,
        }),
        engine,
        Arc::new(TemporalEventListener::new(bus.clone(), records.clone())),
    );

    ended.sweep().await;
    ended.sweep().await;
    let record = records.inner.find_by_id_for_tenant(&tenant, run).await;
    assert_eq!(record.unwrap().unwrap().status, ExecutionStatus::Failed);
    assert!(
        events.try_recv().is_err(),
        "its writer was told of an error"
    );

    ended.sweep().await;
    match events.try_recv() {
        Ok(DomainEvent::Workflow(WorkflowEvent::WorkflowExecutionFailed {
            execution_id,
            reason,
            ..
        })) => {
            assert_eq!(execution_id, run);
            assert_eq!(reason, "it did not pass");
        }
        other => panic!("expected WorkflowExecutionFailed, got {other:?}"),
    }
    ended.sweep().await;
    assert!(events.try_recv().is_err(), "it is told once");
}

/// What a reader is told of a run that was stopped from outside it.
const UNCHECKED: &str =
    "Some or all of its steps may have finished. Check them before you run it again.";

/// What stands on record, and what is told, of a run the engine closed so.
async fn recorded(close: EngineClose, reason: Option<&str>) -> (ExecutionStatus, DomainEvent) {
    let world = World::new().await;
    let mut events = world.bus.subscribe();
    world.engine.says(world.run, closed(close, reason));
    world.ended.sweep().await;
    world.ended.sweep().await;
    (world.status().await, events.recv().await.unwrap())
}

/// Why a run failed, as the event of its end says.
fn failed_for(told: (ExecutionStatus, DomainEvent)) -> String {
    match told {
        (
            ExecutionStatus::Failed,
            DomainEvent::Workflow(WorkflowEvent::WorkflowExecutionFailed { reason, .. }),
        ) => reason,
        other => panic!("expected a failed run, got {other:?}"),
    }
}

/// A run the engine failed fails for the engine's reason, where it holds one.
#[tokio::test]
async fn a_run_the_engine_failed_fails_for_the_engines_reason() {
    let told = recorded(EngineClose::Failed, Some("the check did not pass")).await;
    assert_eq!(failed_for(told), "the check did not pass");
    let told = recorded(EngineClose::Failed, None).await;
    assert_eq!(
        failed_for(told),
        format!(
            "This run failed without reporting its end, and the workflow engine holds no \
             reason. {UNCHECKED}"
        )
    );
}

/// A run the engine stopped, at its time limit or on somebody's word, is
/// failed and says which.
#[tokio::test]
async fn a_run_the_engine_stopped_is_failed_and_says_which() {
    let told = recorded(EngineClose::TimedOut, None).await;
    let said = format!("This run reached its time limit and was stopped. {UNCHECKED}");
    assert_eq!(failed_for(told), said);
    let told = recorded(EngineClose::Terminated, Some("maintenance")).await;
    let said = format!("This run was stopped in the workflow engine: maintenance. {UNCHECKED}");
    assert_eq!(failed_for(told), said);
    let told = recorded(EngineClose::Terminated, None).await;
    let said = format!("This run was stopped in the workflow engine. {UNCHECKED}");
    assert_eq!(failed_for(told), said);
}

#[tokio::test]
async fn a_run_the_engine_cancelled_is_cancelled_on_record() {
    let (status, told) = recorded(EngineClose::Cancelled, Some("cancelled")).await;
    assert_eq!(status, ExecutionStatus::Cancelled);
    let DomainEvent::Workflow(WorkflowEvent::WorkflowExecutionCancelled { .. }) = told else {
        panic!("expected WorkflowExecutionCancelled, got {told:?}");
    };
}

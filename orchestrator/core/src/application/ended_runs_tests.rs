// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A run its workflow engine ended without a word ends on record too.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::Mutex;
use uuid::Uuid;

use super::ended_runs::{EndedRuns, EngineRuns, RunsWithRoom};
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

struct WithRoom(Vec<Uuid>);

#[async_trait]
impl RunsWithRoom for WithRoom {
    async fn unfinished(&self) -> anyhow::Result<Vec<Uuid>> {
        Ok(self.0.clone())
    }
}

/// What the engine says of a run; `None` is an engine that does not answer.
#[derive(Default)]
struct Engine(Mutex<HashMap<Uuid, Option<bool>>>);

impl Engine {
    fn says(&self, run: ExecutionId, open: Option<bool>) {
        self.0.lock().insert(run.0, open);
    }
}

#[async_trait]
impl EngineRuns for Engine {
    async fn is_open(&self, run: ExecutionId) -> anyhow::Result<bool> {
        self.0
            .lock()
            .get(&run.0)
            .copied()
            .flatten()
            .ok_or_else(|| anyhow::anyhow!("no answer"))
    }
}

/// An engine that is asked and never answers.
#[derive(Default)]
struct Silent(Mutex<usize>);

#[async_trait]
impl EngineRuns for Silent {
    async fn is_open(&self, _: ExecutionId) -> anyhow::Result<bool> {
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
            Arc::new(WithRoom(vec![run.0])),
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

    async fn status(&self) -> ExecutionStatus {
        self.records
            .find_by_id_for_tenant(&self.tenant, self.run)
            .await
            .unwrap()
            .unwrap()
            .status
    }
}

#[tokio::test]
async fn a_run_its_engine_ended_without_a_word_is_failed_once_and_says_why() {
    let world = World::new().await;
    let mut events = world.bus.subscribe();
    world.engine.says(world.run, Some(false));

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
    for answer in [
        Some(true),
        Some(true),
        None,
        None,
        Some(false),
        None,
        Some(false),
    ] {
        world.engine.says(world.run, answer);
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
        Arc::new(WithRoom(vec![world.run.0, Uuid::new_v4()])),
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
    world.engine.says(world.run, Some(false));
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

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A run is on record from the moment it is accepted, with what its start is
//! doing (zaru ITEM-2054, the contract's part 7).

use aegis_orchestrator_core::application::ports::{StartWorkflowParams, WorkflowEnginePort};
use aegis_orchestrator_core::application::run_start::{end_lost_starts, Starting};
use aegis_orchestrator_core::application::start_workflow_execution::{
    StandardStartWorkflowExecutionUseCase, StartWorkflowExecutionRequest,
    StartWorkflowExecutionUseCase,
};
use aegis_orchestrator_core::application::temporal_mapper::TemporalWorkflowDefinition;
use aegis_orchestrator_core::domain::events::WorkflowEvent;
use aegis_orchestrator_core::domain::execution::{ExecutionId, ExecutionStatus};
use aegis_orchestrator_core::domain::repository::{
    WorkflowExecutionRepository, WorkflowRepository,
};
use aegis_orchestrator_core::domain::run_start::{RunStarts, StartPhase, StartSaid};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::{Workflow, WorkflowExecution};
use aegis_orchestrator_core::infrastructure::event_bus::{DomainEvent, EventBus, EventReceiver};
use aegis_orchestrator_core::infrastructure::repositories::postgres_run_starts::InMemoryRunStarts;
use aegis_orchestrator_core::infrastructure::repositories::{
    InMemoryWorkflowExecutionRepository, InMemoryWorkflowRepository,
};
use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;
use async_trait::async_trait;
use chrono::{Duration, Utc};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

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
      transitions: []
"#,
    )
    .expect("the fixture parses")
}

struct Stores {
    runs: Arc<InMemoryWorkflowExecutionRepository>,
    starts: Arc<InMemoryRunStarts>,
    bus: Arc<EventBus>,
    tenant: TenantId,
}

/// Asserts that the next event told is that `id` failed for `why`.
async fn told_failed(told: &mut EventReceiver, id: ExecutionId, why: &str) {
    let within = std::time::Duration::from_secs(10);
    let event = tokio::time::timeout(within, told.recv()).await;
    match event.expect("the end is told").unwrap() {
        DomainEvent::Workflow(WorkflowEvent::WorkflowExecutionFailed {
            execution_id,
            reason,
            ..
        }) => {
            assert_eq!(execution_id, id);
            assert!(reason.contains(why), "{reason}");
        }
        other => panic!("expected WorkflowExecutionFailed, got {other:?}"),
    }
}

impl Stores {
    fn new() -> Self {
        Self {
            runs: Arc::new(InMemoryWorkflowExecutionRepository::new()),
            starts: Arc::new(InMemoryRunStarts::default()),
            bus: Arc::new(EventBus::new(8)),
            tenant: TenantId::consumer(),
        }
    }

    async fn begin(&self, id: ExecutionId) -> Starting {
        let run = WorkflowExecution::new(
            &workflow(),
            id,
            json!({}),
            "aegis-system-operator".to_string(),
        );
        Starting::begin(
            self.starts.clone(),
            self.runs.clone(),
            None,
            self.bus.clone(),
            self.tenant.clone(),
            run,
        )
        .await
        .expect("the start is recorded")
    }

    async fn status(&self, id: ExecutionId) -> ExecutionStatus {
        let run = self.runs.find_by_id_for_tenant(&self.tenant, id).await;
        run.unwrap().expect("the run is on record").status
    }

    /// What the store says the start of `id` is doing, once it says `phase`.
    async fn says(&self, id: ExecutionId, phase: StartPhase) -> StartSaid {
        for _ in 0..500 {
            let found = self.starts.find(&self.tenant, &[id.0]).await.unwrap();
            if let Some((_, said)) = found.first() {
                if said.phase == phase {
                    return said.clone();
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("the start of {id} never said {phase:?}");
    }
}

#[tokio::test]
async fn a_start_is_on_record_at_once_and_says_what_it_does() {
    let stores = Stores::new();
    let id = ExecutionId::new();
    let mut starting = stores.begin(id).await;
    assert_eq!(stores.status(id).await, ExecutionStatus::Pending);
    stores.says(id, StartPhase::Accepted).await;

    starting.enter(StartPhase::CopyingFiles);
    let said = stores.says(id, StartPhase::CopyingFiles).await;
    assert_eq!(said.files, None);
    let other = TenantId::new("u-other").unwrap();
    assert!(stores
        .starts
        .find(&other, &[id.0])
        .await
        .unwrap()
        .is_empty());

    starting.begun().await;
    let left = stores.starts.find(&stores.tenant, &[id.0]).await.unwrap();
    assert!(left.is_empty(), "a begun run is no longer starting");
}

#[tokio::test]
async fn a_failed_start_leaves_its_run_failed() {
    let stores = Stores::new();
    let id = ExecutionId::new();
    let mut starting = stores.begin(id).await;
    let mut told = stores.bus.subscribe();
    starting.failed("the tree could not be read").await;
    assert_eq!(stores.status(id).await, ExecutionStatus::Failed);
    told_failed(&mut told, id, "the tree could not be read").await;
    let left = stores.starts.find(&stores.tenant, &[id.0]).await.unwrap();
    assert!(left.is_empty());
}

#[tokio::test]
async fn a_start_that_is_dropped_leaves_its_run_failed() {
    let stores = Stores::new();
    let id = ExecutionId::new();
    let mut told = stores.bus.subscribe();
    drop(stores.begin(id).await);
    told_failed(&mut told, id, "was cut off").await;
    assert_eq!(stores.status(id).await, ExecutionStatus::Failed);
}

#[tokio::test]
async fn a_start_that_was_taken_over_does_not_fail_the_run() {
    let stores = Stores::new();
    let id = ExecutionId::new();
    let mut first = stores.begin(id).await;
    let mut second = stores.begin(id).await;
    let mut told = stores.bus.subscribe();
    first.failed("its key was taken over").await;
    assert_eq!(stores.status(id).await, ExecutionStatus::Pending);
    assert!(told.try_recv().is_err(), "the run goes on");
    second.begun().await;
}

#[tokio::test]
async fn a_start_whose_run_was_ended_knows_it_and_leaves_it_so() {
    for ended in [ExecutionStatus::Cancelled, ExecutionStatus::Failed] {
        let stores = Stores::new();
        let id = ExecutionId::new();
        let mut starting = stores.begin(id).await;
        assert!(!starting.over().await);
        let run = stores.runs.find_by_id_for_tenant(&stores.tenant, id).await;
        let mut run = run.unwrap().unwrap();
        run.status = ended.clone();
        stores
            .runs
            .save_for_tenant(&stores.tenant, &run)
            .await
            .unwrap();
        assert!(starting.over().await);
        starting.failed("it was ended").await;
        assert_eq!(stores.status(id).await, ended);
    }
}

#[tokio::test]
async fn a_start_whose_server_is_gone_is_ended() {
    let stores = Stores::new();
    let id = ExecutionId::new();
    let starting = stores.begin(id).await;
    stores.says(id, StartPhase::Accepted).await;
    let (starts, runs) = (stores.starts.as_ref(), stores.runs.as_ref());
    let bus = stores.bus.as_ref();
    let mut told = bus.subscribe();
    let ended = end_lost_starts(starts, runs, bus, Utc::now()).await;
    assert_eq!(ended.unwrap(), 0);
    let later = Utc::now() + Duration::hours(1);
    let ended = end_lost_starts(starts, runs, bus, later).await;
    assert_eq!(ended.unwrap(), 1);
    assert_eq!(stores.status(id).await, ExecutionStatus::Failed);
    told_failed(&mut told, id, "server that was starting this run stopped").await;
    drop(starting);
}

/// An engine that notes how the run stood when it was asked to start it.
struct Engine {
    stores: Arc<Stores>,
    seen: Mutex<Vec<ExecutionStatus>>,
}

#[async_trait]
impl WorkflowEnginePort for Engine {
    async fn register_workflow(&self, _def: &TemporalWorkflowDefinition) -> anyhow::Result<()> {
        Ok(())
    }

    async fn start_workflow(&self, params: StartWorkflowParams<'_>) -> anyhow::Result<String> {
        let status = self.stores.status(params.execution_id).await;
        self.seen.lock().unwrap().push(status);
        Ok("recorded-run-id".to_string())
    }
}

struct TenantTier;

#[async_trait]
impl aegis_orchestrator_core::application::run_context::TenantRunContexts for TenantTier {
    async fn tenant_context(&self, _: &TenantId) -> Result<String, String> {
        Ok("zaru-pro".to_string())
    }
}

/// Start [`workflow`] with `input` on a node with no tree service.
async fn start(input: Value) -> (anyhow::Result<String>, Arc<Stores>, Arc<Engine>) {
    let stores = Arc::new(Stores::new());
    let engine = Arc::new(Engine {
        stores: stores.clone(),
        seen: Mutex::default(),
    });
    let workflows = Arc::new(InMemoryWorkflowRepository::new());
    workflows
        .save_for_tenant(&stores.tenant, &workflow())
        .await
        .unwrap();
    let use_case = Arc::new(StandardStartWorkflowExecutionUseCase::new(
        workflows,
        stores.runs.clone(),
        Arc::new(tokio::sync::RwLock::new(Some(
            engine.clone() as Arc<dyn WorkflowEnginePort>
        ))),
        stores.bus.clone(),
    ));
    use_case.set_run_contexts(Arc::new(TenantTier));
    use_case.set_run_starts(stores.starts.clone());
    let started = use_case
        .start_execution(StartWorkflowExecutionRequest {
            key_scopes: None,
            workload_initiator: None,
            seal_attestation: None,
            workflow_id: "ci".to_string(),
            input,
            blackboard: None,
            version: None,
            tenant_id: Some(stores.tenant.clone()),
            security_context_name: None,
            intent: None,
        })
        .await
        .map(|started| started.execution_id);
    (started, stores, engine)
}

#[tokio::test]
async fn a_refused_start_is_in_the_list_as_failed() {
    let (started, stores, engine) = start(json!({
        "trees": [{
            "workspace": "c8b0fadf-176c-418a-a8a4-a148dcf9fd1d",
            "path": "repos/app",
            "revision": 42
        }]
    }))
    .await;
    assert!(started.is_err());
    assert!(engine.seen.lock().unwrap().is_empty());
    let listed = stores
        .runs
        .list_paginated_for_tenant(&stores.tenant, 10, 0)
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].status, ExecutionStatus::Failed);
}

#[tokio::test]
async fn repositories_of_another_shape_start_nothing() {
    for repositories in [
        json!("app"),
        json!([{ "url": "https://person@example.invalid/team/app.git" }]),
    ] {
        let (started, stores, engine) = start(json!({ "repositories": repositories })).await;
        assert!(started.is_err());
        assert!(engine.seen.lock().unwrap().is_empty());
        let listed = stores
            .runs
            .list_paginated_for_tenant(&stores.tenant, 10, 0)
            .await
            .unwrap();
        assert!(listed.is_empty(), "no run is on record");
        let later = Utc::now() + Duration::hours(1);
        let (starts, runs) = (stores.starts.as_ref(), stores.runs.as_ref());
        let ended = end_lost_starts(starts, runs, stores.bus.as_ref(), later).await;
        assert_eq!(ended.unwrap(), 0, "no start is on record");
    }
}

#[tokio::test]
async fn a_started_run_runs_and_is_no_longer_starting() {
    let (started, stores, engine) = start(json!({})).await;
    let id = ExecutionId::from_string(&started.expect("the run starts")).unwrap();
    assert_eq!(*engine.seen.lock().unwrap(), [ExecutionStatus::Running]);
    assert_eq!(stores.status(id).await, ExecutionStatus::Running);
    let left = stores.starts.find(&stores.tenant, &[id.0]).await.unwrap();
    assert!(left.is_empty());
}

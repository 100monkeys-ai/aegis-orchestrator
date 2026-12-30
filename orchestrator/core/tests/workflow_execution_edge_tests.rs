// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The edge host in a run's record (migration 158; zaru ITEM-907)
//!
//! A run placed on an edge host stays there, so its record names the host
//! once and for good, in the PostgreSQL store as in the one in memory.
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure
//! - **Purpose:** Contract of `workflow_executions.edge_id`

use aegis_orchestrator_core::domain::execution::{ExecutionId, ExecutionStatus};
use aegis_orchestrator_core::domain::repository::{
    WorkflowExecutionRepository, WorkflowRepository,
};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::{Workflow, WorkflowExecution};
use aegis_orchestrator_core::infrastructure::repositories::postgres_workflow::PostgresWorkflowRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_workflow_execution::PostgresWorkflowExecutionRepository;
use aegis_orchestrator_core::infrastructure::repositories::InMemoryWorkflowExecutionRepository;
use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;
use uuid::Uuid;

#[path = "../src/infrastructure/repositories/test_db.rs"]
mod test_db;
use test_db::TestDb;

/// A tenant every migrated database holds (migration 001).
const TENANT: &str = "aegis-system";

const MANIFEST: &str = r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: ci
  version: "1.0.0"
spec:
  initial_state: CHECK
  states:
    CHECK:
      kind: ContainerRun
      name: check
      image: "docker.io/library/alpine:3.20"
      command: ["true"]
      transitions: []
"#;

fn workflow() -> Workflow {
    let mut workflow = WorkflowParser::parse_yaml(MANIFEST).expect("the manifest parses");
    workflow.tenant_id = TenantId::new(TENANT).unwrap();
    workflow
}

fn run_of(workflow: &Workflow) -> WorkflowExecution {
    let mut run = WorkflowExecution::new(
        workflow,
        ExecutionId::new(),
        serde_json::json!({}),
        "aegis-system-operator".to_string(),
    );
    run.tenant_id = workflow.tenant_id.clone();
    run
}

async fn a_run_keeps_its_edge(runs: &dyn WorkflowExecutionRepository, workflow: &Workflow) {
    let tenant = &workflow.tenant_id;
    let hosted = run_of(workflow);
    runs.save_for_tenant(tenant, &hosted).await.unwrap();
    let mut run = run_of(workflow);
    runs.save_for_tenant(tenant, &run).await.unwrap();

    // Placed; then saved by one who read the record before, by one who names
    // another host, and at its end.
    let edge = Uuid::new_v4();
    for (named, status) in [
        (Some(edge), ExecutionStatus::Running),
        (None, ExecutionStatus::Running),
        (Some(Uuid::new_v4()), ExecutionStatus::Running),
        (None, ExecutionStatus::Completed),
    ] {
        run.edge_id = named;
        run.status = status;
        runs.save_for_tenant(tenant, &run).await.unwrap();
        let every = [
            runs.list_paginated_for_tenant(tenant, 10, 0).await,
            runs.list_paginated_all(10, 0).await,
            runs.find_by_workflow_for_tenant(tenant, workflow.id, 10, 0)
                .await,
        ];
        for listed in every {
            let listed = listed.unwrap();
            for (id, expected) in [(run.id, Some(edge)), (hosted.id, None)] {
                let found = listed.iter().find(|r| r.id == id).expect("listed");
                assert_eq!(found.edge_id, expected);
            }
        }
        let read = runs.find_by_id_for_tenant(tenant, run.id).await.unwrap();
        assert_eq!(read.expect("the run").edge_id, Some(edge));
        for active in runs.find_active_for_tenant(tenant).await.unwrap() {
            let expected = (active.id == run.id).then_some(edge);
            assert_eq!(active.edge_id, expected);
        }
    }
}

/// A host is given to one waiting run at a time, and to the next once that
/// one has ended. A run that does not wait is given none.
async fn a_host_takes_one_run_at_a_time(runs: &dyn WorkflowExecutionRepository, of: &Workflow) {
    let tenant = &of.tenant_id;
    let edge = Uuid::new_v4();
    let (mut first, mut second) = (run_of(of), run_of(of));
    first.status = ExecutionStatus::Pending;
    second.status = ExecutionStatus::Pending;
    let started = run_of(of);
    for run in [&first, &second, &started] {
        runs.save_for_tenant(tenant, run).await.unwrap();
    }
    let claim = |run: ExecutionId| async move {
        let claimed = runs.claim_edge_host(tenant, run, edge).await;
        claimed.unwrap()
    };
    assert!(!claim(started.id).await, "it does not wait");
    let (one, other) = tokio::join!(claim(first.id), claim(second.id));
    assert!(one != other, "one of them has the host");
    let (holds, waits) = if one {
        (&mut first, &second)
    } else {
        (&mut second, &first)
    };
    let read = runs.find_by_id_for_tenant(tenant, holds.id).await.unwrap();
    let read = read.expect("the run");
    assert_eq!(read.edge_id, Some(edge));
    assert!(read.last_transition_at > holds.last_transition_at);
    assert!(!claim(waits.id).await, "the host is busy");
    holds.status = ExecutionStatus::Running;
    runs.save_for_tenant(tenant, holds).await.unwrap();
    assert!(!claim(waits.id).await, "it still is");
    holds.status = ExecutionStatus::Failed;
    runs.save_for_tenant(tenant, holds).await.unwrap();
    assert!(claim(waits.id).await);

    // The start of the run that ended meanwhile does not begin it again.
    let mut late = holds.clone();
    late.status = ExecutionStatus::Running;
    assert!(!runs.save_started(tenant, &late).await.unwrap());
    let read = runs.find_by_id_for_tenant(tenant, late.id).await.unwrap();
    assert_eq!(read.expect("the run").status, ExecutionStatus::Failed);
    let mut begins = waits.clone();
    begins.status = ExecutionStatus::Running;
    assert!(runs.save_started(tenant, &begins).await.unwrap());
    let read = runs.find_by_id_for_tenant(tenant, begins.id).await.unwrap();
    let read = read.expect("the run");
    assert_eq!(
        (read.status, read.edge_id),
        (ExecutionStatus::Running, Some(edge))
    );
}

#[tokio::test]
async fn a_host_in_memory_takes_one_run_at_a_time() {
    let runs = InMemoryWorkflowExecutionRepository::new();
    a_host_takes_one_run_at_a_time(&runs, &workflow()).await;
}

/// A machine that changed hands is free for its new workspace, whatever run
/// of the old one still names it.
#[tokio::test]
async fn another_tenants_run_does_not_keep_a_host_busy() {
    let runs = InMemoryWorkflowExecutionRepository::new();
    let (of, edge) = (workflow(), Uuid::new_v4());
    let before = TenantId::consumer();
    let mut theirs = run_of(&of);
    theirs.tenant_id = before.clone();
    theirs.edge_id = Some(edge);
    runs.save_for_tenant(&before, &theirs).await.unwrap();
    let mut mine = run_of(&of);
    mine.status = ExecutionStatus::Pending;
    runs.save_for_tenant(&of.tenant_id, &mine).await.unwrap();
    let claimed = runs.claim_edge_host(&of.tenant_id, mine.id, edge).await;
    assert!(claimed.unwrap());
}

#[tokio::test]
async fn a_stored_host_takes_one_run_at_a_time() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let workflow = workflow();
    PostgresWorkflowRepository::new_with_pool(db.pool.clone())
        .save_for_tenant(&workflow.tenant_id, &workflow)
        .await
        .expect("the workflow is stored");
    let runs = PostgresWorkflowExecutionRepository::new(db.pool.clone());
    a_host_takes_one_run_at_a_time(&runs, &workflow).await;
    db.drop().await;
}

#[tokio::test]
async fn a_run_in_memory_keeps_the_edge_it_was_placed_on() {
    let runs = InMemoryWorkflowExecutionRepository::new();
    a_run_keeps_its_edge(&runs, &workflow()).await;
}

#[tokio::test]
async fn a_stored_run_keeps_the_edge_it_was_placed_on() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let workflow = workflow();
    PostgresWorkflowRepository::new_with_pool(db.pool.clone())
        .save_for_tenant(&workflow.tenant_id, &workflow)
        .await
        .expect("the workflow is stored");
    let runs = PostgresWorkflowExecutionRepository::new(db.pool.clone());
    a_run_keeps_its_edge(&runs, &workflow).await;
    db.drop().await;
}

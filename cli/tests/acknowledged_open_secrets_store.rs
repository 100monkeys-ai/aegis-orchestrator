// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The secrets of open steps a registration acknowledged (AEGIS ADR-169,
//! Update of 2026-12-24, item 7; migration 140) against a real PostgreSQL,
//! with the migrations this binary ships.
//!
//! CI starts a PostgreSQL and sets `AEGIS_TEST_POSTGRES_URL` to a database a
//! superuser can connect to. The test creates its own database there and
//! drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere it says it was skipped and passes.

use std::collections::HashMap;
use std::sync::Arc;

use aegis_orchestrator_core::domain::execution::{ExecutionId, ExecutionStatus};
use aegis_orchestrator_core::domain::repository::{
    WorkflowExecutionRepository, WorkflowRepository,
};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::{
    Blackboard, StateName, Workflow, WorkflowExecution,
};
use aegis_orchestrator_core::infrastructure::network_layer::steps::{
    RecordRunContexts, RunContexts,
};
use aegis_orchestrator_core::infrastructure::repositories::postgres_workflow::PostgresWorkflowRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_workflow_execution::PostgresWorkflowExecutionRepository;
use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;
use chrono::Utc;
use serde_json::json;
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use uuid::Uuid;

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

/// A tenant every migrated database holds (migration 001).
const TENANT: &str = "aegis-system";

const MANIFEST: &str = r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: research
  version: "1.0.0"
spec:
  initial_state: FETCH
  states:
    FETCH:
      kind: ContainerRun
      name: fetch
      image: "docker.io/library/alpine:3.20"
      command: ["true"]
      transitions: []
"#;

fn run_of(workflow: &Workflow) -> WorkflowExecution {
    let now = Utc::now();
    WorkflowExecution {
        key_scopes: None,
        workload_initiator: None,
        seal_attestation: None,
        id: ExecutionId::new(),
        workflow_id: workflow.id,
        tenant_id: TenantId::new(TENANT).unwrap(),
        status: ExecutionStatus::Running,
        current_state: StateName::new("FETCH").unwrap(),
        blackboard: Blackboard::new(),
        input: json!({}),
        state_outputs: HashMap::new(),
        final_output: None,
        started_at: now,
        last_transition_at: now,
        initiating_user_sub: None,
        initiating_identity_kind: None,
        security_context_name: "aegis-system-operator".to_string(),
        parent_execution_id: None,
        running_states: Vec::new(),
        edge_id: None,
    }
}

#[tokio::test]
async fn a_run_keeps_what_its_version_acknowledged_when_it_started() {
    let url = match std::env::var("AEGIS_TEST_POSTGRES_URL") {
        Ok(url) if !url.is_empty() => url,
        _ if std::env::var_os("CI").is_some() => {
            panic!("AEGIS_TEST_POSTGRES_URL is not set; in CI this test must reach PostgreSQL")
        }
        _ => {
            eprintln!("skipped: AEGIS_TEST_POSTGRES_URL is not set");
            return;
        }
    };
    let server = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .expect("connect to the test PostgreSQL");
    let name = format!("aegis_opensecrets_{}", Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&server)
        .await
        .expect("create the test database");
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect_with(url.parse::<PgConnectOptions>().unwrap().database(&name))
        .await
        .expect("connect to the test database");
    MIGRATOR.run(&pool).await.expect("apply every migration");

    let tenant = TenantId::new(TENANT).unwrap();
    let workflows = Arc::new(PostgresWorkflowRepository::new_with_pool(pool.clone()));
    let executions = Arc::new(PostgresWorkflowExecutionRepository::new(pool.clone()));
    let contexts =
        RecordRunContexts::new(executions.clone(), workflows.clone(), Some(pool.clone()));
    let mut workflow = WorkflowParser::parse_yaml(MANIFEST).unwrap();
    workflow.tenant_id = tenant.clone();
    let start = || async {
        let run = run_of(&workflow);
        executions.save_for_tenant(&tenant, &run).await.unwrap();
        run
    };
    let kept = |run: Uuid| contexts.acknowledged_open_secrets(&tenant, run);

    // A version stored with none, as every one before migration 140.
    workflows.save_for_tenant(&tenant, &workflow).await.unwrap();
    let before = start().await;
    assert!(kept(before.id.0).await.unwrap().is_empty());

    let acknowledged = ["FETCH/TOKEN".to_string()];
    workflows
        .save_registered_for_tenant(&tenant, &workflow, &acknowledged)
        .await
        .unwrap();
    let registered = start().await;
    assert_eq!(kept(registered.id.0).await.unwrap(), acknowledged);
    // The run that started on the version as it was keeps that, saved again
    // or not.
    executions.save_for_tenant(&tenant, &before).await.unwrap();
    assert!(kept(before.id.0).await.unwrap().is_empty());

    // Registered again with none: the list is replaced, not added to.
    workflows
        .save_registered_for_tenant(&tenant, &workflow, &[])
        .await
        .unwrap();
    assert!(kept(start().await.id.0).await.unwrap().is_empty());
    assert_eq!(kept(registered.id.0).await.unwrap(), acknowledged);

    // A run with no record has none.
    assert!(kept(Uuid::new_v4()).await.unwrap().is_empty());

    pool.close().await;
    sqlx::query(&format!("DROP DATABASE {name} WITH (FORCE)"))
        .execute(&server)
        .await
        .expect("drop the test database");
}

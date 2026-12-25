// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! AEGIS ADR-056 tenant isolation, defence in depth (aegis-architecture
//! ITEM-315): the saves of executions, workflow executions and workflows
//! upsert on `ON CONFLICT (id)` and update a row only within its own tenant.
//! A save naming another tenant's row is refused with an error, and the row
//! is left as it was.
//!
//! Every migration, in a PostgreSQL database of its own, through PgBouncer
//! in transaction mode (`test_db`: `AEGIS_TEST_POSTGRES_URL` and
//! `AEGIS_TEST_PGBOUNCER_URL`; without them it does nothing and says so,
//! and in CI it fails).

use aegis_orchestrator_core::domain::agent::AgentId;
use aegis_orchestrator_core::domain::execution::{Execution, ExecutionId, ExecutionInput};
use aegis_orchestrator_core::domain::repository::{
    ExecutionRepository, WorkflowExecutionRepository, WorkflowRepository,
};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::WorkflowExecution;
use aegis_orchestrator_core::infrastructure::repositories::postgres_execution::PostgresExecutionRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_workflow::PostgresWorkflowRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_workflow_execution::PostgresWorkflowExecutionRepository;
use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;
use sqlx::{PgPool, Row};

#[path = "../src/infrastructure/repositories/test_db.rs"]
mod test_db;
use test_db::TestDb;

const SPEC: &str = "apiVersion: 100monkeys.ai/v1\nkind: Workflow\nmetadata:\n  name: owned\n  version: \"1.0.0\"\n  description: the owner's\nspec:\n  initial_state: END\n  states:\n    END:\n      kind: Action\n      action: update_blackboard\n      args:\n        note: done\n      transitions: []\n";

async fn tenants(pool: &PgPool) -> (TenantId, TenantId) {
    let owner = TenantId::from_string("tenant-owner").unwrap();
    let other = TenantId::from_string("tenant-other").unwrap();
    for tenant in [&owner, &other] {
        sqlx::query(
            "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
             VALUES ($1, $1, $1, $1) ON CONFLICT DO NOTHING",
        )
        .bind(tenant.as_str())
        .execute(pool)
        .await
        .unwrap();
    }
    (owner, other)
}

#[tokio::test]
async fn a_workflow_save_naming_another_tenants_row_is_refused_and_leaves_it() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let (owner, other) = tenants(&db.pool).await;
    let repo = PostgresWorkflowRepository::new_with_pool(db.pool.clone());
    let mut workflow = WorkflowParser::parse_yaml(SPEC).expect("the spec parses");
    workflow.tenant_id = owner.clone();
    repo.save_for_tenant(&owner, &workflow).await.unwrap();

    // Another name, so the (tenant, name, version, scope) lookup misses and
    // the save falls to the workflow's own id: the owner's row.
    let mut taken = workflow.clone();
    taken.tenant_id = other.clone();
    taken.metadata.name = "taken".to_string();
    taken.metadata.description = Some("the other tenant's".to_string());
    repo.save_for_tenant(&other, &taken)
        .await
        .expect_err("a save naming another tenant's workflow id is refused");

    let row = sqlx::query("SELECT tenant_id, name, description FROM workflows WHERE id = $1")
        .bind(workflow.id.0)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(row.get::<String, _>("tenant_id"), owner.as_str());
    assert_eq!(row.get::<String, _>("name"), "owned");
    assert_eq!(
        row.get::<Option<String>, _>("description").as_deref(),
        Some("the owner's")
    );
    let theirs: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM workflow_definitions WHERE tenant_id = $1 AND name = 'taken'",
    )
    .bind(other.as_str())
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(theirs, 0, "nothing of the refused save is kept");
    db.drop().await;
}

#[tokio::test]
async fn a_workflow_execution_save_naming_another_tenants_run_is_refused_and_leaves_it() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let (owner, other) = tenants(&db.pool).await;
    let mut workflow = WorkflowParser::parse_yaml(SPEC).expect("the spec parses");
    workflow.tenant_id = owner.clone();
    PostgresWorkflowRepository::new_with_pool(db.pool.clone())
        .save_for_tenant(&owner, &workflow)
        .await
        .unwrap();
    let repo = PostgresWorkflowExecutionRepository::new(db.pool.clone());
    let run = WorkflowExecution::new(
        &workflow,
        ExecutionId::new(),
        serde_json::json!({}),
        "aegis-system-operator".to_string(),
    );
    repo.save_for_tenant(&owner, &run).await.unwrap();

    let mut taken = run.clone();
    taken.final_output = Some(serde_json::json!("taken"));
    repo.save_for_tenant(&other, &taken)
        .await
        .expect_err("a save naming another tenant's run id is refused");

    let row = sqlx::query("SELECT tenant_id, final_output FROM workflow_executions WHERE id = $1")
        .bind(run.id.0)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(row.get::<String, _>("tenant_id"), owner.as_str());
    assert!(row
        .get::<Option<serde_json::Value>, _>("final_output")
        .is_none());
    db.drop().await;
}

#[tokio::test]
async fn an_execution_save_naming_another_tenants_execution_is_refused_and_leaves_it() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let (owner, other) = tenants(&db.pool).await;
    let agent = AgentId::new();
    sqlx::query(
        "INSERT INTO agents (id, tenant_id, name, manifest_yaml, manifest_json, runtime, \
         security_policy) VALUES ($1, $2, 'owned-agent', '', '{}', 'python:3.11', '{}')",
    )
    .bind(agent.0)
    .bind(owner.as_str())
    .execute(&db.pool)
    .await
    .unwrap();
    let input = ExecutionInput {
        intent: None,
        input: serde_json::json!({}),
        workspace_volume_id: None,
        workspace_volume_mount_path: None,
        workspace_remote_path: None,
        workflow_execution_id: None,
        attachments: Vec::new(),
    };
    let repo = PostgresExecutionRepository::new(db.pool.clone());
    let mut execution =
        Execution::new_with_id(ExecutionId::new(), agent, input, 5, "default".into());
    execution.tenant_id = owner.clone();
    repo.save_for_tenant(&owner, &execution).await.unwrap();

    execution.start();
    execution.start_iteration("taken".to_string()).unwrap();
    execution.complete_iteration("taken".to_string());
    execution.complete();
    repo.save_for_tenant(&other, &execution)
        .await
        .expect_err("a save naming another tenant's execution id is refused");

    let row = sqlx::query("SELECT tenant_id, status, final_output FROM executions WHERE id = $1")
        .bind(execution.id.0)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(row.get::<String, _>("tenant_id"), owner.as_str());
    assert_eq!(row.get::<String, _>("status"), "pending");
    assert!(row.get::<Option<String>, _>("final_output").is_none());
    db.drop().await;
}

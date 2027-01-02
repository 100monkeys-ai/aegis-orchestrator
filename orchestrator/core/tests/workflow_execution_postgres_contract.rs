// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Postgres contract test for workflow execution persistence.
//!
//! This test exercises the real `PostgresWorkflowExecutionRepository` against
//! the real schema, so placeholder drift and identifier semantics show up as
//! a database-level failure instead of a silent mismatch. Each test runs
//! every migration in a PostgreSQL database of its own, reached through
//! PgBouncer in transaction mode (`test_db`: `AEGIS_TEST_POSTGRES_URL` and
//! `AEGIS_TEST_PGBOUNCER_URL`; without them it does nothing and says so, and
//! in CI it fails). The workflow it runs is registered through
//! `PostgresWorkflowRepository`, as the daemon registers one.

use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::execution::ExecutionStatus;
use aegis_orchestrator_core::domain::repository::WorkflowExecutionRepository;
use aegis_orchestrator_core::domain::repository::WorkflowRepository;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::{
    StateKind, StateName, TransitionCondition, TransitionRule, Workflow, WorkflowExecution,
    WorkflowMetadata, WorkflowSpec, WorkflowState,
};
use aegis_orchestrator_core::infrastructure::repositories::postgres_workflow::PostgresWorkflowRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_workflow_execution::PostgresWorkflowExecutionRepository;
use sqlx::Row;
use std::collections::HashMap;

#[path = "../src/infrastructure/repositories/test_db.rs"]
mod test_db;
use test_db::TestDb;

fn build_workflow(name: &str) -> Workflow {
    let mut states = HashMap::new();
    states.insert(
        StateName::new("START").unwrap(),
        WorkflowState {
            kind: StateKind::System {
                command: "echo start".to_string(),
                env: HashMap::new(),
                workdir: None,
            },
            transitions: vec![TransitionRule {
                condition: TransitionCondition::Always,
                target: StateName::new("END").unwrap(),
                feedback: None,
            }],
            timeout: None,
            max_state_visits: None,
            outcome: Default::default(),
            needs: Vec::new(),
            concurrency: None,
            services: Vec::new(),
            artifacts: None,
            cache: None,
            environment: None,
        },
    );
    states.insert(
        StateName::new("END").unwrap(),
        WorkflowState {
            kind: StateKind::System {
                command: "echo end".to_string(),
                env: HashMap::new(),
                workdir: None,
            },
            transitions: vec![],
            timeout: None,
            max_state_visits: None,
            outcome: Default::default(),
            needs: Vec::new(),
            concurrency: None,
            services: Vec::new(),
            artifacts: None,
            cache: None,
            environment: None,
        },
    );

    Workflow::new(
        WorkflowMetadata {
            name: name.to_string(),
            version: Some("1.0.0".to_string()),
            description: None,
            labels: HashMap::new(),
            annotations: HashMap::new(),
            input_schema: None,
            output_schema: None,
            output_template: None,
        },
        WorkflowSpec {
            initial_state: StateName::new("START").unwrap(),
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

/// A tenant row for `slug`: `workflows.tenant_id` references `tenants`, and
/// only the consumer tenant ships with the migrations.
async fn a_tenant(pool: &sqlx::PgPool, slug: &str) {
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ($1, $1, $1, $1) ON CONFLICT DO NOTHING",
    )
    .bind(slug)
    .execute(pool)
    .await
    .expect("a tenant");
}

#[tokio::test]
async fn workflow_execution_repository_persists_expected_temporal_columns() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let pool = db.pool.clone();

    let tenant_id = TenantId::consumer();
    let workflow = build_workflow("copy-generator");
    let execution = WorkflowExecution::new(
        &workflow,
        ExecutionId::new(),
        serde_json::json!({
            "topic": "copy",
            "style": "human"
        }),
        "aegis-system-operator".to_string(),
    );

    PostgresWorkflowRepository::new_with_pool(pool.clone())
        .save_for_tenant(&tenant_id, &workflow)
        .await
        .expect("register the workflow");

    let repo = PostgresWorkflowExecutionRepository::new(pool.clone());
    let save_result = repo.save_for_tenant(&tenant_id, &execution).await;

    assert!(
        save_result.is_ok(),
        "workflow execution save should succeed once placeholder bindings are correct: {save_result:?}"
    );

    let row = sqlx::query(
        r#"
        SELECT
            workflow_id,
            temporal_workflow_id,
            temporal_run_id,
            input_params,
            status,
            current_state,
            blackboard,
            state_outputs,
            state_history
        FROM workflow_executions
        WHERE id = $1
        "#,
    )
    .bind(execution.id.0)
    .fetch_one(&pool)
    .await
    .expect("Persisted workflow execution row not found");

    let workflow_id: uuid::Uuid = row.get("workflow_id");
    let temporal_workflow_id: String = row.get("temporal_workflow_id");
    let temporal_run_id: String = row.get("temporal_run_id");
    let input_params: serde_json::Value = row.get("input_params");
    let status: String = row.get("status");
    let current_state: String = row.get("current_state");
    let blackboard: serde_json::Value = row.get("blackboard");
    let state_outputs: serde_json::Value = row.get("state_outputs");
    let state_history: serde_json::Value = row.get("state_history");

    assert_eq!(workflow_id, workflow.id.0);
    assert_eq!(
        temporal_workflow_id,
        execution.id.0.to_string(),
        "temporal_workflow_id should mirror the Temporal workflow ID used to start the workflow"
    );
    assert_eq!(
        temporal_run_id, "",
        "temporal_run_id should be empty until Temporal start returns a real run ID"
    );
    assert_eq!(
        input_params,
        serde_json::json!({
            "topic": "copy",
            "style": "human"
        })
    );
    assert_eq!(status, "running");
    assert_eq!(current_state, "START");
    assert_eq!(blackboard, serde_json::json!({}));
    assert_eq!(state_outputs, serde_json::json!({}));
    assert_eq!(state_history, serde_json::json!(["START"]));
    db.drop().await;
}

#[tokio::test]
async fn workflow_execution_repository_resolves_tenant_and_persists_terminal_status() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let pool = db.pool.clone();

    let tenant_id = TenantId::from_string("tenant-green").unwrap();
    a_tenant(&pool, tenant_id.as_str()).await;
    let workflow = build_workflow("terminal-persistence");
    let mut execution = WorkflowExecution::new(
        &workflow,
        ExecutionId::new(),
        serde_json::json!({ "topic": "copy" }),
        "aegis-system-operator".to_string(),
    );

    PostgresWorkflowRepository::new_with_pool(pool.clone())
        .save_for_tenant(&tenant_id, &workflow)
        .await
        .expect("register the workflow");

    let repo = PostgresWorkflowExecutionRepository::new(pool.clone());
    repo.save_for_tenant(&tenant_id, &execution)
        .await
        .expect("Initial workflow execution save should succeed");

    let resolved_tenant = repo
        .find_tenant_id_by_execution(execution.id)
        .await
        .expect("Tenant lookup should succeed")
        .expect("Tenant should be found for persisted execution");
    assert_eq!(resolved_tenant, tenant_id);

    execution.status = ExecutionStatus::Completed;
    execution
        .blackboard
        .set("result", serde_json::json!("done"));

    repo.save_for_tenant(&tenant_id, &execution)
        .await
        .expect("Terminal workflow execution save should succeed");

    let row = sqlx::query(
        r#"
        SELECT status, blackboard, completed_at
        FROM workflow_executions
        WHERE id = $1
        "#,
    )
    .bind(execution.id.0)
    .fetch_one(&pool)
    .await
    .expect("Persisted workflow execution row not found");

    let status: String = row.get("status");
    let blackboard: serde_json::Value = row.get("blackboard");
    let completed_at: Option<sqlx::types::chrono::DateTime<sqlx::types::chrono::Utc>> =
        row.get("completed_at");

    assert_eq!(status, "completed");
    assert_eq!(blackboard.get("result"), Some(&serde_json::json!("done")));
    assert!(
        completed_at.is_some(),
        "completed_at should be set for terminal rows"
    );
    db.drop().await;
}

/// A blackboard is stored as its flat map and read back as it was saved: a
/// second save of a loaded execution stores the same map, never one wrapped
/// in `{"data": ...}` (the nesting migration 088 undoes).
#[tokio::test]
async fn a_blackboard_round_trips_flat_through_save_and_load() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let pool = db.pool.clone();
    let tenant_id = TenantId::consumer();
    let workflow = build_workflow("blackboard-round-trip");
    PostgresWorkflowRepository::new_with_pool(pool.clone())
        .save_for_tenant(&tenant_id, &workflow)
        .await
        .expect("register the workflow");
    let mut execution = WorkflowExecution::new(
        &workflow,
        ExecutionId::new(),
        serde_json::json!({}),
        "aegis-system-operator".to_string(),
    );
    execution
        .blackboard
        .set("START".to_string(), serde_json::json!({"output": "ok"}));
    execution
        .blackboard
        .set("count".to_string(), serde_json::json!(3));
    let flat = serde_json::json!({"START": {"output": "ok"}, "count": 3});

    let repo = PostgresWorkflowExecutionRepository::new(pool.clone());
    let stored = |id: uuid::Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, serde_json::Value>(
                "SELECT blackboard FROM workflow_executions WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .expect("the row")
        }
    };

    repo.save_for_tenant(&tenant_id, &execution)
        .await
        .expect("save");
    assert_eq!(stored(execution.id.0).await, flat, "stored as its flat map");

    for _ in 0..3 {
        let loaded = repo
            .find_by_id_for_tenant(&tenant_id, execution.id)
            .await
            .expect("load")
            .expect("found");
        assert_eq!(loaded.blackboard.to_json(), flat, "read back as saved");
        repo.save_for_tenant(&tenant_id, &loaded)
            .await
            .expect("save again");
        assert_eq!(
            stored(execution.id.0).await,
            flat,
            "a second save nests nothing"
        );
    }
    db.drop().await;
}

/// AEGIS ADR-015, Update of 2026-12-19 (`needs`), item 9; migration 103: two
/// states entered at once are both kept, even when a save of the row loaded
/// before either lands between them; a state exited leaves; the run's end
/// empties the set, and a state entered after it changes nothing.
#[tokio::test]
async fn running_states_are_kept_across_concurrent_entries_and_emptied_at_the_end() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let pool = db.pool.clone();
    let tenant_id = TenantId::from_string("tenant-green").unwrap();
    a_tenant(&pool, tenant_id.as_str()).await;
    let workflow = build_workflow("running-states");
    PostgresWorkflowRepository::new_with_pool(pool.clone())
        .save_for_tenant(&tenant_id, &workflow)
        .await
        .expect("register the workflow");
    let repo = PostgresWorkflowExecutionRepository::new(pool.clone());
    let mut execution = WorkflowExecution::new(
        &workflow,
        ExecutionId::new(),
        serde_json::json!({}),
        "aegis-system-operator".to_string(),
    );
    repo.save_for_tenant(&tenant_id, &execution)
        .await
        .expect("save the run");
    let start = StateName::new("START").unwrap();
    let end = StateName::new("END").unwrap();
    let running = || async {
        let mut names: Vec<String> = repo
            .find_by_id_for_tenant(&tenant_id, execution.id)
            .await
            .expect("read the run")
            .expect("the run exists")
            .running_states
            .iter()
            .map(|s| s.as_str().to_string())
            .collect();
        names.sort();
        names
    };

    // A copy loaded before either state was entered.
    let stale = execution.clone();
    repo.add_running_state(&tenant_id, execution.id, &start)
        .await
        .expect("enter START");
    repo.add_running_state(&tenant_id, execution.id, &end)
        .await
        .expect("enter END");
    repo.save_for_tenant(&tenant_id, &stale)
        .await
        .expect("a save of the stale copy");
    assert_eq!(running().await, vec!["END", "START"]);

    repo.remove_running_state(&tenant_id, execution.id, &start)
        .await
        .expect("exit START");
    assert_eq!(running().await, vec!["END"]);

    execution.status = ExecutionStatus::Completed;
    repo.save_for_tenant(&tenant_id, &execution)
        .await
        .expect("end the run");
    assert!(running().await.is_empty());
    repo.add_running_state(&tenant_id, execution.id, &start)
        .await
        .expect("a late entry");
    assert!(running().await.is_empty());
    db.drop().await;
}

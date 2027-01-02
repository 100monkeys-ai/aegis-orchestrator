// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Migration 088: stored blackboards flattened, originals kept
//!
//! A workflow execution's blackboard was saved as `{"data": map}` (the
//! struct's serde form) and loaded back flat, so the loaded map held a key
//! `data` with the previous map, real keys were set beside it, and the next
//! save wrapped it all again. Migration 088 copies every row's blackboard to
//! `workflow_execution_blackboard_pre_088`, then flattens each one: a level's
//! own keys override the flattened `data` below it, newer over older, to the
//! bottom.
//!
//! Each test runs every migration before 088 in a PostgreSQL database of its
//! own through PgBouncer (`test_db`), stores blackboards as the old code
//! did, then applies 088. The store uses the current repository writer,
//! which names `workload_initiator` (migration 095) and
//! `initiating_identity_kind` (migration 097) and a workflow's
//! `acknowledged_open_secrets` (migration 140) and `edge_id` (migration 158).
//! Those columns are unrelated to the blackboard, so the harness applies 095,
//! 097, 140 and 158 before the save and still applies 088 only after the old
//! blackboard values are in place.
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure
//! - **Purpose:** Contract of migration 088

use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::repository::{
    WorkflowExecutionRepository, WorkflowRepository,
};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::{
    StateKind, StateName, TransitionCondition, TransitionRule, Workflow, WorkflowMetadata,
    WorkflowSpec, WorkflowState,
};
use aegis_orchestrator_core::infrastructure::repositories::postgres_workflow::PostgresWorkflowRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_workflow_execution::PostgresWorkflowExecutionRepository;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::HashMap;

#[path = "../src/infrastructure/repositories/test_db.rs"]
mod test_db;
use test_db::TestDb;

const MIGRATION_088: &str =
    include_str!("../../../cli/migrations/088_workflow_execution_blackboard_flat.sql");
const MIGRATION_095: &str = include_str!("../../../cli/migrations/095_workload_approvals.sql");
const MIGRATION_097: &str =
    include_str!("../../../cli/migrations/097_workflow_execution_initiating_identity_kind.sql");
const MIGRATION_140: &str =
    include_str!("../../../cli/migrations/140_acknowledged_open_secrets.sql");
const MIGRATION_158: &str = include_str!("../../../cli/migrations/158_workflow_execution_edge.sql");

/// A database holding every migration before 088.
async fn before_088() -> Option<TestDb> {
    let db = TestDb::empty().await?;
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../cli/migrations");
    let mut migrations: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "sql"))
        .filter(|p| {
            let name = p.file_name().unwrap().to_string_lossy().to_string();
            name.as_str() < "088"
        })
        .collect();
    migrations.sort();
    for migration in migrations {
        db.apply(&std::fs::read_to_string(&migration).unwrap())
            .await
            .unwrap_or_else(|e| panic!("{}: {e}", migration.display()));
    }
    // The writer this test uses to plant a row names columns 095, 097, 140 and
    // 158 add. 088 is applied later, after those rows hold the old blackboard.
    db.apply(MIGRATION_095)
        .await
        .expect("migration 095, so the current writer can store a row");
    db.apply(MIGRATION_097)
        .await
        .expect("migration 097, so the current writer can store a row");
    db.apply(MIGRATION_140)
        .await
        .expect("migration 140, so the current writer can store a workflow");
    db.apply(MIGRATION_158)
        .await
        .expect("migration 158, so the current writer can store a row");
    Some(db)
}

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

/// A stored execution whose blackboard column holds `blackboard` exactly,
/// written as the code before 088 wrote it.
async fn stored_with(pool: &PgPool, workflow: &Workflow, blackboard: &Value) -> uuid::Uuid {
    let id = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO workflow_executions (id, tenant_id, workflow_id, temporal_workflow_id, \
         temporal_run_id, input_params, status, current_state, blackboard, started_at) \
         VALUES ($1, $2, $3, 't', 'r', '{}', 'running', 'START', $4, NOW())",
    )
    .bind(id)
    .bind(TenantId::consumer().as_str())
    .bind(workflow.id.0)
    .bind(blackboard)
    .execute(pool)
    .await
    .expect("store an execution as the old code did");
    id
}

/// Applies every migration after 088, as an upgrade does.
async fn upgrade_past_088(db: &TestDb) {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../cli/migrations");
    let mut migrations: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "sql"))
        .filter(|p| {
            let name = p.file_name().unwrap().to_string_lossy().to_string();
            name.as_str() >= "089"
        })
        .collect();
    migrations.sort();
    for migration in migrations {
        db.apply(&std::fs::read_to_string(&migration).unwrap())
            .await
            .unwrap_or_else(|e| panic!("{}: {e}", migration.display()));
    }
}

async fn blackboard_of(pool: &PgPool, id: uuid::Uuid) -> Value {
    sqlx::query_scalar("SELECT blackboard FROM workflow_executions WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn backup_of(pool: &PgPool, id: uuid::Uuid) -> Option<Value> {
    sqlx::query_scalar(
        "SELECT blackboard FROM workflow_execution_blackboard_pre_088 WHERE execution_id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .unwrap()
}

/// What `n` saves of the old code stored: each save wraps the loaded map,
/// and save `i` set `k{i}` and overrode `shared` beside the wrapper.
fn nested(n: usize) -> Value {
    let mut map = json!({"k0": 0, "shared": 0});
    for i in 1..n {
        let mut level = serde_json::Map::new();
        level.insert("data".to_string(), map);
        level.insert(format!("k{i}"), json!(i));
        level.insert("shared".to_string(), json!(i));
        map = Value::Object(level);
    }
    json!({ "data": map })
}

fn flat(n: usize) -> Value {
    let mut map = serde_json::Map::new();
    for i in 0..n {
        map.insert(format!("k{i}"), json!(i));
    }
    map.insert("shared".to_string(), json!(n - 1));
    Value::Object(map)
}

#[tokio::test]
async fn migration_088_flattens_every_depth_newer_keys_winning_and_keeps_the_originals() {
    let Some(db) = before_088().await else {
        return;
    };
    let pool = db.pool.clone();
    let workflow = build_workflow("blackboard-088");
    PostgresWorkflowRepository::new_with_pool(pool.clone())
        .save_for_tenant(&TenantId::consumer(), &workflow)
        .await
        .expect("register the workflow");

    let depth_1 = stored_with(&pool, &workflow, &nested(1)).await;
    let depth_2 = stored_with(&pool, &workflow, &nested(2)).await;
    let depth_9 = stored_with(&pool, &workflow, &nested(9)).await;
    // A level with real keys beside the wrapper, one of them overriding a
    // key below it: the newer value wins.
    let beside =
        json!({"data": {"data": {"human": "old", "START": {"o": 1}}, "human": "new", "END": 2}});
    let beside_id = stored_with(&pool, &workflow, &beside).await;
    let already_flat = json!({"START": {"o": 1}, "count": 3});
    let flat_id = stored_with(&pool, &workflow, &already_flat).await;
    let scalar_data = json!({"data": "a user's string", "x": 1});
    let scalar_id = stored_with(&pool, &workflow, &scalar_data).await;
    let empty = json!({"data": {}});
    let empty_id = stored_with(&pool, &workflow, &empty).await;

    db.apply(MIGRATION_088).await.expect("migration 088");

    assert_eq!(blackboard_of(&pool, depth_1).await, flat(1), "depth 1");
    assert_eq!(blackboard_of(&pool, depth_2).await, flat(2), "depth 2");
    assert_eq!(blackboard_of(&pool, depth_9).await, flat(9), "depth 9");
    assert_eq!(
        blackboard_of(&pool, beside_id).await,
        json!({"human": "new", "START": {"o": 1}, "END": 2}),
        "real keys beside the wrapper kept, the newer winning"
    );
    assert_eq!(
        blackboard_of(&pool, flat_id).await,
        already_flat,
        "a flat row is unchanged"
    );
    assert_eq!(
        blackboard_of(&pool, scalar_id).await,
        scalar_data,
        "a \"data\" key that is not an object is a user's, left alone"
    );
    assert_eq!(
        blackboard_of(&pool, empty_id).await,
        json!({}),
        "an empty blackboard"
    );

    for (id, original) in [
        (depth_1, nested(1)),
        (depth_2, nested(2)),
        (depth_9, nested(9)),
        (beside_id, beside.clone()),
        (flat_id, already_flat.clone()),
        (scalar_id, scalar_data.clone()),
        (empty_id, empty.clone()),
    ] {
        assert_eq!(
            backup_of(&pool, id).await,
            Some(original),
            "the original is kept"
        );
    }

    // Run again: nothing changes, and the originals are not overwritten.
    db.apply(MIGRATION_088).await.expect("migration 088, again");
    assert_eq!(blackboard_of(&pool, depth_9).await, flat(9), "idempotent");
    assert_eq!(blackboard_of(&pool, beside_id).await["human"], json!("new"));
    assert_eq!(
        backup_of(&pool, depth_9).await,
        Some(nested(9)),
        "the original stays"
    );
    let backups: i64 =
        sqlx::query_scalar("SELECT count(*) FROM workflow_execution_blackboard_pre_088")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(backups, 7, "one copy per execution");

    // The loader of an upgraded database reads the flattened rows as they are.
    upgrade_past_088(&db).await;
    let loaded = PostgresWorkflowExecutionRepository::new(pool.clone())
        .find_by_id_for_tenant(&TenantId::consumer(), ExecutionId(depth_9))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(loaded.blackboard.to_json(), flat(9));
    db.drop().await;
}

#[tokio::test]
async fn an_executions_backup_goes_with_the_execution() {
    let Some(db) = before_088().await else {
        return;
    };
    let pool = db.pool.clone();
    let workflow = build_workflow("blackboard-088-delete");
    PostgresWorkflowRepository::new_with_pool(pool.clone())
        .save_for_tenant(&TenantId::consumer(), &workflow)
        .await
        .expect("register the workflow");
    let id = stored_with(&pool, &workflow, &nested(2)).await;
    db.apply(MIGRATION_088).await.expect("migration 088");
    sqlx::query("DELETE FROM workflow_executions WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(backup_of(&pool, id).await, None);
    db.drop().await;
}

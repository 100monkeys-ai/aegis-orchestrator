// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The steps of an agent run, each in a row of its own, against a real
//! PostgreSQL with the migrations this binary ships (aegis-architecture
//! ITEM-642).
//!
//! CI starts a PostgreSQL and sets `AEGIS_TEST_POSTGRES_URL` to a database a
//! superuser can connect to. Each test creates its own database there and
//! drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere the tests say they were skipped and pass.
//!
//! They cover: storing one more step writes that step and neither the run's
//! other steps nor its record; a changed step is written again and a step no
//! longer in the try goes; a run stored before the table is read with all
//! its steps; a read of a run's record loads no step row, and every other
//! read holds the steps of the rows; a save of a run read with its steps
//! leaves them in their rows; only the tenant and the process that own a run
//! store a step of it; the steps go with their run.

use std::sync::Arc;

use aegis_orchestrator::daemon::migrations::apply_migrations;
use aegis_orchestrator_core::domain::agent::AgentId;
use aegis_orchestrator_core::domain::cluster::NodeId;
use aegis_orchestrator_core::domain::cluster_membership::{
    ExecutionOwnership, NodeIncarnation, NodeProcess,
};
use aegis_orchestrator_core::domain::execution::{
    Execution, ExecutionId, ExecutionInput, TrajectoryStep,
};
use aegis_orchestrator_core::domain::repository::{ExecutionRepository, RepositoryError};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::repositories::postgres_execution::PostgresExecutionRepository;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use uuid::Uuid;

fn postgres_url() -> Option<String> {
    match std::env::var("AEGIS_TEST_POSTGRES_URL") {
        Ok(url) if !url.is_empty() => Some(url),
        _ if std::env::var_os("CI").is_some() => {
            panic!("AEGIS_TEST_POSTGRES_URL is not set; in CI these tests must reach PostgreSQL")
        }
        _ => {
            eprintln!("skipped: AEGIS_TEST_POSTGRES_URL is not set");
            None
        }
    }
}

struct Db {
    server: PgPool,
    name: String,
    pool: PgPool,
}

impl Db {
    async fn new() -> Option<Self> {
        let url = postgres_url()?;
        let server = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("connect to the test PostgreSQL");
        let name = format!("aegis_runsteps_{}", Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&server)
            .await
            .expect("create the test database");
        let options: PgConnectOptions = url.parse::<PgConnectOptions>().unwrap().database(&name);
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await
            .expect("connect to the test database");
        apply_migrations(&pool).await.expect("migrations apply");
        Some(Self { server, name, pool })
    }

    async fn drop(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP DATABASE {} WITH (FORCE)", self.name))
            .execute(&self.server)
            .await
            .expect("drop the test database");
    }
}

async fn insert_tenant(pool: &PgPool, slug: &str) -> TenantId {
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ($1, $1, 'zaru-consumer', $1) ON CONFLICT DO NOTHING",
    )
    .bind(slug)
    .execute(pool)
    .await
    .expect("insert the tenant");
    TenantId::new(slug).unwrap()
}

async fn insert_agent(pool: &PgPool, tenant: &TenantId) -> AgentId {
    let id = AgentId::new();
    sqlx::query(
        "INSERT INTO agents (id, tenant_id, name, manifest_yaml, manifest_json, runtime, security_policy) \
         VALUES ($1, $2, $3, '', '{}'::jsonb, 'python:3.11', '{}'::jsonb)",
    )
    .bind(id.0)
    .bind(tenant.as_str())
    .bind(format!("steps-agent-{}", &id.0.simple().to_string()[..8]))
    .execute(pool)
    .await
    .expect("insert an agent");
    id
}

/// A run of `tenant` in its first try, not yet saved.
async fn in_its_first_try(pool: &PgPool, tenant: &TenantId) -> Execution {
    let agent = insert_agent(pool, tenant).await;
    let input = ExecutionInput {
        intent: Some("work".to_string()),
        input: serde_json::json!({}),
        workspace_volume_id: None,
        workspace_volume_mount_path: None,
        workspace_remote_path: None,
        workflow_execution_id: None,
        attachments: Vec::new(),
    };
    let mut execution = Execution::new(agent, input, 3, "aegis-system-operator".to_string());
    execution.tenant_id = tenant.clone();
    execution.start();
    execution
        .start_iteration("the first try".to_string())
        .expect("start an iteration");
    execution
}

fn step(number: usize, result: &str) -> TrajectoryStep {
    TrajectoryStep {
        tool_name: "cmd.run".to_string(),
        arguments_json: format!(r#"{{"command":"step {number}"}}"#),
        status: "succeeded".to_string(),
        result_json: Some(format!(r#"{{"stdout":"{result}"}}"#)),
        error: None,
    }
}

fn as_stored(steps: &[TrajectoryStep]) -> serde_json::Value {
    serde_json::to_value(steps).unwrap()
}

/// The steps a read of the run holds for its first try, as they are stored.
fn steps_read(execution: &Execution) -> Option<serde_json::Value> {
    execution.iterations()[0]
        .trajectory
        .as_deref()
        .map(as_stored)
}

/// The version of each step row of the run's first try, by its place: the
/// transaction that last wrote the row.
async fn row_versions(pool: &PgPool, id: ExecutionId) -> Vec<(i32, String)> {
    sqlx::query_as(
        "SELECT step_index, xmin::text FROM execution_steps \
         WHERE execution_id = $1 AND iteration = 1 ORDER BY step_index",
    )
    .bind(id.0)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// The transaction that last wrote the run's record.
async fn record_version(pool: &PgPool, id: ExecutionId) -> String {
    sqlx::query_scalar("SELECT xmin::text FROM executions WHERE id = $1")
        .bind(id.0)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Whether the run's record holds steps of its first try in the old place.
async fn record_holds_steps(pool: &PgPool, id: ExecutionId) -> bool {
    sqlx::query_scalar(
        "SELECT COALESCE(jsonb_typeof(iterations -> 0 -> 'trajectory') = 'array', false) \
         FROM executions WHERE id = $1",
    )
    .bind(id.0)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn rows_of(pool: &PgPool, id: ExecutionId) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM execution_steps WHERE execution_id = $1")
        .bind(id.0)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn storing_one_more_step_writes_that_step_and_no_other() {
    let Some(db) = Db::new().await else { return };
    let repo = PostgresExecutionRepository::new(db.pool.clone());
    let tenant = insert_tenant(&db.pool, "steps-one-more").await;
    let run = in_its_first_try(&db.pool, &tenant).await;
    repo.save_for_tenant(&tenant, &run).await.unwrap();

    let mut steps = vec![step(0, "a"), step(1, "b")];
    repo.store_steps_for_tenant(&tenant, run.id, 1, &steps)
        .await
        .unwrap();
    let first_two = row_versions(&db.pool, run.id).await;
    assert_eq!(first_two.len(), 2);
    let record = record_version(&db.pool, run.id).await;

    steps.push(step(2, "c"));
    repo.store_steps_for_tenant(&tenant, run.id, 1, &steps)
        .await
        .unwrap();
    let three = row_versions(&db.pool, run.id).await;
    assert_eq!(three.len(), 3, "the third step has its row");
    assert_eq!(
        three[..2],
        first_two[..],
        "the steps stored before were not written again"
    );
    assert_eq!(
        record_version(&db.pool, run.id).await,
        record,
        "the run's record was not written again"
    );
    assert!(
        !record_holds_steps(&db.pool, run.id).await,
        "the record holds no step"
    );

    // The last step gets its result after it was first stored: that row is
    // written again, and no other.
    steps[2] = step(2, "c, and more");
    repo.store_steps_for_tenant(&tenant, run.id, 1, &steps)
        .await
        .unwrap();
    let changed = row_versions(&db.pool, run.id).await;
    assert_eq!(changed[..2], first_two[..]);
    assert_ne!(changed[2], three[2], "the changed step was written again");
    let read = repo
        .find_by_id_for_tenant(&tenant, run.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(steps_read(&read), Some(as_stored(&steps)));

    // The same steps once more write nothing.
    repo.store_steps_for_tenant(&tenant, run.id, 1, &steps)
        .await
        .unwrap();
    assert_eq!(row_versions(&db.pool, run.id).await, changed);

    // A try stored shorter holds what it was given, as a stored trajectory
    // always replaced the one before it.
    repo.store_steps_for_tenant(&tenant, run.id, 1, &steps[..1])
        .await
        .unwrap();
    assert_eq!(row_versions(&db.pool, run.id).await, first_two[..1]);
    db.drop().await;
}

#[tokio::test]
async fn a_run_stored_before_the_step_rows_is_read_with_all_its_steps() {
    let Some(db) = Db::new().await else { return };
    let repo = PostgresExecutionRepository::new(db.pool.clone());
    let tenant = insert_tenant(&db.pool, "steps-before").await;
    let mut run = in_its_first_try(&db.pool, &tenant).await;
    let steps = vec![step(0, "a"), step(1, "b")];
    // As every core before the table stored them: in the run's record.
    run.store_iteration_trajectory(1, steps.clone()).unwrap();
    repo.save_for_tenant(&tenant, &run).await.unwrap();
    assert!(record_holds_steps(&db.pool, run.id).await);
    assert_eq!(rows_of(&db.pool, run.id).await, 0);

    let by_tenant = repo
        .find_by_id_for_tenant(&tenant, run.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(steps_read(&by_tenant), Some(as_stored(&steps)));
    let by_id = repo.find_by_id_unscoped(run.id).await.unwrap().unwrap();
    assert_eq!(steps_read(&by_id), Some(as_stored(&steps)));
    let record = repo
        .find_record_for_tenant(&tenant, run.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        steps_read(&record),
        Some(as_stored(&steps)),
        "the record of a run stored before holds its steps, and a save of it keeps them"
    );

    // A save of what was read moves nothing and loses nothing.
    let mut later = record;
    later.complete_iteration("done".to_string());
    repo.save_for_tenant(&tenant, &later).await.unwrap();
    assert!(record_holds_steps(&db.pool, run.id).await);
    assert_eq!(rows_of(&db.pool, run.id).await, 0);
    let again = repo.find_by_id_unscoped(run.id).await.unwrap().unwrap();
    assert_eq!(steps_read(&again), Some(as_stored(&steps)));
    db.drop().await;
}

#[tokio::test]
async fn a_read_of_a_runs_record_loads_no_step_row_and_every_other_read_holds_them() {
    let Some(db) = Db::new().await else { return };
    let repo = PostgresExecutionRepository::new(db.pool.clone());
    let tenant = insert_tenant(&db.pool, "steps-record").await;
    let run = in_its_first_try(&db.pool, &tenant).await;
    repo.save_for_tenant(&tenant, &run).await.unwrap();
    let steps = vec![step(0, "a"), step(1, "b"), step(2, "c")];
    repo.store_steps_for_tenant(&tenant, run.id, 1, &steps)
        .await
        .unwrap();

    let whole = Some(as_stored(&steps));
    let by_tenant = repo
        .find_by_id_for_tenant(&tenant, run.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(steps_read(&by_tenant), whole, "in their order, as stored");
    let by_id = repo.find_by_id_unscoped(run.id).await.unwrap().unwrap();
    assert_eq!(steps_read(&by_id), whole);
    let recent = repo.find_recent_for_tenant(&tenant, 10, 0).await.unwrap();
    assert_eq!(steps_read(&recent[0]), whole);
    let of_agent = repo
        .find_by_agent_for_tenant(&tenant, run.agent_id, 10, 0)
        .await
        .unwrap();
    assert_eq!(steps_read(&of_agent[0]), whole);
    let every = repo.list_recent_all_paginated(10, 0).await.unwrap();
    assert_eq!(steps_read(&every[0]), whole);

    let record = repo
        .find_record_for_tenant(&tenant, run.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(steps_read(&record), None, "the record holds no step");
    let record = repo.find_record_unscoped(run.id).await.unwrap().unwrap();
    assert_eq!(steps_read(&record), None);

    // Step rows that nothing can be read from: a read that loaded them
    // fails, and the read of the record does not.
    sqlx::query("UPDATE execution_steps SET step = '7'::jsonb WHERE execution_id = $1")
        .bind(run.id.0)
        .execute(&db.pool)
        .await
        .unwrap();
    assert!(repo.find_by_id_for_tenant(&tenant, run.id).await.is_err());
    assert!(repo.find_by_id_unscoped(run.id).await.is_err());
    assert!(repo
        .find_record_for_tenant(&tenant, run.id)
        .await
        .unwrap()
        .is_some());
    assert!(repo.find_record_unscoped(run.id).await.unwrap().is_some());
    db.drop().await;
}

#[tokio::test]
async fn a_save_of_a_run_read_with_its_steps_leaves_them_in_their_rows() {
    let Some(db) = Db::new().await else { return };
    let repo = PostgresExecutionRepository::new(db.pool.clone());
    let tenant = insert_tenant(&db.pool, "steps-save").await;
    let run = in_its_first_try(&db.pool, &tenant).await;
    repo.save_for_tenant(&tenant, &run).await.unwrap();
    let steps = vec![step(0, "a"), step(1, "b")];
    repo.store_steps_for_tenant(&tenant, run.id, 1, &steps)
        .await
        .unwrap();
    let rows = row_versions(&db.pool, run.id).await;

    let mut read = repo.find_by_id_unscoped(run.id).await.unwrap().unwrap();
    assert_eq!(steps_read(&read), Some(as_stored(&steps)));
    read.complete_iteration("done".to_string());
    read.complete();
    assert!(repo.end_for_tenant(&tenant, &read).await.unwrap());

    assert!(
        !record_holds_steps(&db.pool, run.id).await,
        "the steps were not copied into the record"
    );
    assert_eq!(row_versions(&db.pool, run.id).await, rows);
    let after = repo
        .find_by_id_for_tenant(&tenant, run.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(steps_read(&after), Some(as_stored(&steps)));
    assert_eq!(after.iterations()[0].output.as_deref(), Some("done"));
    db.drop().await;
}

#[tokio::test]
async fn only_the_tenant_and_the_process_that_own_a_run_store_a_step_of_it() {
    let Some(db) = Db::new().await else { return };
    let tenant = insert_tenant(&db.pool, "steps-owner").await;
    let other = insert_tenant(&db.pool, "steps-other").await;
    let me = NodeProcess {
        node_id: NodeId::new(),
        incarnation: NodeIncarnation(1),
    };
    let ownership = Arc::new(ExecutionOwnership::default());
    ownership.claim_for(me).unwrap();
    let repo = PostgresExecutionRepository::new(db.pool.clone()).with_ownership(ownership);
    let run = in_its_first_try(&db.pool, &tenant).await;
    repo.save_for_tenant(&tenant, &run).await.unwrap();
    let steps = vec![step(0, "a")];

    let foreign = repo
        .store_steps_for_tenant(&other, run.id, 1, &steps)
        .await
        .unwrap_err();
    assert!(matches!(foreign, RepositoryError::NotFound(_)), "{foreign}");
    let no_try = repo
        .store_steps_for_tenant(&tenant, run.id, 2, &steps)
        .await
        .unwrap_err();
    assert!(matches!(no_try, RepositoryError::NotFound(_)), "{no_try}");
    assert_eq!(rows_of(&db.pool, run.id).await, 0);

    repo.store_steps_for_tenant(&tenant, run.id, 1, &steps)
        .await
        .unwrap();
    assert_eq!(rows_of(&db.pool, run.id).await, 1);

    // Another process adopts the run (ADR-152 D5.7): this one stores no
    // further step of it.
    sqlx::query(
        "UPDATE executions SET owner_epoch = owner_epoch + 1, owner_node_id = $2, \
         owner_incarnation = 1 WHERE id = $1",
    )
    .bind(run.id.0)
    .bind(NodeId::new().0)
    .execute(&db.pool)
    .await
    .unwrap();
    let fenced = repo
        .store_steps_for_tenant(&tenant, run.id, 1, &[step(0, "a"), step(1, "b")])
        .await
        .unwrap_err();
    assert!(matches!(fenced, RepositoryError::Fenced(_)), "{fenced}");
    assert_eq!(rows_of(&db.pool, run.id).await, 1);
    db.drop().await;
}

#[tokio::test]
async fn the_steps_of_a_run_go_with_it() {
    let Some(db) = Db::new().await else { return };
    let repo = PostgresExecutionRepository::new(db.pool.clone());
    let tenant = insert_tenant(&db.pool, "steps-gone").await;
    let run = in_its_first_try(&db.pool, &tenant).await;
    let kept = in_its_first_try(&db.pool, &tenant).await;
    for execution in [&run, &kept] {
        repo.save_for_tenant(&tenant, execution).await.unwrap();
        repo.store_steps_for_tenant(&tenant, execution.id, 1, &[step(0, "a")])
            .await
            .unwrap();
    }

    // Only a run that has ended is deleted.
    sqlx::query("UPDATE executions SET status = 'completed' WHERE id = $1")
        .bind(run.id.0)
        .execute(&db.pool)
        .await
        .unwrap();
    repo.delete_for_tenant(&tenant, run.id).await.unwrap();
    assert_eq!(rows_of(&db.pool, run.id).await, 0);
    assert_eq!(rows_of(&db.pool, kept.id).await, 1);
    db.drop().await;
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A git step owns its storage events (migration 082)
//!
//! A git step's mount is registered under an id of the step's own, which
//! names no execution, so every storage event it raised broke
//! `storage_events_execution_id_fkey` and was lost (`storage-faults` (b),
//! 2026-12-12). Migration 082 gives the step a column of its own and holds
//! every event to exactly one owner.
//!
//! Runs every migration in a PostgreSQL database of its own, reached through
//! PgBouncer in transaction mode (`test_db`: `AEGIS_TEST_POSTGRES_URL` and
//! `AEGIS_TEST_PGBOUNCER_URL`; without them it does nothing and says so, and
//! in CI it fails).
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure
//! - **Purpose:** Contract of the storage-event store for git steps

use aegis_orchestrator_core::domain::events::StorageEvent;
use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::repository::StorageEventRepository;
use aegis_orchestrator_core::domain::volume::VolumeId;
use aegis_orchestrator_core::infrastructure::repositories::postgres_storage_event::PostgresStorageEventRepository;
use sqlx::postgres::PgPool;
use sqlx::Row;

#[path = "../src/infrastructure/repositories/test_db.rs"]
mod test_db;
use test_db::TestDb;

async fn a_volume(pool: &PgPool) -> VolumeId {
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ('u-test', 'test', 'test', 'test') ON CONFLICT DO NOTHING",
    )
    .execute(pool)
    .await
    .expect("a tenant");
    let id = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO volumes (id, name, tenant_id, storage_class, backend, size_limit_bytes, \
         status, ownership) VALUES ($1, 'binding', 'u-test', '{}', '{}', 1000, '\"Available\"', '{}')",
    )
    .bind(id)
    .execute(pool)
    .await
    .expect("a volume");
    VolumeId(id)
}

fn written(step: ExecutionId, volume_id: VolumeId) -> StorageEvent {
    StorageEvent::FileWritten {
        execution_id: Some(step),
        workflow_execution_id: None,
        user_id: None,
        volume_id,
        path: "/.git/objects/pack/pack-1.pack".to_string(),
        offset: 0,
        bytes_written: 4096,
        duration_ms: 3,
        written_at: chrono::Utc::now(),
        caller_node_id: None,
        host_node_id: None,
        transport: None,
    }
}

/// A git step's event is stored under the step, with no execution: the
/// insert that broke the execution foreign key is accepted.
#[tokio::test]
async fn a_git_steps_event_is_stored_under_the_step() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let pool = db.pool.clone();
    let volume_id = a_volume(&pool).await;
    let step = ExecutionId::new();
    let repository = PostgresStorageEventRepository::new(pool.clone());

    let as_execution = repository.save(&written(step, volume_id)).await;
    assert!(
        as_execution.is_err(),
        "the step's id was stored as an execution's"
    );

    repository
        .save_for_git_step(&written(step, volume_id))
        .await
        .expect("the git step's event is stored");
    let row = sqlx::query(
        "SELECT execution_id, workflow_execution_id, git_step_id FROM storage_events \
         WHERE volume_id = $1",
    )
    .bind(volume_id.0)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(row.get::<Option<uuid::Uuid>, _>("execution_id"), None);
    assert_eq!(
        row.get::<Option<uuid::Uuid>, _>("workflow_execution_id"),
        None
    );
    assert_eq!(
        row.get::<Option<uuid::Uuid>, _>("git_step_id"),
        Some(step.0)
    );
    db.drop().await;
}

/// Every event has exactly one owner: none, or two, is refused.
#[tokio::test]
async fn an_event_has_exactly_one_owner() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let pool = db.pool.clone();
    let volume_id = a_volume(&pool).await;
    let insert = |workflow: Option<uuid::Uuid>, step: Option<uuid::Uuid>| {
        sqlx::query(
            "INSERT INTO storage_events (workflow_execution_id, git_step_id, volume_id, \
             event_type, path) VALUES ($1, $2, $3, 'FileWritten', '/f')",
        )
        .bind(workflow)
        .bind(step)
        .bind(volume_id.0)
    };

    assert!(
        insert(None, None).execute(&pool).await.is_err(),
        "an event with no owner was stored"
    );
    let workflow = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO workflow_executions (id, workflow_id, status, input) VALUES ($1, gen_random_uuid(), 'running', '{}')",
    )
    .bind(workflow)
    .execute(&pool)
    .await
    .ok();
    assert!(
        insert(Some(workflow), Some(uuid::Uuid::new_v4()))
            .execute(&pool)
            .await
            .is_err(),
        "an event with two owners was stored"
    );
    assert!(
        insert(None, Some(uuid::Uuid::new_v4()))
            .execute(&pool)
            .await
            .is_ok(),
        "an event owned by a git step alone was refused"
    );
    db.drop().await;
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A person owns the storage events of their own volume (migration 111)
//!
//! `FileOperationsService` reads, lists and creates directories on a
//! person's volume through `AegisFSAL`'s `*_for_user` operations (AEGIS
//! ADR-079 SD2, DEC-79 CLAUSE-722; aegis-architecture ITEM-177), and each
//! emits a `FileRead`, `DirectoryListed` or `FileCreated` naming the person
//! in `user_id`, with no execution, workflow execution or git step. The
//! storage-event store holds every event to exactly one owner (migration
//! 082's CHECK), so without an owner column of the person's own every such
//! event was refused and lost from the audit trail.
//!
//! Runs every migration in a PostgreSQL database of its own, reached through
//! PgBouncer in transaction mode (`test_db`: `AEGIS_TEST_POSTGRES_URL` and
//! `AEGIS_TEST_PGBOUNCER_URL`; without them it does nothing and says so, and
//! in CI it fails).
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure
//! - **Purpose:** Contract of the storage-event store for a person's events

use aegis_orchestrator_core::domain::events::StorageEvent;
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
         status, ownership) VALUES ($1, 'workshop', 'u-test', '{}', '{}', 1000, '\"Available\"', '{}')",
    )
    .bind(id)
    .execute(pool)
    .await
    .expect("a volume");
    VolumeId(id)
}

fn read_by(user: &str, volume_id: VolumeId) -> StorageEvent {
    StorageEvent::FileRead {
        execution_id: None,
        workflow_execution_id: None,
        user_id: Some(user.to_string()),
        volume_id,
        path: "/notes/a.txt".to_string(),
        offset: 0,
        bytes_read: 16,
        duration_ms: 1,
        read_at: chrono::Utc::now(),
        caller_node_id: None,
        host_node_id: None,
    }
}

/// A person's read of their own volume is stored under the person, with no
/// execution, workflow execution or git step, and reads back naming them.
#[tokio::test]
async fn a_persons_event_is_stored_under_the_person() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let pool = db.pool.clone();
    let volume_id = a_volume(&pool).await;
    let repository = PostgresStorageEventRepository::new(pool.clone());

    repository
        .save(&read_by("alice", volume_id))
        .await
        .expect("the person's event is stored");

    let row = sqlx::query(
        "SELECT execution_id, workflow_execution_id, git_step_id, user_id FROM storage_events \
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
    assert_eq!(row.get::<Option<uuid::Uuid>, _>("git_step_id"), None);
    assert_eq!(
        row.get::<Option<String>, _>("user_id").as_deref(),
        Some("alice")
    );
    db.drop().await;
}

/// A person is one owner among the four: a person and a git step together
/// are refused, and an event with no owner still is.
#[tokio::test]
async fn a_person_is_one_owner_among_four() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let pool = db.pool.clone();
    let volume_id = a_volume(&pool).await;
    let insert = |user: Option<&str>, step: Option<uuid::Uuid>| {
        sqlx::query(
            "INSERT INTO storage_events (user_id, git_step_id, volume_id, event_type, path) \
             VALUES ($1, $2, $3, 'FileRead', '/f')",
        )
        .bind(user.map(str::to_string))
        .bind(step)
        .bind(volume_id.0)
    };

    assert!(
        insert(None, None).execute(&pool).await.is_err(),
        "an event with no owner was stored"
    );
    assert!(
        insert(Some("alice"), Some(uuid::Uuid::new_v4()))
            .execute(&pool)
            .await
            .is_err(),
        "an event owned by a person and a git step was stored"
    );
    assert!(
        insert(Some("alice"), None).execute(&pool).await.is_ok(),
        "an event owned by a person alone was refused"
    );
    db.drop().await;
}

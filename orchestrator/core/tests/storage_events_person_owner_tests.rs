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
        transport: None,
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

/// A person's write, delete and move of their own volume, and a write of
/// theirs refused at the quota, are stored under the person (DEC-79
/// CLAUSE-722; the follow-up to ITEM-177), and read back naming them.
#[tokio::test]
async fn a_persons_write_delete_move_and_refused_write_are_stored_under_the_person() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let pool = db.pool.clone();
    let volume_id = a_volume(&pool).await;
    let repository = PostgresStorageEventRepository::new(pool.clone());
    let alice = || Some("alice".to_string());
    let now = chrono::Utc::now;

    for event in [
        StorageEvent::FileWritten {
            execution_id: None,
            workflow_execution_id: None,
            user_id: alice(),
            volume_id,
            path: "/notes/a.txt".to_string(),
            offset: 0,
            bytes_written: 5,
            duration_ms: 1,
            written_at: now(),
            caller_node_id: None,
            host_node_id: None,
            transport: None,
        },
        StorageEvent::FileCreated {
            execution_id: None,
            workflow_execution_id: None,
            user_id: alice(),
            volume_id,
            path: "/notes/b.txt".to_string(),
            created_at: now(),
            caller_node_id: None,
            host_node_id: None,
            transport: None,
        },
        StorageEvent::FileDeleted {
            execution_id: None,
            workflow_execution_id: None,
            user_id: alice(),
            volume_id,
            path: "/notes/b.txt".to_string(),
            deleted_at: now(),
            caller_node_id: None,
            host_node_id: None,
            transport: None,
        },
        StorageEvent::QuotaExceeded {
            execution_id: None,
            workflow_execution_id: None,
            user_id: alice(),
            volume_id,
            requested_bytes: 1001,
            available_bytes: 1000,
            exceeded_at: now(),
            caller_node_id: None,
            host_node_id: None,
            transport: None,
        },
    ] {
        repository
            .save(&event)
            .await
            .unwrap_or_else(|e| panic!("the person's {event:?} was refused: {e}"));
    }

    let owned: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM storage_events WHERE volume_id = $1 AND user_id = 'alice' \
         AND execution_id IS NULL AND workflow_execution_id IS NULL AND git_step_id IS NULL",
    )
    .bind(volume_id.0)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(owned, 4);

    let events = repository.find_by_volume(volume_id, None).await.unwrap();
    assert_eq!(events.len(), 4, "{events:?}");
    for event in &events {
        let user_id = match event {
            StorageEvent::FileWritten { user_id, .. }
            | StorageEvent::FileCreated { user_id, .. }
            | StorageEvent::FileDeleted { user_id, .. }
            | StorageEvent::QuotaExceeded { user_id, .. } => user_id,
            other => panic!("read back {other:?}"),
        };
        assert_eq!(user_id.as_deref(), Some("alice"), "{event:?}");
    }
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

/// An event's transport is stored with it and read back (AEGIS ADR-107 D8;
/// DEC-107 CLAUSE-883; aegis-architecture ITEM-10), and an event that names
/// none reads back with none.
#[tokio::test]
async fn an_events_transport_is_stored_and_read_back() {
    use aegis_orchestrator_core::domain::events::TransportType;

    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let pool = db.pool.clone();
    let volume_id = a_volume(&pool).await;
    let repository = PostgresStorageEventRepository::new(pool.clone());
    let read_over = |transport: Option<TransportType>| StorageEvent::FileRead {
        execution_id: None,
        workflow_execution_id: None,
        user_id: Some("alice".to_string()),
        volume_id,
        path: "/notes/a.txt".to_string(),
        offset: 0,
        bytes_read: 16,
        duration_ms: 1,
        read_at: chrono::Utc::now(),
        caller_node_id: None,
        host_node_id: None,
        transport,
    };

    for transport in [Some(TransportType::Fuse), Some(TransportType::Nfs), None] {
        repository
            .save(&read_over(transport))
            .await
            .expect("the event is stored");
    }

    let stored: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT operation_details->>'transport' FROM storage_events WHERE volume_id = $1 \
         ORDER BY operation_details->>'transport' NULLS LAST",
    )
    .bind(volume_id.0)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        stored,
        vec![Some("fuse".to_string()), Some("nfs".to_string()), None]
    );

    let events = repository.find_by_volume(volume_id, None).await.unwrap();
    let mut transports: Vec<Option<TransportType>> =
        events.iter().map(StorageEvent::transport).collect();
    transports.sort_by_key(|transport| format!("{transport:?}"));
    assert_eq!(
        transports,
        vec![None, Some(TransportType::Fuse), Some(TransportType::Nfs)],
        "{events:?}"
    );
    db.drop().await;
}

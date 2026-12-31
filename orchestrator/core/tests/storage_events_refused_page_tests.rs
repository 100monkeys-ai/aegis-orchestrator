// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The operators' page of refused storage operations
//!
//! The page shows the newest refused operations of every owner, a run or a
//! person: at most a few of any one owner, so that each owner with a refusal
//! has a place on it. The dashboard's number is counted in the store and is
//! the number of refusals it holds, whatever the page shows.
//!
//! The PostgreSQL tests run every migration in a database of their own,
//! reached through PgBouncer in transaction mode (`test_db`:
//! `AEGIS_TEST_POSTGRES_URL` and `AEGIS_TEST_PGBOUNCER_URL`; without them
//! they do nothing and say so, and in CI they fail).
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure
//! - **Purpose:** Contract of the storage-event store for the operators' page

use aegis_orchestrator_core::domain::events::StorageEvent;
use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::repository::StorageEventRepository;
use aegis_orchestrator_core::domain::volume::VolumeId;
use aegis_orchestrator_core::infrastructure::repositories::postgres_storage_event::PostgresStorageEventRepository;
use aegis_orchestrator_core::infrastructure::repositories::InMemoryStorageEventRepository;
use sqlx::postgres::PgPool;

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

/// A write refused at the quota, of a run or of a person.
fn refused(run: Option<ExecutionId>, user: Option<&str>, volume_id: VolumeId) -> StorageEvent {
    StorageEvent::QuotaExceeded {
        execution_id: run,
        workflow_execution_id: None,
        user_id: user.map(str::to_string),
        volume_id,
        requested_bytes: 1001,
        available_bytes: 1000,
        exceeded_at: chrono::Utc::now(),
        caller_node_id: None,
        host_node_id: None,
        transport: None,
    }
}

/// A read, which is no refusal.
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

fn person_of(event: &StorageEvent) -> Option<&str> {
    match event {
        StorageEvent::QuotaExceeded { user_id, .. } => user_id.as_deref(),
        other => panic!("the page holds {other:?}"),
    }
}

/// One owner's refusal, then 200 of another: the page holds the first
/// owner's one and five of the other's, newest first, and the count is 201.
#[tokio::test]
async fn the_page_holds_a_few_refusals_of_each_owner_and_the_count_holds_all() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let pool = db.pool.clone();
    let volume_id = a_volume(&pool).await;
    let repository = PostgresStorageEventRepository::new(pool.clone());

    repository
        .save(&refused(None, Some("bob"), volume_id))
        .await
        .expect("bob's refusal is stored");
    repository
        .save(&read_by("bob", volume_id))
        .await
        .expect("bob's read is stored");
    for _ in 0..200 {
        repository
            .save(&refused(None, Some("alice"), volume_id))
            .await
            .expect("alice's refusal is stored");
    }

    let page = repository.find_recent_violations(5, 100).await.unwrap();
    let of = |person: &str| {
        page.iter()
            .filter(|event| person_of(event) == Some(person))
            .count()
    };
    assert_eq!(of("alice"), 5, "{page:?}");
    assert_eq!(of("bob"), 1, "{page:?}");
    assert_eq!(page.len(), 6, "{page:?}");
    assert_eq!(person_of(&page[0]), Some("alice"), "the newest comes first");
    assert_eq!(person_of(&page[5]), Some("bob"), "the oldest comes last");

    assert_eq!(repository.count_violations().await.unwrap(), 201);
    db.drop().await;
}

/// The page is no longer than its limit.
#[tokio::test]
async fn the_page_is_no_longer_than_its_limit() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let pool = db.pool.clone();
    let volume_id = a_volume(&pool).await;
    let repository = PostgresStorageEventRepository::new(pool.clone());

    for person in ["alice", "bob", "carol", "dave"] {
        for _ in 0..2 {
            repository
                .save(&refused(None, Some(person), volume_id))
                .await
                .expect("the refusal is stored");
        }
    }

    let page = repository.find_recent_violations(1, 3).await.unwrap();
    assert_eq!(page.len(), 3, "{page:?}");
    let people: Vec<Option<&str>> = page.iter().map(person_of).collect();
    assert_eq!(people, vec![Some("dave"), Some("carol"), Some("bob")]);

    assert_eq!(repository.count_violations().await.unwrap(), 8);
    db.drop().await;
}

/// The store in memory keeps the same contract, with runs as the owners.
#[tokio::test]
async fn the_store_in_memory_keeps_the_same_contract() {
    let repository = InMemoryStorageEventRepository::new();
    let volume_id = VolumeId::new();
    let quiet = ExecutionId::new();
    let busy = ExecutionId::new();

    repository
        .save(&refused(Some(quiet), None, volume_id))
        .await
        .unwrap();
    repository.save(&read_by("bob", volume_id)).await.unwrap();
    for _ in 0..200 {
        repository
            .save(&refused(Some(busy), None, volume_id))
            .await
            .unwrap();
    }

    let page = repository.find_recent_violations(5, 100).await.unwrap();
    let runs: Vec<Option<ExecutionId>> = page.iter().map(StorageEvent::execution_id).collect();
    let mut expected = vec![Some(busy); 5];
    expected.push(Some(quiet));
    assert_eq!(runs, expected, "newest first, five of the one run");

    let short = repository.find_recent_violations(5, 2).await.unwrap();
    assert_eq!(short.len(), 2);

    assert_eq!(repository.count_violations().await.unwrap(), 201);
}

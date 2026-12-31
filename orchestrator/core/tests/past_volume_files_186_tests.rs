// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Migration 186: every deleted volume is made sure of once
//!
//! A volume recorded as deleted goes back to `deleting`, which the volume clean-up duty finishes. One whose directory a
//! volume in use has, or has its own under, is left as it is.
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure
//! - **Purpose:** Contract of migration 186

use aegis_orchestrator_core::domain::tenant::TenantId;
use serde_json::json;
use uuid::Uuid;

#[path = "../src/infrastructure/repositories/test_db.rs"]
mod test_db;
use test_db::TestDb;

const MIGRATION_186: &str = include_str!("../../../cli/migrations/186_past_volume_files_go.sql");

/// A database holding every migration before 186.
async fn before_186() -> Option<TestDb> {
    let db = TestDb::empty().await?;
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../cli/migrations");
    let mut migrations: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "sql"))
        .filter(|p| &*p.file_name().unwrap().to_string_lossy() < "186")
        .collect();
    migrations.sort();
    for migration in migrations {
        db.apply(&std::fs::read_to_string(&migration).unwrap())
            .await
            .unwrap_or_else(|e| panic!("{}: {e}", migration.display()));
    }
    Some(db)
}

async fn volume(db: &TestDb, id: Uuid, status: &str, backend: serde_json::Value) {
    sqlx::query(
        "INSERT INTO volumes \
             (id, name, tenant_id, storage_class, backend, size_limit_bytes, status, ownership) \
         VALUES ($1, 'v', $2, $3, $4, 1024, $5, $6)",
    )
    .bind(id)
    .bind(TenantId::default().as_str())
    .bind(json!({"type": "persistent"}))
    .bind(backend)
    .bind(json!(status))
    .bind(json!({"type": "persistent", "owner": "user-186"}))
    .execute(&db.pool)
    .await
    .unwrap();
}

async fn status(db: &TestDb, id: Uuid) -> String {
    sqlx::query_scalar("SELECT status #>> '{}' FROM volumes WHERE id = $1")
        .bind(id)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

fn at(path: String) -> serde_json::Value {
    json!({"type": "seaweed-f-s", "filer_endpoint": "http://localhost:8888", "remote_path": path})
}

#[tokio::test]
async fn a_deleted_volume_is_deleted_again_unless_its_directory_is_in_use() {
    let Some(db) = before_186().await else {
        return;
    };
    let own = |id: Uuid| format!("/aegis/volumes/t/{id}");
    let [past, live, shared, sharer, parent, child, foreign, host] =
        std::array::from_fn(|_| Uuid::new_v4());

    volume(&db, past, "deleted", at(own(past))).await;
    volume(&db, live, "available", at(own(live))).await;
    // Another volume, in use, has this one's directory.
    volume(&db, shared, "deleted", at(own(shared))).await;
    volume(&db, sharer, "detached", at(own(shared))).await;
    // Another volume, in use, has its directory under this one's.
    volume(&db, parent, "deleted", at(own(parent))).await;
    volume(
        &db,
        child,
        "attached",
        at(format!("{}/sub/dir", own(parent))),
    )
    .await;
    // The directory is not the volume's own.
    volume(&db, foreign, "deleted", at("/aegis/volumes/t".to_string())).await;
    volume(
        &db,
        host,
        "deleted",
        json!({"type": "host-path", "path": "/srv/x"}),
    )
    .await;

    db.apply(MIGRATION_186).await.unwrap();

    assert_eq!(status(&db, past).await, "deleting");
    assert_eq!(status(&db, live).await, "available");
    for left in [shared, parent, foreign, host] {
        assert_eq!(status(&db, left).await, "deleted");
    }
    db.drop().await;
}

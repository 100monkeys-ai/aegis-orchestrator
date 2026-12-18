// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! AegisFSAL's read cache of the filer's metadata against a real SeaweedFS
//! filer (ADR-036): two adapters on one filer stand for two cores serving
//! one volume. What one changes, the other's cache forgets when the filer's
//! metadata event arrives, and it then reads the filer's new answer.
//!
//! Runs when `AEGIS_SEAWEEDFS_E2E=1` and is skipped otherwise. The filer is
//! `AEGIS_SEAWEEDFS_E2E_FILER` (default `http://localhost:8888`), its gRPC
//! at port + 10000.

use std::time::{Duration, Instant};

use aegis_orchestrator_core::domain::storage::{FileHandle, StorageError, StorageProvider};
use aegis_orchestrator_core::infrastructure::storage::SeaweedFSAdapter;

const ENABLE: &str = "AEGIS_SEAWEEDFS_E2E";
const FILER: &str = "AEGIS_SEAWEEDFS_E2E_FILER";
/// How long an event may take to reach the other core's cache.
const EVENT_WITHIN: Duration = Duration::from_secs(2);

async fn live(adapter: &SeaweedFSAdapter) {
    let start = Instant::now();
    while !adapter.read_cache_live() {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "the read cache never went live: the filer's metadata events were not followed"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Poll `check` on `adapter` until it holds, and return how long that took.
async fn within<F, Fut>(what: &str, check: F) -> Duration
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let start = Instant::now();
    loop {
        if check().await {
            return start.elapsed();
        }
        assert!(
            start.elapsed() < EVENT_WITHIN,
            "{what}: not seen within {EVENT_WITHIN:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn what_one_core_changes_the_others_cache_forgets() {
    if std::env::var(ENABLE).as_deref() != Ok("1") {
        eprintln!("skipped: set {ENABLE}=1 with a SeaweedFS filer at {FILER} (default http://localhost:8888)");
        return;
    }
    let filer = std::env::var(FILER).unwrap_or_else(|_| "http://localhost:8888".to_string());
    let one = SeaweedFSAdapter::new(&filer);
    let other = SeaweedFSAdapter::new(&filer);
    live(&one).await;
    live(&other).await;

    let root = format!("/aegis-cache-e2e/{}", uuid::Uuid::new_v4());
    let file = format!("{root}/d/f");
    one.create_directory(&format!("{root}/d"))
        .await
        .expect("mkdir");

    // The other core remembers that the file is absent.
    assert!(matches!(
        other.stat(&file).await,
        Err(StorageError::FileNotFound(_))
    ));
    assert!(matches!(
        other.stat(&file).await,
        Err(StorageError::FileNotFound(_))
    ));
    let listed = other.readdir(&format!("{root}/d")).await.expect("listing");
    assert!(listed.is_empty());

    // One core makes it.
    let h = one.create_file(&file, 0o644).await.expect("create");
    one.write_at(&h, 0, b"hello").await.expect("write");
    let made = within("a file made through one core", || async {
        other
            .stat(&file)
            .await
            .map(|a| a.size == 5)
            .unwrap_or(false)
    })
    .await;
    let listed_after = within("the directory's new listing", || async {
        other
            .readdir(&format!("{root}/d"))
            .await
            .map(|l| l.len() == 1)
            .unwrap_or(false)
    })
    .await;

    // One core grows it.
    one.write_at(&FileHandle(file.as_bytes().to_vec()), 5, b" world")
        .await
        .expect("append");
    let grown = within("a file grown through one core", || async {
        other
            .stat(&file)
            .await
            .map(|a| a.size == 11)
            .unwrap_or(false)
    })
    .await;

    // One core moves the directory: the old path is gone for the other.
    one.rename(&format!("{root}/d"), &format!("{root}/e"))
        .await
        .expect("rename");
    let moved = within("a directory moved through one core", || async {
        matches!(other.stat(&file).await, Err(StorageError::FileNotFound(_)))
            && other.stat(&format!("{root}/e/f")).await.is_ok()
    })
    .await;

    eprintln!("seen by the other core after: made {made:?}, listed {listed_after:?}, grown {grown:?}, moved {moved:?}");
    one.delete_directory(&root).await.ok();
}

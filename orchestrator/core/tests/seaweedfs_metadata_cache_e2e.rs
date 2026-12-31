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

/// ITEM-646: the filer itself refuses to remove a folder that holds a file or
/// a folder, and the file stays; an empty folder goes.
#[tokio::test]
async fn the_filer_removes_only_an_empty_folder() {
    if std::env::var(ENABLE).as_deref() != Ok("1") {
        eprintln!("skipped: set {ENABLE}=1 with a SeaweedFS filer at {FILER} (default http://localhost:8888)");
        return;
    }
    let filer = std::env::var(FILER).unwrap_or_else(|_| "http://localhost:8888".to_string());
    let adapter = SeaweedFSAdapter::new(&filer);
    let root = format!("/aegis-e2e/empty-folder-{}", uuid::Uuid::new_v4());
    let (folder, file) = (format!("{root}/d"), format!("{root}/d/f"));
    adapter.create_directory(&folder).await.expect("mkdir");
    let handle = adapter.create_file(&file, 0o644).await.expect("create");
    adapter.write_at(&handle, 0, b"kept").await.expect("write");

    for path in [&folder, &root] {
        let answer = adapter.delete_empty_directory(path).await;
        assert!(
            matches!(answer, Err(StorageError::NotEmpty(_))),
            "{path}: {answer:?}"
        );
    }
    let kept = adapter.read_at(&handle, 0, 4).await.expect("the file");
    assert_eq!(kept, b"kept");

    adapter.delete_file(&file).await.expect("unlink");
    for path in [&folder, &root] {
        adapter
            .delete_empty_directory(path)
            .await
            .expect("an empty folder");
        let gone = adapter.stat(path).await;
        assert!(
            matches!(gone, Err(StorageError::FileNotFound(_))),
            "{path}: {gone:?}"
        );
    }
}

/// `stat` answers a file's size from the filer's entry metadata, with no
/// HEAD: on a real filer that size is the length a HEAD reports, for a file
/// written whole, grown by an offset write past a hole, rewritten shorter at
/// 0, and truncated both ways.
#[tokio::test]
async fn a_files_entry_size_is_the_length_the_filer_serves() {
    if std::env::var(ENABLE).as_deref() != Ok("1") {
        eprintln!("skipped: set {ENABLE}=1 with a SeaweedFS filer at {FILER} (default http://localhost:8888)");
        return;
    }
    let filer = std::env::var(FILER).unwrap_or_else(|_| "http://localhost:8888".to_string());
    let adapter = SeaweedFSAdapter::new(&filer);
    let http = reqwest::Client::new();
    let base = format!(
        "/aegis-e2e/entry-size-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    adapter.create_directory(&base).await.expect("base");

    let served = |path: String| {
        let http = http.clone();
        let url = format!("{filer}{path}");
        async move {
            let head = http.head(&url).send().await.expect("head");
            assert!(head.status().is_success(), "HEAD {path}: {}", head.status());
            head.headers()
                .get("content-length")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok())
                .expect("content-length")
        }
    };
    let check = |what: &'static str, path: String, expected: u64| {
        let adapter = &adapter;
        let served = &served;
        async move {
            let size = adapter.stat(&path).await.expect("stat").size;
            let length = served(path.clone()).await;
            assert_eq!(
                (size, length),
                (expected, expected),
                "{what}: the entry's size and the served length"
            );
        }
    };

    let small = format!("{base}/small");
    adapter.create_file(&small, 0o644).await.expect("create");
    check("an empty file", small.clone(), 0).await;
    let h = FileHandle(small.as_bytes().to_vec());
    adapter.write_at(&h, 0, b"hello").await.expect("write");
    check("a small file written whole", small.clone(), 5).await;

    let big = format!("{base}/big");
    adapter.create_file(&big, 0o644).await.expect("create");
    let h = FileHandle(big.as_bytes().to_vec());
    adapter
        .write_at(&h, 0, &vec![7u8; 3 * 1024 * 1024])
        .await
        .expect("write");
    check("a 3 MiB file written whole", big.clone(), 3 * 1024 * 1024).await;
    adapter
        .write_at(&h, 4 * 1024 * 1024, b"tail")
        .await
        .expect("offset write");
    check(
        "grown past a hole by an offset write",
        big.clone(),
        4 * 1024 * 1024 + 4,
    )
    .await;
    adapter
        .write_at(&h, 0, b"head")
        .await
        .expect("short write at 0");
    check("rewritten shorter at 0", big.clone(), 4 * 1024 * 1024 + 4).await;
    adapter.truncate(&big, 1000).await.expect("shrink");
    check("truncated shorter", big.clone(), 1000).await;
    adapter.truncate(&big, 5000).await.expect("grow");
    check("truncated longer", big.clone(), 5000).await;

    adapter.delete_directory(&base).await.expect("clean up");
}

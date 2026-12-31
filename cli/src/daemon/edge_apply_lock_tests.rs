// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! One apply at a time on a host (ADR-157 E3).

use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};

use super::edge_apply_lock::{apply_at, take};

const SOON: Duration = Duration::from_millis(50);
const LONG: Duration = Duration::from_secs(20);

fn named(state: &str, version: u64) -> Value {
    json!({ "id": "3f0c1a52-6f5e-4c39-9d0e-0b8f5a3f7f11", "state": state, "version": version })
}

fn writes(path: &Path, content: &str) -> Value {
    json!({
        "apply": named("motd", 2),
        "resources": [{ "id": "motd", "kind": "file", "path": path, "content": content }],
    })
}

#[tokio::test]
async fn a_second_apply_on_the_host_changes_nothing_and_names_the_first() {
    let dir = tempfile::tempdir().unwrap();
    let lock = dir.path().join("apply.lock");
    let file = dir.path().join("motd");
    let _held = take(&lock, &named("web", 7), SOON).await.unwrap();

    let report = apply_at(&lock, SOON, &writes(&file, "hi\n"), false).await;

    assert!(!file.exists(), "the second apply wrote: {report}");
    assert_eq!(report["changed"], 0, "{report}");
    assert_eq!(report["failed"], 1, "{report}");
    assert_eq!(report["busy"], named("web", 7), "{report}");
    let words = report["resources"][0]["diff"].as_str().unwrap();
    assert!(words.contains("web version 7"), "{words}");
    assert!(
        words.contains("3f0c1a52-6f5e-4c39-9d0e-0b8f5a3f7f11"),
        "{words}"
    );
    assert!(words.contains("nothing was changed"), "{words}");
}

#[tokio::test]
async fn a_second_apply_runs_as_soon_as_the_first_is_done() {
    let dir = tempfile::tempdir().unwrap();
    let lock = dir.path().join("apply.lock");
    let file = dir.path().join("motd");
    let held = take(&lock, &named("web", 7), SOON).await.unwrap();
    let release = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(held);
    });

    let report = apply_at(&lock, LONG, &writes(&file, "hi\n"), false).await;

    release.await.unwrap();
    assert_eq!(report["failed"], 0, "{report}");
    assert_eq!(report["changed"], 1, "{report}");
    assert!(report.get("busy").is_none(), "{report}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "hi\n");
}

/// What the kernel holds is what counts: the file a stopped daemon left
/// behind, with its apply's name in it, holds nobody up.
#[tokio::test]
async fn a_file_left_by_a_daemon_that_is_gone_holds_nobody_up() {
    let dir = tempfile::tempdir().unwrap();
    let lock = dir.path().join("apply.lock");
    std::fs::write(&lock, named("web", 7).to_string()).unwrap();
    let file = dir.path().join("motd");

    let report = apply_at(&lock, SOON, &writes(&file, "hi\n"), false).await;

    assert_eq!(report["changed"], 1, "{report}");
}

#[tokio::test]
async fn a_plan_waits_for_nobody() {
    let dir = tempfile::tempdir().unwrap();
    let lock = dir.path().join("apply.lock");
    let file = dir.path().join("motd");
    let _held = take(&lock, &named("web", 7), SOON).await.unwrap();

    let report = apply_at(&lock, SOON, &writes(&file, "hi\n"), true).await;

    assert_eq!(report["failed"], 0, "{report}");
    assert_eq!(report["changed"], 1, "{report}");
    assert!(!file.exists());
}

/// An apply that cannot tell whether another one runs does not run.
#[tokio::test]
async fn an_apply_that_cannot_take_the_lock_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let lock = dir.path().join("missing").join("apply.lock");
    std::fs::write(dir.path().join("missing"), "a file, not a directory").unwrap();
    let file = dir.path().join("motd");

    let report = apply_at(&lock, SOON, &writes(&file, "hi\n"), false).await;

    assert!(!file.exists());
    assert_eq!(report["failed"], 1, "{report}");
    assert!(report.get("busy").is_none(), "{report}");
}

/// A command's numbers reach the daemon as decimals.
#[tokio::test]
async fn a_version_that_came_as_a_decimal_is_told_as_a_whole_number() {
    let dir = tempfile::tempdir().unwrap();
    let lock = dir.path().join("apply.lock");
    let name = json!({ "state": "web", "version": 7.0 });
    let _held = take(&lock, &name, SOON).await.unwrap();

    let report = apply_at(&lock, SOON, &writes(&dir.path().join("m"), "hi\n"), false).await;

    assert_eq!(
        report["busy"],
        json!({ "state": "web", "version": 7 }),
        "{report}"
    );
}

/// The name comes from a file on the host: only what a name can be is told.
#[tokio::test]
async fn only_a_well_formed_name_of_the_first_apply_is_told() {
    let dir = tempfile::tempdir().unwrap();
    let lock = dir.path().join("apply.lock");
    let odd = json!({ "id": "not an id", "state": "web\nand more words", "version": "x" });
    let _held = take(&lock, &odd, SOON).await.unwrap();

    let report = apply_at(&lock, SOON, &writes(&dir.path().join("m"), "hi\n"), false).await;

    assert_eq!(report["busy"], json!({}), "{report}");
    assert!(!report.to_string().contains("more words"), "{report}");
    assert!(!report.to_string().contains("not an id"), "{report}");
}

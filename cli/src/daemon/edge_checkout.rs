// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `host.checkout` on an edge daemon (AEGIS ADR-157 D4, zaru ITEM-729 v14):
//! files of a run's Carbon Forge tree, which the orchestrator read from the
//! run's verified tree and sent inside the sealed command, written into a
//! fresh directory. The host holds no source credential: it never reads the
//! source itself. Every file is checked against its SHA-256, and the set
//! against its digest, before anything is written, and the directory
//! appears whole, by a rename, or not at all.
//!
//! A tree too large for one message comes in parts (zaru ITEM-818). They are
//! gathered in `<dest>.partial-<id>`, and at the last part what is there is
//! read back and must be the whole set, file for file, before the rename. A
//! part that fails removes them all; what a checkout that stopped half way
//! left is removed by the next one to the same `dest`, an hour on.

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use aegis_orchestrator_core::domain::run_tree::{checkout_digest, sha256_hex, Checkout};
use serde_json::{json, Value};

/// Write the checkout `args` names: `{ok, dest, files, files_sha256}`, or
/// `{ok: false, error}` with nothing written.
pub async fn checkout(args: &Value) -> Value {
    match write(args).await {
        Ok(report) => report,
        Err(error) => json!({ "ok": false, "error": format!("host.checkout: {error}") }),
    }
}

async fn write(args: &Value) -> Result<Value, String> {
    let checkout: Checkout = serde_json::from_value(args.clone()).map_err(|e| e.to_string())?;
    let files = checkout.verified()?;
    let dest = Path::new(&checkout.dest);
    if tokio::fs::symlink_metadata(dest).await.is_ok() {
        return Err(format!(
            "{} already exists: a checkout is written into a fresh directory",
            checkout.dest
        ));
    }
    let (id, first, last) = match &checkout.part {
        Some(part) => (part.id, part.first, part.last),
        None => (uuid::Uuid::new_v4(), true, true),
    };
    let partial = PathBuf::from(format!("{}{PARTIAL}{id}", checkout.dest));
    if first {
        remove_abandoned(dest).await;
        make_partial(&partial).await?;
    } else if !is_own_directory(&partial).await {
        return Err(format!(
            "the parts of {} before this one are not here: start the checkout again",
            checkout.dest
        ));
    }
    let gathered: Result<usize, String> = async {
        write_into(&partial, &files).await?;
        if !last {
            return Ok(files.len());
        }
        let count = match &checkout.part {
            Some(part) => check_set(&partial, &part.set_sha256).await?,
            None => files.len(),
        };
        finish(&partial, dest, checkout.owner.as_deref()).await?;
        Ok(count)
    }
    .await;
    let count = match gathered {
        Ok(count) => count,
        Err(e) => {
            let _ = tokio::fs::remove_dir_all(&partial).await;
            return Err(e);
        }
    };
    let digest = match &checkout.part {
        Some(part) if last => &part.set_sha256,
        _ => &checkout.files_sha256,
    };
    Ok(json!({
        "ok": true,
        "dest": checkout.dest,
        "complete": last,
        "files": count,
        "files_sha256": digest,
    }))
}

/// Between a checkout's `dest` and its id, in the name of the directory its
/// files are gathered in.
const PARTIAL: &str = ".partial-";

/// How long a checkout may stand unfinished before the next one to the same
/// `dest` removes it.
const ABANDONED_AFTER: Duration = Duration::from_secs(60 * 60);

/// A fresh directory for a checkout's files, this daemon's alone until it is
/// whole.
async fn make_partial(partial: &Path) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("{} could not be made: {e}", partial.display());
    if let Some(parent) = partial.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(failed)?;
    }
    tokio::fs::create_dir(partial).await.map_err(failed)?;
    tokio::fs::set_permissions(partial, std::fs::Permissions::from_mode(0o700))
        .await
        .map_err(failed)
}

/// Whether `path` is a directory this daemon made: not a link, nor another
/// user's directory put in its place between two parts.
async fn is_own_directory(path: &Path) -> bool {
    // SAFETY: `geteuid()` has no preconditions and cannot fail.
    let me = unsafe { libc::geteuid() };
    tokio::fs::symlink_metadata(path)
        .await
        .is_ok_and(|found| found.is_dir() && found.uid() == me)
}

/// Remove what earlier checkouts to `dest` left unfinished. One that cannot
/// be read or removed is left.
async fn remove_abandoned(dest: &Path) {
    let (Some(parent), Some(name)) = (dest.parent(), dest.file_name()) else {
        return;
    };
    let prefix = format!("{}{PARTIAL}", name.to_string_lossy());
    let Ok(mut entries) = tokio::fs::read_dir(parent).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        if !entry.file_name().to_string_lossy().starts_with(&prefix) {
            continue;
        }
        let abandoned = entry
            .metadata()
            .await
            .and_then(|found| found.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > ABANDONED_AFTER));
        if abandoned {
            let _ = tokio::fs::remove_dir_all(entry.path()).await;
        }
    }
}

/// Read back every file under `root` and refuse unless together they are the
/// set of digest `set_sha256`, no file more and none less. Answers how many.
async fn check_set(root: &Path, set_sha256: &str) -> Result<usize, String> {
    let mut found: Vec<(String, &str, String)> = Vec::new();
    let mut directories = vec![root.to_path_buf()];
    while let Some(directory) = directories.pop() {
        let failed = |e: std::io::Error| format!("{} could not be read: {e}", directory.display());
        let mut entries = tokio::fs::read_dir(&directory).await.map_err(failed)?;
        while let Some(entry) = entries.next_entry().await.map_err(failed)? {
            let at = entry.path();
            let metadata = entry.metadata().await.map_err(failed)?;
            if metadata.is_dir() {
                directories.push(at);
                continue;
            }
            let path = at.strip_prefix(root).ok().and_then(Path::to_str);
            let (Some(path), true) = (path, metadata.is_file()) else {
                return Err(format!("{} is not a file that was sent", at.display()));
            };
            let bytes = tokio::fs::read(&at).await.map_err(failed)?;
            let mode = match metadata.permissions().mode() & 0o111 {
                0 => "100644",
                _ => "100755",
            };
            found.push((path.to_string(), mode, sha256_hex(&bytes)));
        }
    }
    let digest = checkout_digest(
        found
            .iter()
            .map(|(path, mode, sha256)| (path.as_str(), *mode, sha256.as_str())),
    );
    if digest != set_sha256 {
        return Err(format!(
            "the parts' digest is {digest}, not {set_sha256}: nothing was made of them"
        ));
    }
    Ok(found.len())
}

/// Make `dest` of the gathered `partial`: opened to its readers, given to
/// `owner` when one is named, and renamed into place.
async fn finish(partial: &Path, dest: &Path, owner: Option<&str>) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("{} could not be made: {e}", dest.display());
    tokio::fs::set_permissions(partial, std::fs::Permissions::from_mode(0o755))
        .await
        .map_err(failed)?;
    if let Some(owner) = owner {
        let status = tokio::process::Command::new("chown")
            .arg("-R")
            .arg(format!("{owner}:"))
            .arg(partial)
            .status()
            .await
            .map_err(|e| format!("chown could not run: {e}"))?;
        if !status.success() {
            return Err(format!("chown -R {owner}: failed ({status})"));
        }
    }
    tokio::fs::rename(partial, dest).await.map_err(failed)
}

/// Each of `files` under `root`, with its mode, its directories made first.
async fn write_into(root: &Path, files: &[(String, u32, Vec<u8>)]) -> Result<(), String> {
    for (path, mode, bytes) in files {
        let at = root.join(path);
        if let Some(parent) = at.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("{} could not be made: {e}", parent.display()))?;
        }
        tokio::fs::write(&at, bytes)
            .await
            .map_err(|e| format!("{path} could not be written: {e}"))?;
        tokio::fs::set_permissions(&at, std::fs::Permissions::from_mode(*mode))
            .await
            .map_err(|e| format!("{path}'s mode could not be set: {e}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use aegis_orchestrator_core::domain::run_tree::CheckoutFile;
    use base64::Engine as _;

    fn file(path: &str, mode: &str, bytes: &[u8]) -> CheckoutFile {
        CheckoutFile {
            path: path.to_string(),
            mode: mode.to_string(),
            sha256: sha256_hex(bytes),
            content_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
        }
    }

    fn args(dest: &Path, files: Vec<CheckoutFile>) -> Value {
        let files_sha256 = checkout_digest(
            files
                .iter()
                .map(|f| (f.path.as_str(), f.mode.as_str(), f.sha256.as_str())),
        );
        serde_json::to_value(Checkout {
            dest: dest.display().to_string(),
            owner: None,
            files,
            files_sha256,
            tree: None,
            part: None,
        })
        .unwrap()
    }

    /// The parts of one checkout of `files`, one file to a part.
    fn parts(dest: &Path, files: &[CheckoutFile]) -> Vec<Value> {
        let whole = args(dest, files.to_vec());
        let id = uuid::Uuid::new_v4();
        files
            .iter()
            .enumerate()
            .map(|(i, file)| {
                let mut part = args(dest, vec![file.clone()]);
                part["part"] = json!({
                    "id": id,
                    "first": i == 0,
                    "last": i + 1 == files.len(),
                    "set_sha256": whole["files_sha256"],
                });
                part
            })
            .collect()
    }

    fn left_in(dir: &Path) -> usize {
        std::fs::read_dir(dir).unwrap().count()
    }

    /// AEGIS ADR-157 D4 (zaru ITEM-818): a checkout in parts appears only
    /// with its last part, whole, a submodule's files at their link's path.
    #[tokio::test]
    async fn a_checkout_in_parts_appears_whole_with_its_last() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("cut-3");
        let files = [
            file("Makefile", "100644", b"all:\n"),
            file("run.sh", "100755", b"#!/bin/sh\n"),
            file("vendor/proto/a.proto", "100644", b"syntax\n"),
        ];
        let parts = parts(&dest, &files);
        for part in &parts[..2] {
            let report = checkout(part).await;
            assert_eq!(report["ok"], true, "{report}");
            assert!(!dest.exists(), "it appeared before its last part");
        }
        let report = checkout(&parts[2]).await;
        assert_eq!(report["ok"], true, "{report}");
        assert_eq!(report["files"], 3);
        assert_eq!(report["files_sha256"], parts[0]["part"]["set_sha256"]);
        assert_eq!(
            std::fs::read(dest.join("vendor/proto/a.proto")).unwrap(),
            b"syntax\n"
        );
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dest.join("run.sh")), 0o755);
        assert_eq!(mode(&dest), 0o755);
        assert_eq!(left_in(dir.path()), 1, "nothing but the checkout is left");
    }

    /// A part that never came, one with no first part here, or a file put
    /// beside the parts makes no checkout and leaves nothing behind.
    #[tokio::test]
    async fn a_checkout_that_is_not_the_whole_set_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("cut-4");
        let files = [
            file("a", "100644", b"a\n"),
            file("b", "100644", b"b\n"),
            file("c", "100644", b"c\n"),
        ];
        let missing = parts(&dest, &files);
        assert_eq!(checkout(&missing[0]).await["ok"], true);
        let report = checkout(&missing[2]).await;
        assert_eq!(report["ok"], false);
        assert!(
            report["error"].as_str().unwrap().contains("digest"),
            "{report}"
        );
        assert_eq!(left_in(dir.path()), 0);

        let headless = checkout(&parts(&dest, &files)[1]).await;
        assert_eq!(headless["ok"], false, "{headless}");
        assert_eq!(left_in(dir.path()), 0);

        let added = parts(&dest, &files[..2]);
        assert_eq!(checkout(&added[0]).await["ok"], true);
        let staged = std::fs::read_dir(dir.path()).unwrap().next().unwrap();
        std::fs::write(staged.unwrap().path().join("extra"), b"x").unwrap();
        assert_eq!(checkout(&added[1]).await["ok"], false);
        assert_eq!(left_in(dir.path()), 0);
    }

    /// The files are written with their modes into a fresh directory, and
    /// a second checkout into it is refused.
    #[tokio::test]
    async fn a_checkout_writes_its_files_with_their_modes_into_a_fresh_directory() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("cut-1");
        let files = vec![
            file("Makefile", "100644", b"all:\n"),
            file("scripts/deploy.sh", "100755", b"#!/bin/sh\n"),
        ];
        let report = checkout(&args(&dest, files.clone())).await;
        assert_eq!(report["ok"], true, "{report}");
        assert_eq!(report["files"], 2);
        assert_eq!(std::fs::read(dest.join("Makefile")).unwrap(), b"all:\n");
        let mode = std::fs::metadata(dest.join("scripts/deploy.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o755);

        let again = checkout(&args(&dest, files)).await;
        assert_eq!(again["ok"], false);
        assert!(
            again["error"].as_str().unwrap().contains("fresh directory"),
            "{again}"
        );
    }

    /// A file whose bytes do not hash to its SHA-256, or a set whose digest
    /// differs, writes nothing.
    #[tokio::test]
    async fn a_file_that_does_not_hash_to_its_sha256_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("cut-2");
        let mut bad = file("Makefile", "100644", b"all:\n");
        bad.content_base64 = base64::engine::general_purpose::STANDARD.encode(b"rm -rf /\n");
        let report = checkout(&args(&dest, vec![bad])).await;
        assert_eq!(report["ok"], false);
        assert!(
            report["error"].as_str().unwrap().contains("Makefile"),
            "{report}"
        );
        assert!(!dest.exists());

        let mut wrong = args(&dest, vec![file("Makefile", "100644", b"all:\n")]);
        wrong["files_sha256"] = json!("0".repeat(64));
        let report = checkout(&wrong).await;
        assert!(
            report["error"].as_str().unwrap().contains("digest"),
            "{report}"
        );
        assert!(!dest.exists());
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            0,
            "no partial directory is left"
        );
    }
}

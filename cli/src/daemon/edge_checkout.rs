// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `host.checkout` on an edge daemon (AEGIS ADR-157 D4, zaru ITEM-729 v14):
//! files of a run's Carbon Forge tree, which the orchestrator read from the
//! run's verified tree and sent inside the sealed command, written into a
//! fresh directory. The host holds no source credential: it never reads the
//! source itself. Every file is checked against its SHA-256, and the set
//! against its digest, before anything is written, and the directory
//! appears whole, by a rename, or not at all.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use aegis_orchestrator_core::domain::run_tree::Checkout;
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
    let partial = format!("{}.partial-{}", checkout.dest, uuid::Uuid::new_v4());
    let written = write_into(Path::new(&partial), &files, checkout.owner.as_deref()).await;
    if let Err(e) = written {
        let _ = tokio::fs::remove_dir_all(&partial).await;
        return Err(e);
    }
    if let Err(e) = tokio::fs::rename(&partial, dest).await {
        let _ = tokio::fs::remove_dir_all(&partial).await;
        return Err(format!("{} could not be made: {e}", checkout.dest));
    }
    Ok(json!({
        "ok": true,
        "dest": checkout.dest,
        "files": files.len(),
        "files_sha256": checkout.files_sha256,
    }))
}

/// Each of `files` under `root`, with its mode, its directories made first,
/// then the whole of `root` given to `owner` when one is named.
async fn write_into(
    root: &Path,
    files: &[(String, u32, Vec<u8>)],
    owner: Option<&str>,
) -> Result<(), String> {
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
    if let Some(owner) = owner {
        let status = tokio::process::Command::new("chown")
            .arg("-R")
            .arg(format!("{owner}:"))
            .arg(root)
            .status()
            .await
            .map_err(|e| format!("chown could not run: {e}"))?;
        if !status.success() {
            return Err(format!("chown -R {owner}: failed ({status})"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use aegis_orchestrator_core::domain::run_tree::{checkout_digest, sha256_hex, CheckoutFile};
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
        })
        .unwrap()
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

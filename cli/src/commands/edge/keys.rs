// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `aegis edge keys rotate` — atomic dual-signature Ed25519 keypair rotation
//! per ADR-117 §"Key & token rotation". Generates a fresh keypair locally and
//! stores it as `node.key.next`, invokes the controller's `RotateEdgeKey`
//! gRPC, and atomically swaps the on-disk identity files on success. The
//! controller's 60s overlap window lets the in-flight `ConnectEdge` stream
//! survive the swap.
//!
//! While `node.key.next` is there, the controller knows this host by that key
//! or by `node.key`. The next rotation, token renewal or enrollment finds out
//! which, and the host keeps that one. A rotation then goes on to a key it has
//! just made: it never ends with one that was on disk before.
//!
//! A rotation, a renewal and an enrollment take turns ([`hold`]): two at once
//! could overwrite the one key the controller knows.

use aegis_orchestrator_core::infrastructure::aegis_cluster_proto::RotateEdgeKeyResponse;
use anyhow::{Context, Result};
use chrono::Utc;
use clap::Subcommand;
use dialoguer::Confirm;
use ed25519_dalek::SigningKey;
use std::fs;
use std::path::Path;
use std::time::Duration;

use super::grpc;
use crate::daemon::seal_client::SealSession;

#[derive(Debug, Subcommand)]
pub enum KeysCommand {
    /// Rotate the local edge daemon's Ed25519 keypair via the
    /// `RotateEdgeKey` gRPC RPC.
    Rotate {
        #[arg(long, default_value = "24h")]
        keep_old: String,
        #[arg(long)]
        force: bool,
    },
    /// Operator-side revoke through the `aegis.edge.host.revoke` tool over
    /// SEAL, in the workspace named with `--workspace`: evicts the daemon and
    /// disables further dispatches.
    RevokeRemote { node_id: String },
}

pub async fn run(cmd: KeysCommand, host: &str, port: u16) -> Result<()> {
    match cmd {
        KeysCommand::Rotate { keep_old, force } => rotate(&keep_old, force).await,
        KeysCommand::RevokeRemote { node_id } => {
            let workspace = crate::auth::explicit_workspace("aegis edge keys revoke-remote")?;
            revoke_remote(
                &super::spoke::session(host, port, workspace).await?,
                &node_id,
            )
            .await?;
            println!("revoked {node_id}");
            Ok(())
        }
    }
}

/// Revoke the edge `node_id` on `session`.
pub(crate) async fn revoke_remote(session: &SealSession, node_id: &str) -> Result<()> {
    const TOOL: &str = "aegis.edge.host.revoke";
    let answer = session
        .call_tool(TOOL, serde_json::json!({ "node_id": node_id }))
        .await?;
    super::spoke::refused(TOOL, &answer)
}

async fn rotate(keep_old: &str, force: bool) -> Result<()> {
    let keep_old_dur = grpc::parse_duration(keep_old)
        .with_context(|| format!("invalid --keep-old value: {keep_old}"))?;
    let state_dir = grpc::default_state_dir();

    // A host that is not enrolled is told so before it is asked anything.
    grpc::load_node_security_token(&state_dir)?;

    if grpc::edge_daemon_appears_running() && !force {
        eprintln!(
            "warning: aegis-edge.service appears active. The 60s controller \
             overlap window means the in-flight stream survives, but the \
             daemon process must reload its keypair on next reconnect."
        );
    }

    if !force {
        let proceed = Confirm::new()
            .with_prompt(
                "Rotate edge daemon keypair? This is destructive if the \
                 daemon is currently enrolled elsewhere with the old key.",
            )
            .default(false)
            .interact()
            .unwrap_or(false);
        if !proceed {
            anyhow::bail!("aborted");
        }
    }

    let _held = hold(&state_dir).await?;

    // An earlier rotation is not confirmed yet: a renewal finds the key that
    // the controller knows, and stores it. It uses the token up, so the other
    // key can no longer be taken, and goes.
    if next_key(&state_dir)?.is_some() {
        super::token::refresh_held(&state_dir)
            .await
            .context(UNCONFIRMED)?;
        forget_next_key(&state_dir);
    }

    let old_key = grpc::load_signing_key(&state_dir)?;
    let token = grpc::load_node_security_token(&state_dir)?;
    let node_id = grpc::node_id_from_token(&token)?;
    let endpoint = grpc::load_controller_endpoint(&state_dir)?;

    grpc::atomic_write_secret(
        &state_dir.join(KEEP_OLD),
        format!("{}s", keep_old_dur.as_secs()).as_bytes(),
    )?;

    // Stored before the controller is asked, because it may take the key and
    // its answer not arrive.
    let new_key = grpc::generate_signing_key();
    grpc::atomic_write_secret(&state_dir.join(NEXT_KEY), &new_key.to_bytes())?;
    let (resp, offered) = ask(&endpoint, &old_key, &new_key, &node_id, &token)
        .await
        .context(UNCONFIRMED)?;

    let archive_path = swap_keys_on_disk(&state_dir, &new_key)?;
    grpc::atomic_write_secret(
        &state_dir.join("node.token"),
        resp.node_security_token.as_bytes(),
    )?;
    forget_next_key(&state_dir);
    super::pinned_keys::take_at_renewal(&state_dir, offered.as_deref());

    prune_archive(&state_dir);

    let until = resp
        .overlap_until
        .and_then(|ts| chrono::DateTime::<Utc>::from_timestamp(ts.seconds, 0))
        .map(|t| t.to_rfc3339())
        .unwrap_or_else(|| "unknown".to_string());
    println!(
        "Rotation succeeded. Old key archived to {}; kept for at least {}, then deleted. \
         Controller overlap window ends at {}.",
        archive_path.display(),
        humanize(keep_old_dur),
        until,
    );
    Ok(())
}

/// The key a rotation shows the controller, in the state directory until the
/// host has stored it as its own.
const NEXT_KEY: &str = "node.key.next";

/// How long an archived key is kept, as the last `keys rotate` said.
const KEEP_OLD: &str = "keep-old";

/// Wait until no other `aegis edge` command changes this host's key or token,
/// and keep the others waiting until the answer is dropped. The system ends
/// the hold of a process that dies.
pub(super) async fn hold(state_dir: &Path) -> Result<fs::File> {
    fs::create_dir_all(state_dir).with_context(|| format!("mkdir -p {}", state_dir.display()))?;
    let path = state_dir.join(".lock");
    let file = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    for _ in 0..600 {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(fs::TryLockError::WouldBlock) => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(fs::TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("lock {}", path.display()));
            }
        }
    }
    anyhow::bail!(
        "another `aegis edge` command has been changing this host's key or token for a minute; \
         try again when it has ended"
    )
}

const UNCONFIRMED: &str =
    "the controller did not confirm the rotation, so this host keeps both its keys. Its daemon \
     finds the right one by itself, within about an hour; then rotate again. To finish at once, \
     enroll this host again with a new token and `--force`: it keeps its node id. If you rotate \
     because a key leaked, do neither: revoke this host now, then run `aegis edge logout` and \
     enroll it again";

/// The key of a rotation that is not confirmed yet, if there is one. A file
/// that holds no key counts as none.
pub(super) fn next_key(state_dir: &Path) -> Result<Option<SigningKey>> {
    let path = state_dir.join(NEXT_KEY);
    match fs::read(&path) {
        Ok(bytes) => {
            let seed: Option<[u8; 32]> = bytes.try_into().ok();
            Ok(seed.map(|seed| SigningKey::from_bytes(&seed)))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

/// Remove `node.key.next`, once the host has stored the key the controller
/// knows it by, and its token. The host works by then, so a file that cannot
/// be removed is a warning.
pub(super) fn forget_next_key(state_dir: &Path) {
    let path = state_dir.join(NEXT_KEY);
    match fs::remove_file(&path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => eprintln!(
            "aegis edge: could not remove {} ({e}). It is no longer needed; delete it.",
            path.display()
        ),
        _ => {}
    }
}

/// Store `key`, which the controller knows this host by, as the host's own,
/// unless it is that already.
pub(super) fn keep(state_dir: &Path, key: &SigningKey) -> Result<()> {
    let held = grpc::load_signing_key(state_dir).ok();
    if held.is_some_and(|held| held.to_bytes() == key.to_bytes()) {
        return Ok(());
    }
    swap_keys_on_disk(state_dir, key).map(|_| ())
}

/// Ask the controller to know this host by `new_key` in place of `old_key`.
/// With one key as both, this renews the token.
pub(super) async fn ask(
    endpoint: &str,
    old_key: &SigningKey,
    new_key: &SigningKey,
    node_id: &str,
    token: &str,
) -> Result<(RotateEdgeKeyResponse, Option<String>)> {
    let req = grpc::build_rotate_request(old_key, new_key, node_id, token)?;
    grpc::call_rotate(endpoint, req).await
}

/// Atomic on-disk swap:
///   1. copy the existing `node.key` + `node.key.pub` to
///      `archive/<UTC time>.key{,.pub}`. A copy is a new file, so its
///      modification time says since when it is in the archive, which
///      [`prune_archive`] goes by.
///   2. write the new key to a tempfile in the same directory and rename it
///      onto `node.key`, then the same for `node.key.pub`. There is never a
///      window where `node.key` is missing: it is the old key until the
///      rename, and the new one from then on.
fn swap_keys_on_disk(state_dir: &Path, new_key: &SigningKey) -> Result<std::path::PathBuf> {
    let archive_dir = state_dir.join("archive");
    fs::create_dir_all(&archive_dir).with_context(|| format!("mkdir {}", archive_dir.display()))?;
    grpc::set_file_perms(&archive_dir, 0o700)?;

    // To the microsecond: one command can replace two keys.
    let stamp = Utc::now().format("%Y%m%dT%H%M%S%.6fZ").to_string();
    let archived_key = archive_dir.join(format!("{stamp}.key"));
    let archived_pub = archive_dir.join(format!("{stamp}.key.pub"));

    let key_path = state_dir.join("node.key");
    let pub_path = state_dir.join("node.key.pub");

    match fs::read(&key_path) {
        Ok(old_key) => grpc::atomic_write_secret(&archived_key, &old_key)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("read {}", key_path.display())),
    }
    if let Ok(old_pub) = fs::read(&pub_path) {
        // Best-effort: pub file is informational; missing is fine.
        let _ = grpc::atomic_write_secret(&archived_pub, &old_pub);
    }

    grpc::atomic_write_secret(&key_path, &new_key.to_bytes())?;
    let new_pub = new_key.verifying_key().to_bytes();
    grpc::atomic_write_secret(&pub_path, &new_pub)?;

    Ok(archived_key)
}

/// Delete what has been in the archive for longer than the last rotation's
/// `--keep-old`, or than a day where none said it. Every rotation, renewal and
/// enrollment does this at its end, so a running daemon does it too. The host
/// has its key and token by then, so a file that stays is left to the next one.
pub(super) fn prune_archive(state_dir: &Path) {
    let Ok(entries) = fs::read_dir(state_dir.join("archive")) else {
        return;
    };
    let keep_old = fs::read_to_string(state_dir.join(KEEP_OLD))
        .ok()
        .and_then(|said| grpc::parse_duration(&said).ok())
        .unwrap_or(Duration::from_secs(86_400));
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let modified = match meta.modified() {
            Ok(t) => t,
            Err(_) => continue,
        };
        let age = match now.duration_since(modified) {
            Ok(d) => d,
            Err(_) => continue,
        };
        if age > keep_old {
            // Best-effort delete; an archived key past expiry is no longer
            // accepted by the controller anyway.
            let _ = fs::remove_file(&path);
        }
    }
}

fn humanize(d: Duration) -> String {
    let secs = d.as_secs();
    if secs.is_multiple_of(86_400) {
        format!("{}d", secs / 86_400)
    } else if secs.is_multiple_of(3600) {
        format!("{}h", secs / 3600)
    } else if secs.is_multiple_of(60) {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    /// The daemon may read `node.key` at any time, so no moment of a swap is
    /// without it.
    #[cfg(unix)]
    #[test]
    fn node_key_is_there_at_every_moment_of_a_swap() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("node.key");
        grpc::atomic_write_secret(&key_path, &[7u8; 32]).unwrap();

        let done = AtomicBool::new(false);
        let (swaps, missing) = std::thread::scope(|threads| {
            let watcher = threads.spawn(|| {
                let mut missing = 0;
                while !done.load(Ordering::Relaxed) {
                    if !key_path.exists() {
                        missing += 1;
                    }
                }
                missing
            });
            let swaps: Result<Vec<_>> = (0..100)
                .map(|_| swap_keys_on_disk(dir.path(), &grpc::generate_signing_key()))
                .collect();
            done.store(true, Ordering::Relaxed);
            (swaps, watcher.join().unwrap())
        });
        swaps.unwrap();
        assert_eq!(missing, 0);
    }

    #[tokio::test]
    async fn a_remote_revoke_runs_the_host_revoke_tool_never_the_rest_route() {
        fn revoked(_: &str, args: &Value) -> Value {
            json!({"revoked": args["node_id"]})
        }
        let (seen, session) = super::super::seal_fake::session(revoked).await;
        revoke_remote(&session, "n-1").await.unwrap();
        let seen = seen.lock().unwrap();
        assert!(
            seen.rest.is_empty(),
            "a REST route was called: {:?}",
            seen.rest
        );
        assert_eq!(seen.calls[0]["name"], "aegis.edge.host.revoke");
        assert_eq!(seen.calls[0]["arguments"], json!({"node_id": "n-1"}));
    }
}

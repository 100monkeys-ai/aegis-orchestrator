// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! One apply at a time on a host (ADR-157 E3).
//!
//! A host is reached in two ways: through its own edge daemon, and through a
//! hub that runs `aegis edge host-apply` on it over SSH. Two states, or two
//! members of the cluster, can so apply to one host at the same time. The
//! host itself keeps them apart, with a lock on a file that every apply takes
//! before it reads or changes anything. The kernel holds the lock for the
//! process that applies, so it lasts exactly as long as the host works on the
//! apply, whatever became of the member that asked, and it ends with the
//! process. What the file says only names the apply that holds it.

use std::fs::{DirBuilder, File, OpenOptions, TryLockError};
use std::io::{Read, Seek, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::time::Instant;

use super::edge_host;

/// How long an apply waits for the one before it. The daemon takes one
/// command after the other, so it answers nothing else meanwhile; and the
/// orchestrator gives a host 600 seconds for its whole apply.
const WAIT: Duration = Duration::from_secs(60);
/// How often a waiting apply tries again.
const TRY_AGAIN: Duration = Duration::from_millis(250);
/// The most of the file that is read to name the apply that holds it.
const NAME_LIMIT: u64 = 1024;

/// The lock, held until this is dropped or its process ends.
#[derive(Debug)]
pub struct Held(#[allow(dead_code)] File);

/// Why an apply did not get the lock.
#[derive(Debug)]
pub enum NotHeld {
    /// Another apply has it: its name, as far as it is one.
    Busy(Value),
    /// Nobody can tell whether another apply runs.
    Unknown(std::io::Error),
}

/// Apply `state` or, with `check`, plan it. An apply waits until the host
/// works on no other one, and changes nothing if that takes too long.
pub async fn apply(state: &Value, check: bool) -> Value {
    apply_at(&lock_path(), WAIT, state, check).await
}

/// [`apply`] with the lock at `lock`, waiting at most `wait`.
pub async fn apply_at(lock: &Path, wait: Duration, state: &Value, check: bool) -> Value {
    if check {
        return edge_host::apply(state, true).await;
    }
    match take(lock, &state["apply"], wait).await {
        Ok(_held) => edge_host::apply(state, false).await,
        Err(NotHeld::Busy(name)) => {
            let mut report = refused(format!(
                "this host is still working on {}; waited {} s for it, nothing was changed",
                in_words(&name),
                wait.as_secs()
            ));
            report["busy"] = name;
            report
        }
        Err(NotHeld::Unknown(e)) => refused(format!(
            "cannot tell whether this host is working on another apply ({}: {e}); nothing was \
             changed",
            lock.display()
        )),
    }
}

/// Take the lock at `path` for the apply `name`, waiting at most `wait`.
pub async fn take(path: &Path, name: &Value, wait: Duration) -> Result<Held, NotHeld> {
    let mut file = open(path).map_err(NotHeld::Unknown)?;
    let until = Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => break,
            Err(TryLockError::Error(e)) => return Err(NotHeld::Unknown(e)),
            Err(TryLockError::WouldBlock) if Instant::now() >= until => {
                return Err(NotHeld::Busy(holder(&mut file)));
            }
            Err(TryLockError::WouldBlock) => tokio::time::sleep(TRY_AGAIN.min(wait)).await,
        }
    }
    // The name is for people: an apply goes on when it cannot be written.
    let written = file
        .set_len(0)
        .and_then(|()| file.rewind())
        .and_then(|()| file.write_all(name.to_string().as_bytes()));
    if let Err(e) = written {
        tracing::warn!(error = %e, "edge: the apply's name could not be written beside its lock");
    }
    Ok(Held(file))
}

/// Root's lock is the host's. A daemon of another user changes only what is
/// that user's, and has a lock of its own.
fn lock_path() -> PathBuf {
    // SAFETY: `geteuid()` has no preconditions and cannot fail.
    match unsafe { libc::geteuid() } {
        0 => Path::new(edge_host::HOST_STATE_DIR).join("apply.lock"),
        uid => std::env::temp_dir().join(format!("aegis-edge-apply-{uid}.lock")),
    }
}

fn open(path: &Path) -> std::io::Result<File> {
    if let Some(dir) = path.parent() {
        DirBuilder::new().recursive(true).mode(0o755).create(dir)?;
    }
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

/// The apply that holds the lock: only the parts that are what they should be.
fn holder(file: &mut File) -> Value {
    let mut text = String::new();
    let read = file
        .rewind()
        .and_then(|()| file.take(NAME_LIMIT).read_to_string(&mut text));
    let said: Value = match read {
        Ok(_) => serde_json::from_str(&text).unwrap_or(Value::Null),
        Err(_) => Value::Null,
    };
    let mut name = Map::new();
    if let Some(id) = said["id"]
        .as_str()
        .and_then(|s| s.parse::<uuid::Uuid>().ok())
    {
        name.insert("id".into(), json!(id.to_string()));
    }
    let state = said["state"].as_str().filter(|s| {
        (1..=63).contains(&s.len())
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
    });
    if let Some(state) = state {
        name.insert("state".into(), json!(state));
    }
    if let Some(version) = whole(&said["version"]) {
        name.insert("version".into(), json!(version));
    }
    Value::Object(name)
}

/// A whole number, also when the command that carried it made it a decimal.
pub(super) fn whole(number: &Value) -> Option<u64> {
    let decimal = || {
        let n = number.as_f64()?;
        (n.fract() == 0.0 && (0.0..=f64::from(u32::MAX)).contains(&n)).then_some(n as u64)
    };
    number.as_u64().or_else(decimal)
}

fn in_words(name: &Value) -> String {
    let mut words = match name["state"].as_str() {
        Some(state) => format!("another apply, {state}"),
        None => "another apply".to_string(),
    };
    if let Some(version) = name["version"].as_u64() {
        words.push_str(&format!(" version {version}"));
    }
    if let Some(id) = name["id"].as_str() {
        words.push_str(&format!(" ({id})"));
    }
    words
}

/// The failed report of an apply that did not start.
fn refused(message: String) -> Value {
    json!({
        "check": false,
        "changed": 0,
        "failed": 1,
        "resources": [{ "id": "host", "kind": "host", "status": "failed", "diff": message }],
    })
}

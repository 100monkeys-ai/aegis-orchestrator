// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Host state on an edge daemon (ADR-157 D2, D3): `host.facts` and
//! `host.apply`.
//!
//! A state is an ordered list of resources. Each resource reads the host
//! first and acts only when it differs, so applying a state twice changes
//! nothing the second time. In check mode every resource reports what it
//! would do and does nothing. Every resource reports `ok`, `changed` or
//! `failed`, with a short diff and, where core asks for it, what differs
//! (`edge_host_report`).
//!
//! Resource kinds: `file`, `directory`, `package`, `service`, `user`,
//! `group`, `sysctl`, `firewall`, `command`, `pod`, `certificate`. A
//! `service` or a `pod` with `watch: [ids]` is restarted or replaced when any
//! of them changed earlier in the run, and a `command` runs then although its
//! guard holds. A `pod` is in `edge_pod.rs`.
//!
//! A `command` with `read: true` is a question, not a change: an apply runs
//! it and reports what it printed as `output`, with the status `ok`. That it
//! changes nothing is its author's word, which nothing here enforces: so a
//! plan never runs it, and the apply waits for approval like any other.

use std::collections::HashSet;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use tokio::process::Command;

use super::bounded_output::{each_piece, LastLines, Whole};
use super::edge_apply_lock::whole;
use super::edge_host_report;

/// Where the daemon keeps what it needs between applies (pod fingerprints).
pub const HOST_STATE_DIR: &str = "/var/lib/aegis-edge";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    Changed,
    Failed,
}

impl Outcome {
    fn as_str(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::Changed => "changed",
            Outcome::Failed => "failed",
        }
    }
}

/// One difference between what a state asks for and what its host has. A
/// secret, or whatever may hold one, is named and never given in `from` or
/// `to`, nor its length or a hash of it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(super) struct Change {
    /// What differs: `image`, `environment`, `mount`, `port`.
    pub(super) what: &'static str,
    pub(super) name: String,
    /// `added`, `removed` or `changed`.
    pub(super) change: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) to: Option<String>,
}

pub(super) struct Report {
    pub(super) outcome: Outcome,
    pub(super) diff: String,
    /// The program that failed, when `diff` is what it said.
    pub(super) at: Option<FailedAt>,
    /// The differences one by one, for a resource that compares itself.
    pub(super) changes: Vec<Change>,
}

impl Report {
    pub(super) fn with(mut self, changes: Vec<Change>) -> Self {
        self.changes = changes;
        self
    }
}

/// Which step of a resource failed, in words of our own, and its exit code.
/// Told even when what the program said is not.
pub(super) struct FailedAt {
    pub(super) step: &'static str,
    pub(super) code: Option<i32>,
}

pub(super) fn ok(diff: impl Into<String>) -> Report {
    Report {
        outcome: Outcome::Ok,
        diff: diff.into(),
        at: None,
        changes: Vec::new(),
    }
}
pub(super) fn changed(diff: impl Into<String>) -> Report {
    Report {
        outcome: Outcome::Changed,
        diff: diff.into(),
        at: None,
        changes: Vec::new(),
    }
}
pub(super) fn failed(diff: impl Into<String>) -> Report {
    Report {
        outcome: Outcome::Failed,
        diff: diff.into(),
        at: None,
        changes: Vec::new(),
    }
}
pub(super) fn failed_at(step: &'static str, code: Option<i32>, diff: impl Into<String>) -> Report {
    Report {
        at: Some(FailedAt { step, code }),
        ..failed(diff)
    }
}

/// Run a command, answering (success, stdout, stderr), each as [`run_coded`]
/// keeps it.
pub(super) async fn run(argv: &[String]) -> (bool, Result<String, String>, String) {
    let (code, out, err) = run_coded(argv).await;
    (code == Some(0), out, err)
}

/// Run a command, answering (exit code, stdout, stderr); no code when it did
/// not start or a signal ended it. It may print any amount: stdout is all of
/// it, or a sentence that it was too much to read, and stderr its last lines.
pub(super) async fn run_coded(argv: &[String]) -> (Option<i32>, Result<String, String>, String) {
    let Some((prog, rest)) = argv.split_first() else {
        return (None, Ok(String::new()), "empty command".into());
    };
    let started = Command::new(prog)
        .args(rest)
        .env("DEBIAN_FRONTEND", "noninteractive")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    let mut child = match started {
        Ok(child) => child,
        Err(e) => return (None, Ok(String::new()), format!("spawn {prog}: {e}")),
    };
    let (mut out, mut err) = (Whole::default(), LastLines::default());
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let ended = tokio::try_join!(
        child.wait(),
        each_piece(stdout, |piece| out.take(piece)),
        each_piece(stderr, |piece| err.take(piece)),
    );
    match ended {
        Ok((status, (), ())) => (
            status.code(),
            out.finish(prog)
                .map(|out| String::from_utf8_lossy(&out).into_owned()),
            err.finish(),
        ),
        Err(e) => {
            let why = format!("read {prog}: {e}");
            (None, Err(why.clone()), why)
        }
    }
}

fn argv(v: &Value) -> Option<Vec<String>> {
    match v {
        Value::Array(a) => a.iter().map(|x| x.as_str().map(str::to_string)).collect(),
        Value::String(s) => Some(vec!["sh".into(), "-c".into(), s.clone()]),
        _ => None,
    }
}

pub(super) fn s<'a>(r: &'a Value, k: &str) -> Option<&'a str> {
    r.get(k).and_then(Value::as_str)
}

/// The whole number `r` names as `k`, none when it names none. Any other value
/// is an error, never passed over.
fn number(r: &Value, k: &str) -> Result<Option<u32>, String> {
    match r.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => whole(v)
            .and_then(|n| u32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| format!("{k} must be a whole number from 0 to {}", u32::MAX)),
    }
}

pub(super) fn want_present(r: &Value) -> bool {
    s(r, "state").map(|st| st != "absent").unwrap_or(true)
}

pub(super) fn mode_of(r: &Value) -> Result<Option<u32>, String> {
    match r.get("mode") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(m)) => u32::from_str_radix(m.trim_start_matches("0o"), 8)
            .map(Some)
            .map_err(|_| format!("mode {m:?} is not octal")),
        Some(v) => Err(format!("mode {v} must be an octal string")),
    }
}

/// The uid of `user`, none when there is no such user, or why it could not be
/// read.
pub(super) async fn uid_of(user: &str) -> Result<Option<u32>, String> {
    let (okay, out, _) = run(&["id".into(), "-u".into(), user.into()]).await;
    let out = out?;
    Ok(okay.then(|| out.trim().parse().ok()).flatten())
}

/// The gid of `group`, as [`uid_of`] answers.
pub(super) async fn gid_of(group: &str) -> Result<Option<u32>, String> {
    let (okay, out, _) = run(&["getent".into(), "group".into(), group.into()]).await;
    let out = out?;
    if !okay {
        return Ok(None);
    }
    Ok(out.split(':').nth(2).and_then(|g| g.trim().parse().ok()))
}

/// Owner, group and mode of `path` against the resource; the changes
/// needed, applied unless `check`.
async fn ensure_attrs(path: &Path, r: &Value, check: bool) -> Result<Vec<String>, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("stat {}: {e}", path.display()))?;
    let mut diffs = Vec::new();
    if let Some(mode) = mode_of(r)? {
        let have = meta.permissions().mode() & 0o7777;
        if have != mode {
            diffs.push(format!("mode {have:o} -> {mode:o}"));
            if !check {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
                    .map_err(|e| format!("chmod: {e}"))?;
            }
        }
    }
    let uid = match s(r, "owner") {
        Some(o) => Some(uid_of(o).await?.ok_or_else(|| format!("no user {o}"))?),
        None => None,
    };
    let gid = match s(r, "group") {
        Some(g) => Some(gid_of(g).await?.ok_or_else(|| format!("no group {g}"))?),
        None => None,
    };
    if uid.is_some_and(|u| u != meta.uid()) || gid.is_some_and(|g| g != meta.gid()) {
        diffs.push(format!(
            "owner {}:{} -> {}:{}",
            meta.uid(),
            meta.gid(),
            uid.unwrap_or(meta.uid()),
            gid.unwrap_or(meta.gid())
        ));
        if !check {
            std::os::unix::fs::chown(path, uid, gid).map_err(|e| format!("chown: {e}"))?;
        }
    }
    Ok(diffs)
}

/// Put `content` at `path` with the owner, group and mode the resource
/// names, all set before the file is there. What it does not name stays as
/// the file it replaces had it.
async fn place_file(path: &Path, content: &str, r: &Value) -> Result<(), String> {
    let mode = mode_of(r)?;
    let before = std::fs::metadata(path).ok();
    // With no mode named and nothing to replace, a new file's usual mode.
    let made_with = if mode.is_none() && before.is_none() {
        0o666
    } else {
        0o600
    };
    let tmp = write_beside(path, content, made_with)?;
    let placed = async {
        if let Some(before) = &before {
            std::os::unix::fs::chown(&tmp, Some(before.uid()), Some(before.gid()))
                .map_err(|e| format!("chown: {e}"))?;
        }
        let owned = json!({ "owner": r.get("owner"), "group": r.get("group") });
        ensure_attrs(&tmp, &owned, false).await?;
        if let Some(mode) = mode.or(before.map(|b| b.permissions().mode() & 0o7777)) {
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))
                .map_err(|e| format!("chmod: {e}"))?;
        }
        std::fs::rename(&tmp, path).map_err(|e| format!("rename {}: {e}", path.display()))
    }
    .await;
    if placed.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    placed
}

/// What is at `path`, beside `content`: nothing, or a file's size and whether
/// it holds exactly `content`. Only a regular file is opened, and it is read
/// only when it has the size of `content`, so a check reads no more than the
/// state itself carries. `/dev`, `/proc` and `/sys` hold no file of a state,
/// whatever link leads there.
fn compare(path: &Path, content: &[u8]) -> Result<Option<(u64, bool)>, String> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let unread = |e: std::io::Error| format!("read {}: {e}", path.display());
    let refused = || format!("{} is not a regular file", path.display());
    let real = match std::fs::canonicalize(path) {
        Ok(real) => real,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(unread(e)),
    };
    // Looked at before it is opened: opening some devices already acts.
    if ["/dev", "/proc", "/sys"]
        .iter()
        .any(|d| real.starts_with(d))
        || !std::fs::metadata(&real).map_err(unread)?.is_file()
    {
        return Err(refused());
    }
    let opened = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(&real)
        .map_err(unread)?;
    let meta = opened.metadata().map_err(unread)?;
    if !meta.is_file() {
        return Err(refused());
    }
    let size = content.len() as u64;
    if meta.len() != size {
        return Ok(Some((meta.len(), false)));
    }
    let mut have = Vec::with_capacity(content.len());
    opened
        .take(size + 1)
        .read_to_end(&mut have)
        .map_err(unread)?;
    Ok(Some((size, have == content)))
}

async fn file(r: &Value, check: bool) -> Report {
    let Some(path) = s(r, "path").map(PathBuf::from) else {
        return failed("file needs path");
    };
    if !want_present(r) {
        if !path.exists() {
            return ok("absent");
        }
        if !check {
            if let Err(e) = std::fs::remove_file(&path) {
                return failed(format!("remove: {e}"));
            }
        }
        return changed("removed");
    }
    let Some(content) = s(r, "content") else {
        return failed("file needs content (or state: absent)");
    };
    let mut diffs = Vec::new();
    let have = match compare(&path, content.as_bytes()) {
        Ok(have) => have,
        Err(e) => return failed(e),
    };
    if !matches!(have, Some((_, true))) {
        diffs.push(match have {
            None => format!("created ({} bytes)", content.len()),
            Some((size, _)) => format!("content {size} -> {} bytes", content.len()),
        });
        if !check {
            if let Err(e) = place_file(&path, content, r).await {
                return failed(e);
            }
        }
    }
    if path.exists() {
        match ensure_attrs(&path, r, check).await {
            Ok(mut d) => diffs.append(&mut d),
            Err(e) => return failed(e),
        }
    }
    if diffs.is_empty() {
        ok("in place")
    } else {
        changed(diffs.join("; "))
    }
}

async fn directory(r: &Value, check: bool) -> Report {
    let Some(path) = s(r, "path").map(PathBuf::from) else {
        return failed("directory needs path");
    };
    let mut diffs = Vec::new();
    if !path.is_dir() {
        diffs.push("created".to_string());
        if !check {
            if let Err(e) = std::fs::create_dir_all(&path) {
                return failed(format!("mkdir: {e}"));
            }
        }
    }
    if path.is_dir() {
        match ensure_attrs(&path, r, check).await {
            Ok(mut d) => diffs.append(&mut d),
            Err(e) => return failed(e),
        }
    }
    if diffs.is_empty() {
        ok("in place")
    } else {
        changed(diffs.join("; "))
    }
}

async fn package(r: &Value, check: bool) -> Report {
    let Some(name) = s(r, "name") else {
        return failed("package needs name");
    };
    let (_, out, _) = run(&[
        "dpkg-query".into(),
        "-W".into(),
        "-f=${Status}".into(),
        name.into(),
    ])
    .await;
    let installed = match out {
        Ok(out) => out.contains("install ok installed"),
        Err(e) => return failed(e),
    };
    let want = want_present(r);
    if installed == want {
        return ok(if want { "installed" } else { "absent" });
    }
    if check {
        return changed(if want {
            "would install"
        } else {
            "would remove"
        });
    }
    let cmd: Vec<String> = if want {
        vec![
            "apt-get".into(),
            "install".into(),
            "-y".into(),
            "--no-install-recommends".into(),
            name.into(),
        ]
    } else {
        vec!["apt-get".into(), "remove".into(), "-y".into(), name.into()]
    };
    let (okay, _, err) = run(&cmd).await;
    if okay {
        changed(if want { "installed" } else { "removed" })
    } else {
        failed(err.lines().last().unwrap_or("apt-get failed").to_string())
    }
}

async fn service(r: &Value, check: bool, restart: bool) -> Report {
    let Some(name) = s(r, "name") else {
        return failed("service needs name");
    };
    let mut diffs = Vec::new();
    if let Some(want) = r.get("enabled").and_then(Value::as_bool) {
        let (on, _, _) = run(&[
            "systemctl".into(),
            "is-enabled".into(),
            "--quiet".into(),
            name.into(),
        ])
        .await;
        if on != want {
            diffs.push(format!("enabled {on} -> {want}"));
            if !check {
                let verb = if want { "enable" } else { "disable" };
                let (okay, _, err) = run(&["systemctl".into(), verb.into(), name.into()]).await;
                if !okay {
                    return failed(err);
                }
            }
        }
    }
    let (active, _, _) = run(&[
        "systemctl".into(),
        "is-active".into(),
        "--quiet".into(),
        name.into(),
    ])
    .await;
    let want_running = r.get("running").and_then(Value::as_bool);
    if let Some(want) = want_running {
        if active != want {
            diffs.push(format!("running {active} -> {want}"));
            if !check {
                let verb = if want { "start" } else { "stop" };
                let (okay, _, err) = run(&["systemctl".into(), verb.into(), name.into()]).await;
                if !okay {
                    return failed(err);
                }
            }
        }
    }
    if restart && active && want_running != Some(false) {
        diffs.push("restarted: a watched resource changed".into());
        if !check {
            // A watched resource may be the unit file itself, or a drop-in:
            // systemd reads it again only after a reload.
            let (okay, _, err) = run(&["systemctl".into(), "daemon-reload".into()]).await;
            if !okay {
                return failed(err);
            }
            let (okay, _, err) = run(&["systemctl".into(), "restart".into(), name.into()]).await;
            if !okay {
                return failed(err);
            }
        }
    }
    if diffs.is_empty() {
        ok("in place")
    } else {
        changed(diffs.join("; "))
    }
}

async fn group(r: &Value, check: bool) -> Report {
    let Some(name) = s(r, "name") else {
        return failed("group needs name");
    };
    let gid = match number(r, "gid") {
        Ok(gid) => gid,
        Err(e) => return failed(e),
    };
    match gid_of(name).await {
        Ok(Some(_)) => return ok("exists"),
        Ok(None) => {}
        Err(e) => return failed(e),
    }
    if check {
        return changed("would create");
    }
    let mut cmd: Vec<String> = vec!["groupadd".into()];
    if let Some(gid) = gid {
        cmd.extend(["--gid".into(), gid.to_string()]);
    }
    cmd.push(name.into());
    let (okay, _, err) = run(&cmd).await;
    if okay {
        changed("created")
    } else {
        failed(err)
    }
}

async fn user(r: &Value, check: bool) -> Report {
    let Some(name) = s(r, "name") else {
        return failed("user needs name");
    };
    let new_uid = match number(r, "uid") {
        Ok(uid) => uid,
        Err(e) => return failed(e),
    };
    let mut diffs = Vec::new();
    let uid = match uid_of(name).await {
        Ok(uid) => uid,
        Err(e) => return failed(e),
    };
    if uid.is_none() {
        diffs.push("created".to_string());
        if !check {
            let mut cmd: Vec<String> = vec!["useradd".into(), "--create-home".into()];
            if let Some(uid) = new_uid {
                cmd.extend(["--uid".into(), uid.to_string()]);
            }
            if let Some(shell) = s(r, "shell") {
                cmd.extend(["--shell".into(), shell.into()]);
            }
            cmd.push(name.into());
            let (okay, _, err) = run(&cmd).await;
            if !okay {
                return failed(err);
            }
        }
    }
    if let Some(groups) = r.get("groups").and_then(Value::as_array) {
        let (_, out, _) = run(&["id".into(), "-nG".into(), name.into()]).await;
        let out = match out {
            Ok(out) => out,
            Err(e) => return failed(e),
        };
        let have: HashSet<&str> = out.split_whitespace().collect();
        for g in groups.iter().filter_map(Value::as_str) {
            if !have.contains(g) {
                diffs.push(format!("joined {g}"));
                if !check {
                    let (okay, _, err) =
                        run(&["usermod".into(), "-aG".into(), g.into(), name.into()]).await;
                    if !okay {
                        return failed(err);
                    }
                }
            }
        }
    }
    if r.get("linger").and_then(Value::as_bool) == Some(true)
        && !Path::new("/var/lib/systemd/linger").join(name).exists()
    {
        diffs.push("linger enabled".into());
        if !check {
            let (okay, _, err) =
                run(&["loginctl".into(), "enable-linger".into(), name.into()]).await;
            if !okay {
                return failed(err);
            }
        }
    }
    if diffs.is_empty() {
        ok("in place")
    } else {
        changed(diffs.join("; "))
    }
}

async fn sysctl(r: &Value, check: bool) -> Report {
    let (Some(key), Some(value)) = (s(r, "key"), r.get("value")) else {
        return failed("sysctl needs key and value");
    };
    let value = match value {
        Value::String(v) => v.clone(),
        other => other.to_string(),
    };
    if !key
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
    {
        return failed(format!("sysctl key {key:?} is not a key"));
    }
    let live = std::fs::read_to_string(Path::new("/proc/sys").join(key.replace('.', "/")))
        .map(|v| v.split_whitespace().collect::<Vec<_>>().join(" "))
        .unwrap_or_default();
    let conf = PathBuf::from(format!("/etc/sysctl.d/90-aegis-{key}.conf"));
    let line = format!("{key} = {value}\n");
    let persisted = std::fs::read_to_string(&conf).ok().as_deref() == Some(line.as_str());
    let mut diffs = Vec::new();
    if live != value {
        diffs.push(format!("{key} {live} -> {value}"));
    }
    if !persisted {
        diffs.push(format!("persisted in {}", conf.display()));
    }
    if diffs.is_empty() {
        return ok("in place");
    }
    if !check {
        if let Err(e) = std::fs::write(&conf, &line) {
            return failed(format!("write {}: {e}", conf.display()));
        }
        let (okay, _, err) = run(&["sysctl".into(), "-w".into(), format!("{key}={value}")]).await;
        if !okay {
            return failed(err);
        }
    }
    changed(diffs.join("; "))
}

async fn firewall(r: &Value, check: bool) -> Report {
    let Some(rule) = s(r, "rule") else {
        return failed("firewall needs rule, e.g. \"allow 443/tcp\"");
    };
    let (_, added, _) = run(&["ufw".into(), "show".into(), "added".into()]).await;
    let added = match added {
        Ok(added) => added,
        Err(e) => return failed(e),
    };
    let present = added.lines().any(|l| l.trim() == format!("ufw {rule}"));
    let want = want_present(r);
    if present == want {
        return ok(if want { "present" } else { "absent" });
    }
    if check {
        return changed(if want { "would add" } else { "would delete" });
    }
    let mut cmd: Vec<String> = vec!["ufw".into()];
    if !want {
        cmd.push("delete".into());
    }
    cmd.extend(rule.split_whitespace().map(str::to_string));
    let (okay, _, err) = run(&cmd).await;
    if okay {
        changed(if want { "added" } else { "deleted" })
    } else {
        failed(err)
    }
}

/// The most of a read's output, in bytes, that a report carries.
const READ_MAX: usize = 16 * 1024;
/// How long a read may take.
const READ_TIME: std::time::Duration = std::time::Duration::from_secs(60);

/// Whether `r` is a command marked as a read.
fn is_read(r: &Value) -> bool {
    r.get("read").and_then(Value::as_bool) == Some(true)
}

/// Run a command marked as a read, for at most `limit`: its report, and what
/// it printed.
async fn read(r: &Value, check: bool, limit: std::time::Duration) -> (Report, Option<String>) {
    let Some(cmd) = r.get("run").and_then(argv) else {
        return (failed("command needs run"), None);
    };
    if check {
        let would = format!("would read with {}; a plan runs no read", cmd.join(" "));
        return (ok(would), None);
    }
    let (code, mut out, err) = match tokio::time::timeout(limit, answer_of(&cmd)).await {
        Ok(Ok(said)) => said,
        Ok(Err(why)) => return (failed(why), None),
        Err(_) => {
            let why = format!("it did not end within {} seconds", limit.as_secs());
            return (failed_at("its command, which did not end", None, why), None);
        }
    };
    let cut = out.len() > READ_MAX;
    if !cut && code != Some(0) {
        let why = err.lines().last().unwrap_or("failed");
        return (failed_at("its command", code, why), None);
    }
    if cut {
        // Core masks a secret's whole value; a part of one would be shown. So
        // a cut answer is told only when core says that nothing is private.
        let private = r["report"]["private"].as_array();
        if private.is_none_or(|p| !p.is_empty()) {
            let step = "its answer, which is longer than 16 KiB";
            return (failed_at(step, None, "ask for less"), None);
        }
        out.truncate(READ_MAX);
        if let Some(end) = out.iter().rposition(|b| *b == b'\n') {
            out.truncate(end + 1);
        }
    }
    let mut said = String::from_utf8_lossy(&out).replace('\0', " ");
    if cut {
        if !said.ends_with('\n') {
            said.push('\n');
        }
        said.push_str("(cut)");
    }
    (ok("read"), Some(said))
}

/// Run `argv` and answer (exit code, stdout, stderr): of stdout one byte more
/// than a report carries, after which it is closed, and of stderr the end.
async fn answer_of(argv: &[String]) -> Result<(Option<i32>, Vec<u8>, String), String> {
    use tokio::io::AsyncReadExt;
    let Some((prog, rest)) = argv.split_first() else {
        return Err("empty command".into());
    };
    let mut child = Command::new(prog)
        .args(rest)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("spawn {prog}: {e}"))?;
    let (Some(stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return Err(format!("{prog} has no output to read"));
    };
    let answer = async move {
        let mut out = Vec::new();
        let mut stdout = stdout.take(READ_MAX as u64 + 1);
        let read = stdout.read_to_end(&mut out).await;
        read.map(|_| out)
    };
    let words = async move {
        let (mut kept, mut chunk) = (Vec::new(), [0u8; 4096]);
        while let Ok(n @ 1..) = stderr.read(&mut chunk).await {
            kept.extend_from_slice(&chunk[..n]);
            if kept.len() > 2 * READ_MAX {
                kept.drain(..kept.len() - READ_MAX);
            }
        }
        String::from_utf8_lossy(&kept).into_owned()
    };
    let (out, err) = tokio::join!(answer, words);
    let out = out.map_err(|e| format!("read what {prog} printed: {e}"))?;
    let status = child
        .wait()
        .await
        .map_err(|e| format!("wait for {prog}: {e}"))?;
    Ok((status.code(), out, err))
}

async fn command(r: &Value, check: bool, again: bool) -> Report {
    let Some(cmd) = r.get("run").and_then(argv) else {
        return failed("command needs run");
    };
    // A watched resource changed: what the guard saw before it may be gone.
    if !again {
        if let Some(path) = s(r, "creates") {
            if Path::new(path).exists() {
                return ok(format!("{path} exists"));
            }
        }
        if let Some(guard) = r.get("unless").and_then(argv) {
            if run(&guard).await.0 {
                return ok("unless guard held");
            }
        }
        if let Some(guard) = r.get("onlyif").and_then(argv) {
            if !run(&guard).await.0 {
                return ok("onlyif guard did not hold");
            }
        }
    }
    if r.get("creates").is_none() && r.get("unless").is_none() && r.get("onlyif").is_none() {
        return failed("command needs creates, unless or onlyif, so it is idempotent");
    }
    if check {
        return changed(format!("would run {}", cmd.join(" ")));
    }
    let (code, _, err) = run_coded(&cmd).await;
    if code == Some(0) {
        changed("ran")
    } else {
        failed_at("its command", code, err.lines().last().unwrap_or("failed"))
    }
}

/// How long before its end a leaf is issued again, unless the resource
/// names `renew_before_hours`: a third of the 720h the PKI roles issue for.
const RENEW_BEFORE_HOURS: u64 = 240;

/// `<mount>/issue/<role>`: one PKI role's issue endpoint and nothing else,
/// each segment letters, digits, `-`, `_` and `.`.
fn pki_issue_path_ok(pki: &str) -> bool {
    let segment_ok = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    let parts: Vec<&str> = pki.split('/').collect();
    parts.len() == 3 && parts[1] == "issue" && segment_ok(parts[0]) && segment_ok(parts[2])
}

fn strings(r: &Value, k: &str) -> Vec<String> {
    r.get(k)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// `openssl ARGS`: (success, stdout). It reads files and prints public
/// values only. An output too long to read is no success.
async fn openssl(args: &[&str]) -> (bool, String) {
    let argv: Vec<String> = std::iter::once("openssl")
        .chain(args.iter().copied())
        .map(str::to_string)
        .collect();
    let (okay, out, _) = run(&argv).await;
    (okay && out.is_ok(), out.unwrap_or_default())
}

/// The pair at `cert` and `key` is current: the key is the certificate's,
/// the certificate names `cn`, every alt name and every IP, and it is good
/// for more than `renew_hours`.
async fn leaf_current(
    cert: &Path,
    key: &Path,
    cn: &str,
    names: &[String],
    ips: &[String],
    renew_hours: u64,
) -> bool {
    if !cert.is_file() || !key.is_file() {
        return false;
    }
    let (c, k) = (cert.display().to_string(), key.display().to_string());
    let secs = (renew_hours * 3600).to_string();
    if !openssl(&["x509", "-in", &c, "-noout", "-checkend", &secs])
        .await
        .0
    {
        return false;
    }
    for name in std::iter::once(cn).chain(names.iter().map(String::as_str)) {
        let (_, out) = openssl(&["x509", "-in", &c, "-noout", "-checkhost", name]).await;
        if !out.contains("does match") {
            return false;
        }
    }
    for ip in ips {
        let (_, out) = openssl(&["x509", "-in", &c, "-noout", "-checkip", ip]).await;
        if !out.contains("does match") {
            return false;
        }
    }
    let (a, from_cert) = openssl(&["x509", "-in", &c, "-noout", "-pubkey"]).await;
    let (b, from_key) = openssl(&["pkey", "-in", &k, "-pubout"]).await;
    a && b && !from_cert.trim().is_empty() && from_cert.trim() == from_key.trim()
}

/// Write `content` to a new file beside `path`, made with `mode` before any
/// byte is in it, and answer where it is. A file or a link left at that name
/// is removed, never written through.
fn write_beside(path: &Path, content: &str, mode: u32) -> Result<PathBuf, String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    }
    let tmp = PathBuf::from(format!("{}.aegis-edge-tmp", path.display()));
    let _ = std::fs::remove_file(&tmp);
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&tmp)
        .and_then(|mut f| f.write_all(content.as_bytes()).and_then(|_| f.sync_all()));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("write {}: {e}", path.display()));
    }
    Ok(tmp)
}

/// Write `content` to `path`: a new file made 0600 before any byte is in
/// it, given to `uid` and `gid`, then renamed into place.
pub(super) fn write_private(
    path: &Path,
    content: &str,
    uid: Option<u32>,
    gid: Option<u32>,
) -> Result<(), String> {
    let tmp = write_beside(path, content, 0o600)?;
    if uid.is_some() || gid.is_some() {
        if let Err(e) = std::os::unix::fs::chown(&tmp, uid, gid) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("chown {}: {e}", path.display()));
        }
    }
    std::fs::rename(&tmp, path).map_err(|e| format!("rename {}: {e}", path.display()))
}

/// The host uid that `container_uid` is inside a rootless container run by
/// `user` (whose own uid is `user_uid`), read from `/etc/subuid`'s text:
/// container uid 0 is the user itself, and container uid n (n >= 1) is the
/// (n-1)th id of the user's first subordinate range, which a line names by
/// the user's name or uid. None when no range holds it.
fn subuid_host_uid(subuid: &str, user: &str, user_uid: u32, container_uid: u32) -> Option<u32> {
    if container_uid == 0 {
        return Some(user_uid);
    }
    let uid_text = user_uid.to_string();
    subuid.lines().find_map(|line| {
        let mut f = line.trim().split(':');
        let (name, start, count) = (f.next()?, f.next()?, f.next()?);
        if name != user && name != uid_text {
            return None;
        }
        let (start, count) = (start.parse::<u32>().ok()?, count.parse::<u32>().ok()?);
        if container_uid <= count {
            start.checked_add(container_uid - 1)
        } else {
            None
        }
    })
}

/// The host uid and gid a certificate's files belong to: `owner`, or with
/// `container_uid` the host uid that id is in `owner`'s rootless containers
/// (zaru ITEM-1549 v6), so a key stays 0600 and the pod's own user reads it.
async fn private_ids(r: &Value) -> Result<(Option<u32>, Option<u32>), String> {
    let owner = s(r, "owner");
    let owner_uid = match owner {
        Some(o) => Some(uid_of(o).await?.ok_or_else(|| format!("no user {o}"))?),
        None => None,
    };
    let uid = match (number(r, "container_uid")?, owner, owner_uid) {
        (None, _, uid) => uid,
        (Some(cuid), Some(o), Some(owner_uid)) => {
            let subuid = std::fs::read_to_string("/etc/subuid")
                .map_err(|e| format!("read /etc/subuid: {e}"))?;
            Some(subuid_host_uid(&subuid, o, owner_uid, cuid).ok_or_else(|| {
                format!("no subordinate uid of {o} in /etc/subuid holds container uid {cuid}")
            })?)
        }
        _ => {
            return Err(
                "container_uid needs owner, the user whose rootless containers it is in".into(),
            )
        }
    };
    let gid = match s(r, "group") {
        Some(g) => Some(gid_of(g).await?.ok_or_else(|| format!("no group {g}"))?),
        None => None,
    };
    Ok((uid, gid))
}

/// `path` is 0600 and belongs to `uid` and `gid` where they are given; the
/// changes needed, made unless `check`.
fn ensure_private_attrs(
    path: &Path,
    uid: Option<u32>,
    gid: Option<u32>,
    check: bool,
) -> Result<Vec<String>, String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("stat {}: {e}", path.display()))?;
    let mut diffs = Vec::new();
    let mode = meta.permissions().mode() & 0o7777;
    if mode != 0o600 {
        diffs.push(format!("{}: mode {mode:o} -> 600", path.display()));
        if !check {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                .map_err(|e| format!("chmod: {e}"))?;
        }
    }
    if uid.is_some_and(|u| u != meta.uid()) || gid.is_some_and(|g| g != meta.gid()) {
        diffs.push(format!(
            "{}: owner {}:{} -> {}:{}",
            path.display(),
            meta.uid(),
            meta.gid(),
            uid.unwrap_or(meta.uid()),
            gid.unwrap_or(meta.gid())
        ));
        if !check {
            std::os::unix::fs::chown(path, uid, gid).map_err(|e| format!("chown: {e}"))?;
        }
    }
    Ok(diffs)
}

/// What OpenBao's PKI engine answered for one leaf.
struct Issued {
    certificate: String,
    private_key: String,
    issuing_ca: String,
    serial: String,
    expiration: i64,
}

/// One leaf from `pki` (`<mount>/issue/<role>`) at `openbao`, asked for
/// with the resource's own AppRole. An error names what failed and carries
/// no credential, token, certificate or key.
async fn pki_issue(
    openbao: &str,
    pki: &str,
    role_id: &str,
    secret_id: &str,
    cn: &str,
    names: &[String],
    ips: &[String],
) -> Result<Issued, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| format!("http client: {e}"))?;
    let base = openbao.trim_end_matches('/');
    let login = client
        .post(format!("{base}/v1/auth/approle/login"))
        .json(&json!({ "role_id": role_id, "secret_id": secret_id }))
        .send()
        .await
        .map_err(|e| {
            format!(
                "OpenBao at {base}: {}; nothing was written",
                e.without_url()
            )
        })?;
    let status = login.status();
    if !status.is_success() {
        return Err(format!(
            "OpenBao at {base} refused the AppRole login ({status}); nothing was written"
        ));
    }
    let body: Value = login.json().await.unwrap_or(Value::Null);
    let Some(token) = body.pointer("/auth/client_token").and_then(Value::as_str) else {
        return Err(format!(
            "OpenBao at {base} answered the login with no token; nothing was written"
        ));
    };
    let answer = client
        .post(format!("{base}/v1/{pki}"))
        .header("X-Vault-Token", token)
        .json(&json!({
            "common_name": cn,
            "alt_names": names.join(","),
            "ip_sans": ips.join(","),
            "format": "pem",
            "private_key_format": "pem",
        }))
        .send()
        .await
        .map_err(|e| {
            format!(
                "OpenBao at {base}: {}; nothing was written",
                e.without_url()
            )
        })?;
    let status = answer.status();
    let body: Value = answer.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        let why = body
            .get("errors")
            .and_then(Value::as_array)
            .map(|e| {
                e.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("; ")
            })
            .unwrap_or_default();
        return Err(format!(
            "OpenBao refused to issue {cn} from {pki} ({status}): {why}; nothing was written"
        ));
    }
    let field = |k: &str| {
        body.pointer(&format!("/data/{k}"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| format!("OpenBao's answer from {pki} has no {k}; nothing was written"))
    };
    Ok(Issued {
        certificate: field("certificate")?,
        private_key: field("private_key")?,
        issuing_ca: field("issuing_ca")?,
        serial: field("serial_number")?,
        expiration: body
            .pointer("/data/expiration")
            .and_then(Value::as_i64)
            .unwrap_or(0),
    })
}

/// A leaf certificate from OpenBao's PKI engine (zaru ITEM-1549 v3; ADR-157
/// Update of 2026-12-22). The pair at `cert_path` and `key_path` is kept
/// while it is current (`leaf_current`). Otherwise the edge logs in with the
/// resource's AppRole (`role_id`, `secret_id`: declared secrets, able to
/// issue from this one role and nothing else), asks `pki`, and writes the
/// key, the certificate and, with `ca_path`, the issuing CA, each 0600 for
/// `owner` and `group`, or with `container_uid` for the host uid that id is
/// in `owner`'s rootless containers (`private_ids`). No certificate, key, credential or token is in the
/// report, and nothing is logged.
async fn certificate(r: &Value, check: bool) -> Report {
    let (
        Some(pki),
        Some(openbao),
        Some(role_id),
        Some(secret_id),
        Some(cn),
        Some(cert_path),
        Some(key_path),
    ) = (
        s(r, "pki"),
        s(r, "openbao"),
        s(r, "role_id"),
        s(r, "secret_id"),
        s(r, "common_name"),
        s(r, "cert_path"),
        s(r, "key_path"),
    )
    else {
        return failed(
            "certificate needs pki, openbao, role_id, secret_id, common_name, cert_path and key_path",
        );
    };
    if !pki_issue_path_ok(pki) {
        return failed(format!("pki {pki:?} must be <mount>/issue/<role>"));
    }
    let names = strings(r, "alt_names");
    let ips = strings(r, "ip_sans");
    let renew_hours = match number(r, "renew_before_hours") {
        Ok(hours) => hours.map_or(RENEW_BEFORE_HOURS, u64::from),
        Err(e) => return failed(e),
    };
    let (cert_path, key_path) = (PathBuf::from(cert_path), PathBuf::from(key_path));
    let ca_path = s(r, "ca_path").map(PathBuf::from);
    let (uid, gid) = match private_ids(r).await {
        Ok(ids) => ids,
        Err(e) => return failed(e),
    };

    if leaf_current(&cert_path, &key_path, cn, &names, &ips, renew_hours).await
        && ca_path.as_ref().is_none_or(|p| p.is_file())
    {
        let mut diffs = Vec::new();
        for p in [Some(&cert_path), Some(&key_path), ca_path.as_ref()]
            .into_iter()
            .flatten()
        {
            match ensure_private_attrs(p, uid, gid, check) {
                Ok(mut d) => diffs.append(&mut d),
                Err(e) => return failed(e),
            }
        }
        if !check {
            super::edge_facts::remember_certificate(&cert_path);
        }
        return if diffs.is_empty() {
            ok("certificate current")
        } else {
            changed(diffs.join("; "))
        };
    }
    if check {
        return changed(format!("would issue {cn} from {pki}"));
    }
    let issued = match pki_issue(openbao, pki, role_id, secret_id, cn, &names, &ips).await {
        Ok(issued) => issued,
        Err(e) => return failed_at("issuing the certificate", None, e),
    };
    for (path, content) in [
        (Some(&key_path), &issued.private_key),
        (Some(&cert_path), &issued.certificate),
        (ca_path.as_ref(), &issued.issuing_ca),
    ] {
        let Some(path) = path else { continue };
        if let Err(e) = write_private(path, content, uid, gid) {
            return failed(e);
        }
    }
    super::edge_facts::remember_certificate(&cert_path);
    changed(format!(
        "issued {cn} from {pki}: serial {}, expires at {} (unix)",
        issued.serial, issued.expiration
    ))
}

/// A resource's `watch` names a resource that changed earlier in this run.
fn watched(r: &Value, changed_ids: &HashSet<String>) -> bool {
    r.get("watch").and_then(Value::as_array).is_some_and(|w| {
        w.iter()
            .filter_map(Value::as_str)
            .any(|x| changed_ids.contains(x))
    })
}

/// The folder of the pods' texts is the daemon's own and at most 0711, so a
/// pod's user reaches its text and nobody lists the others; every file in it
/// is 0600, and `text` belongs to `uid`. A folder a state closed further, to
/// one group, is kept so. The changes needed, made unless `check`.
pub(super) fn keep_pods_private(
    dir: &Path,
    text: &Path,
    uid: u32,
    check: bool,
) -> Result<Vec<String>, String> {
    let shown = |e: std::io::Error| format!("{}: {e}", dir.display());
    let mut diffs = Vec::new();
    if !dir.exists() {
        if check {
            return Ok(diffs);
        }
        std::fs::create_dir_all(dir).map_err(shown)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o711)).map_err(shown)?;
    }
    let meta = std::fs::symlink_metadata(dir).map_err(shown)?;
    if !meta.is_dir() {
        return Err(format!("{} is not a directory", dir.display()));
    }
    let daemon = std::fs::metadata("/proc/self")
        .map_err(|e| format!("/proc/self: {e}"))?
        .uid();
    if meta.uid() != daemon {
        diffs.push(format!(
            "{}: owner {} -> {daemon}",
            dir.display(),
            meta.uid()
        ));
        if !check {
            std::os::unix::fs::chown(dir, Some(daemon), None).map_err(shown)?;
        }
    }
    let mode = meta.permissions().mode() & 0o7777;
    let mut want = (mode & 0o711) | 0o700;
    if want & 0o011 == 0 {
        want = 0o711;
    }
    if mode != want {
        diffs.push(format!("{}: mode {mode:o} -> {want:o}", dir.display()));
        if !check {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(want)).map_err(shown)?;
        }
    }
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(shown)? {
        let entry = entry.map_err(shown)?;
        if entry.file_type().map_err(shown)?.is_file() {
            files.push(entry.path());
        }
    }
    files.sort();
    for path in files {
        let owner = (path == text).then_some(uid);
        diffs.append(&mut ensure_private_attrs(&path, owner, None, check)?);
    }
    Ok(diffs)
}

/// What podman said of a pod's text, without the values in it: those of its
/// environment and of its secrets. Of a text that cannot be read, nothing
/// podman said is passed on.
pub(super) fn without_pod_values(said: &str, spec: &str) -> String {
    use serde::Deserialize;
    fn values(v: &serde_yaml::Value, inside: bool, found: &mut Vec<String>) {
        match v {
            serde_yaml::Value::String(text) if inside => found.extend(
                text.lines()
                    .map(str::trim)
                    .filter(|line| line.len() >= 4)
                    .map(str::to_string),
            ),
            serde_yaml::Value::Number(number) if inside => found.push(number.to_string()),
            serde_yaml::Value::Sequence(items) => {
                items.iter().for_each(|item| values(item, inside, found));
            }
            serde_yaml::Value::Mapping(entries) => {
                for (key, item) in entries {
                    let holds = matches!(key.as_str(), Some("value" | "data" | "stringData"));
                    values(item, inside || holds, found);
                }
            }
            _ => {}
        }
    }
    let mut found = Vec::new();
    for document in serde_yaml::Deserializer::from_str(spec) {
        match serde_yaml::Value::deserialize(document) {
            Ok(document) => values(&document, false, &mut found),
            Err(_) => return "kube play failed: the pod's text is not valid YAML".to_string(),
        }
    }
    // The longest first, so no value is cut by a shorter one inside it.
    found.sort_by_key(|value| std::cmp::Reverse(value.len()));
    found.iter().fold(said.to_string(), |said, value| {
        said.replace(value, "[value]")
    })
}

/// The most bytes that what an apply tells of its resources may have: a hub
/// reads 4 MiB of its spoke's report or none of it, and a message to core
/// holds no more.
const TOLD_MOST: usize = 3 * 1024 * 1024;
/// What a resource is told by when its texts are left out.
const NOT_TOLD: &str = "what it said is left out: the report of this run was too long";

/// Leave the texts of the longest resources out of `told` until it has `most`
/// bytes: each keeps its id and its status. A text goes whole, because whoever
/// hides a value in it would not know a part of it. How many were left out.
fn leave_texts_out(told: &mut [Value], most: usize) -> usize {
    let size = |resource: &Value| resource.to_string().len();
    let mut longest: Vec<(usize, usize)> = told.iter().map(size).zip(0..).collect();
    longest.sort_by_key(|sized| std::cmp::Reverse(*sized));
    let mut all: usize = longest.iter().map(|(bytes, _)| bytes + 1).sum();
    let mut left_out = 0;
    for (bytes, i) in longest {
        if all <= most {
            break;
        }
        if let Some(fields) = told[i].as_object_mut() {
            for texts in ["changes", "equal", "output"] {
                fields.remove(texts);
            }
            fields.insert("diff".to_string(), json!(NOT_TOLD));
        }
        all = all - bytes + size(&told[i]);
        left_out += 1;
    }
    left_out
}

/// Apply a state: `{"resources": [ {"id", "kind", ...} ]}`. Resources run in
/// order; a resource with `watch: [ids]` acts again when any of them changed.
/// The first failure stops the run unless `continue_on_failure` is set. A
/// report that would be too long leaves texts out and says so in
/// `texts_left_out`.
pub async fn apply(state: &Value, check: bool) -> Value {
    let mut resources = state
        .get("resources")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    // A state may name this host's facts, ((facts.interfaces.wg0|127.0.0.1)):
    // rendered here, where the facts are, before anything is applied. A
    // fact the host lacks, with no default, refuses the whole state.
    if resources.iter().any(names_a_fact) {
        let rendered = match facts().await {
            Ok(known) => render_facts(&Value::Array(resources), &known),
            Err(why) => Err(format!("{why}; nothing was applied")),
        };
        match rendered {
            Ok(Value::Array(rendered)) => resources = rendered,
            Ok(_) => unreachable!("an array renders to an array"),
            Err(missing) => {
                return json!({
                    "changed": 0,
                    "failed": 1,
                    "resources": [{ "id": "facts", "status": "failed", "diff": missing }],
                })
            }
        }
    }
    let keep_going = state
        .get("continue_on_failure")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let detailed = state
        .get("detailed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut changed_ids: HashSet<String> = HashSet::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    let (mut n_changed, mut n_failed) = (0, 0);
    for (i, r) in resources.iter().enumerate() {
        let id = s(r, "id")
            .map(str::to_string)
            .unwrap_or_else(|| format!("#{i}"));
        let kind = s(r, "kind").unwrap_or("");
        let started = std::time::Instant::now();
        let look = edge_host_report::look(r, watched(r, &changed_ids)).await;
        let kept = Path::new(HOST_STATE_DIR);
        let path = s(r, "path").filter(|_| kind == "file").map(Path::new);
        let word = path.and_then(|path| edge_host_report::on_server(kept, path));
        let mut output = None;
        let report = if !seen.insert(id.clone()) {
            failed(format!("duplicate id {id}"))
        } else {
            match kind {
                "file" => file(r, check).await,
                "directory" => directory(r, check).await,
                "package" => package(r, check).await,
                "service" => service(r, check, watched(r, &changed_ids)).await,
                "user" => user(r, check).await,
                "group" => group(r, check).await,
                "sysctl" => sysctl(r, check).await,
                "firewall" => firewall(r, check).await,
                "command" if is_read(r) => {
                    let (report, said) = read(r, check, READ_TIME).await;
                    output = said;
                    report
                }
                "command" => command(r, check, watched(r, &changed_ids)).await,
                "pod" => super::edge_pod::pod(r, check, watched(r, &changed_ids)).await,
                "certificate" => certificate(r, check).await,
                other => failed(format!("unknown kind {other:?}")),
            }
        };
        match report.outcome {
            Outcome::Changed => {
                n_changed += 1;
                changed_ids.insert(id.clone());
            }
            Outcome::Failed => n_failed += 1,
            Outcome::Ok => {}
        }
        let mut told = json!({ "id": id, "kind": kind, "status": report.outcome.as_str(), "diff": report.diff });
        if !report.changes.is_empty() {
            told["changes"] = json!(report.changes);
        }
        let took_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        edge_host_report::tell(&mut told, r, look, report.at, detailed, took_ms);
        if let Some(output) = output {
            told["output"] = Value::String(output);
        }
        if let (Some(word), true) = (word, r.get("report").is_some()) {
            told["on_server"] = json!(word);
        }
        if let (Some(path), false, true) = (path, check, report.outcome != Outcome::Failed) {
            let written = s(r, "content").filter(|_| want_present(r));
            edge_host_report::record(kept, path, written);
        }
        out.push(told);
        if report.outcome == Outcome::Failed && !keep_going {
            break;
        }
    }
    let left_out = leave_texts_out(&mut out, TOLD_MOST);
    let mut report = json!({
        "check": check,
        "changed": n_changed,
        "failed": n_failed,
        "resources": out,
    });
    if left_out > 0 {
        report["texts_left_out"] = json!(left_out);
    }
    report
}

/// What the host is: the facts a state's templates and a workflow's
/// targeting read.
fn names_a_fact(v: &Value) -> bool {
    match v {
        Value::String(s) => s.contains("((facts."),
        Value::Array(a) => a.iter().any(names_a_fact),
        Value::Object(o) => o.values().any(names_a_fact),
        _ => false,
    }
}

/// Replace every `((facts.PATH))` or `((facts.PATH|DEFAULT))` with the fact
/// at PATH (dot-separated keys into `facts`), or DEFAULT where the host has
/// none. Err names every fact the host lacks with no default.
fn render_facts(v: &Value, facts: &Value) -> Result<Value, String> {
    fn lookup(facts: &Value, path: &str) -> Option<String> {
        let mut at = facts;
        for key in path.split('.') {
            at = match at {
                Value::Object(o) => o.get(key)?,
                Value::Array(a) => a.get(key.parse::<usize>().ok()?)?,
                _ => return None,
            };
        }
        match at {
            Value::String(s) if !s.is_empty() => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            Value::Bool(b) => Some(b.to_string()),
            _ => None,
        }
    }
    fn walk(v: &Value, facts: &Value, missing: &mut Vec<String>) -> Value {
        match v {
            Value::String(s) => {
                let mut out = String::with_capacity(s.len());
                let mut rest = s.as_str();
                while let Some(open) = rest.find("((facts.") {
                    let Some(close) = rest[open..].find("))").map(|i| i + open) else {
                        break;
                    };
                    out.push_str(&rest[..open]);
                    let inner = rest[open + 8..close].trim();
                    let (path, default) = match inner.split_once('|') {
                        Some((p, d)) => (p.trim(), Some(d.trim())),
                        None => (inner, None),
                    };
                    match lookup(facts, path).or_else(|| default.map(str::to_string)) {
                        Some(value) => out.push_str(&value),
                        None => {
                            missing.push(format!("facts.{path}"));
                            out.push_str(&rest[open..close + 2]);
                        }
                    }
                    rest = &rest[close + 2..];
                }
                out.push_str(rest);
                Value::String(out)
            }
            Value::Array(a) => Value::Array(a.iter().map(|x| walk(x, facts, missing)).collect()),
            Value::Object(o) => Value::Object(
                o.iter()
                    .map(|(k, x)| (k.clone(), walk(x, facts, missing)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }
    let mut missing = Vec::new();
    let rendered = walk(v, facts, &mut missing);
    if missing.is_empty() {
        Ok(rendered)
    } else {
        missing.dedup();
        Err(format!(
            "this host has no {} and the state gives no default; nothing was applied",
            missing.join(", ")
        ))
    }
}

/// Each interface's first IPv4 address, from `ip -4 -o addr show`.
fn interfaces_from(ip_output: &str) -> serde_json::Map<String, Value> {
    let mut out = serde_json::Map::new();
    for line in ip_output.lines() {
        let mut words = line.split_whitespace();
        let (Some(_), Some(name)) = (words.next(), words.next()) else {
            continue;
        };
        let addr = words
            .skip_while(|w| *w != "inet")
            .nth(1)
            .and_then(|cidr| cidr.split('/').next());
        if let Some(addr) = addr {
            out.entry(name.trim_end_matches(':').to_string())
                .or_insert_with(|| Value::String(addr.to_string()));
        }
    }
    out
}

/// The basics of `host.facts`, or why one of them could not be read.
pub async fn facts() -> Result<Value, String> {
    let os = std::fs::read_to_string("/etc/os-release").unwrap_or_default();
    let field = |k: &str| {
        os.lines()
            .find_map(|l| l.strip_prefix(&format!("{k}=")))
            .map(|v| v.trim_matches('"').to_string())
    };
    let mem_kb = std::fs::read_to_string("/proc/meminfo").ok().and_then(|m| {
        m.lines()
            .find_map(|l| l.strip_prefix("MemTotal:").map(|v| v.trim().to_string()))
    });
    let (_, kernel, _) = run(&["uname".into(), "-r".into()]).await;
    let (_, addrs, _) = run(&["hostname".into(), "-I".into()]).await;
    let (_, ip_out, _) = run(&[
        "ip".into(),
        "-4".into(),
        "-o".into(),
        "addr".into(),
        "show".into(),
    ])
    .await;
    let (kernel, addrs, ip_out) = (kernel?, addrs?, ip_out?);
    Ok(json!({
        "hostname": std::fs::read_to_string("/etc/hostname").unwrap_or_default().trim(),
        "os_id": field("ID"),
        "os_version": field("VERSION_ID"),
        "kernel": kernel.trim(),
        "arch": std::env::consts::ARCH,
        "cpus": std::thread::available_parallelism().map(|n| n.get()).unwrap_or(0),
        "mem_total": mem_kb,
        "addresses": addrs.split_whitespace().collect::<Vec<_>>(),
        "interfaces": interfaces_from(&ip_out),
        "systemd": Path::new("/run/systemd/system").exists(),
        "podman": run(&["podman".into(), "--version".into()]).await.0,
        "ufw": Path::new("/usr/sbin/ufw").exists(),
    }))
}

#[cfg(test)]
mod tests {
    use super::super::edge_pod::pod_in;
    use super::*;

    #[test]
    fn interfaces_are_read_from_ip_addr() {
        let out = "1: lo    inet 127.0.0.1/8 scope host lo\n2: ens3    inet 198.51.100.197/32 metric 100 scope global dynamic ens3\n5: wg0    inet 10.201.0.2/24 scope global wg0\n";
        let i = interfaces_from(out);
        assert_eq!(i["wg0"], "10.201.0.2");
        assert_eq!(i["ens3"], "198.51.100.197");
    }

    #[test]
    fn facts_render_with_defaults_and_refuse_when_missing() {
        let facts = json!({ "hostname": "fleet-node-1", "interfaces": { "wg0": "10.201.0.2" } });
        let state =
            json!([{ "content": "ip=((facts.interfaces.wg0|127.0.0.1)) on ((facts.hostname))" }]);
        assert_eq!(
            render_facts(&state, &facts).unwrap()[0]["content"],
            "ip=10.201.0.2 on fleet-node-1"
        );
        let standalone = json!({ "hostname": "standalone-1", "interfaces": {} });
        assert_eq!(
            render_facts(&state, &standalone).unwrap()[0]["content"],
            "ip=127.0.0.1 on standalone-1"
        );
        let err = render_facts(&json!(["((facts.interfaces.wg9))"]), &facts).unwrap_err();
        assert!(err.contains("facts.interfaces.wg9"), "{err}");
    }

    #[tokio::test]
    async fn check_mode_reports_and_changes_nothing_then_apply_converges() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("etc/app.conf");
        let state = json!({ "resources": [
            { "id": "conf-dir", "kind": "directory", "path": dir.path().join("etc"), "mode": "0750" },
            { "id": "conf", "kind": "file", "path": target, "content": "a = 1\n", "mode": "0640" },
            { "id": "seed", "kind": "command", "run": ["touch", dir.path().join("seeded")], "creates": dir.path().join("seeded") },
        ]});

        let dry = apply(&state, true).await;
        assert_eq!(dry["changed"], 3, "{dry}");
        assert!(!target.exists(), "check mode wrote nothing");
        assert!(!dir.path().join("seeded").exists());

        let first = apply(&state, false).await;
        assert_eq!(first["changed"], 3, "{first}");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "a = 1\n");
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o640
        );

        let second = apply(&state, false).await;
        assert_eq!(
            second["changed"], 0,
            "a second apply changes nothing: {second}"
        );
        assert_eq!(second["failed"], 0);
    }

    /// Reading a pipe waits for a writer, and a device or a kernel file may
    /// never end: each is refused by its kind, through a link too. The check
    /// runs on its own thread, so one that waits fails the test.
    #[test]
    fn a_file_check_reads_regular_files_only() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink("/proc/self/status", &link).unwrap();
        let pipe = dir.path().join("pipe");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.unwrap().success());
        for path in [
            PathBuf::from("/dev/null"),
            PathBuf::from("/proc/self/status"),
            link,
            dir.path().to_path_buf(),
            pipe,
        ] {
            let state = json!({ "resources": [
                { "id": "x", "kind": "file", "path": &path, "content": "" },
            ]});
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let runtime = tokio::runtime::Runtime::new().unwrap();
                let _ = tx.send(runtime.block_on(apply(&state, true)));
            });
            let report = rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap_or_else(|_| panic!("the check of {} waits", path.display()));
            let answer = &report["resources"][0];
            assert_eq!(answer["status"], "failed", "{}: {report}", path.display());
            let diff = answer["diff"].as_str().unwrap();
            assert!(diff.contains("not a regular file"), "{diff}");
        }
    }

    /// A file of another size than the content is told by its size alone: this
    /// one, all hole and no data, is larger than any memory that would hold it.
    #[tokio::test]
    async fn a_file_check_does_not_read_a_file_of_another_size() {
        const SIZE: u64 = 1 << 42;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large");
        std::fs::File::create(&path).unwrap().set_len(SIZE).unwrap();
        let state = json!({ "resources": [
            { "id": "x", "kind": "file", "path": &path, "content": "abc" },
        ]});

        let report = apply(&state, true).await;
        let answer = &report["resources"][0];
        assert_eq!(answer["status"], "changed", "{report}");
        assert_eq!(answer["diff"], format!("content {SIZE} -> 3 bytes"));
        assert_eq!(std::fs::metadata(&path).unwrap().len(), SIZE);
    }

    /// A command marked as a read answers with what it prints, and is no
    /// failure and no change; the run goes on, and a plan does not run it.
    #[tokio::test]
    async fn a_read_answers_with_its_output_and_a_plan_does_not_run_it() {
        let dir = tempfile::tempdir().unwrap();
        let ran = dir.path().join("ran");
        let look = format!(
            "touch {}; echo '3 here, 1 away'; echo why >&2",
            ran.display()
        );
        let state = json!({ "resources": [
            { "id": "look", "kind": "command", "read": true, "run": ["sh", "-c", look] },
            { "id": "after", "kind": "directory", "path": dir.path() },
        ]});

        let planned = apply(&state, true).await;
        assert_eq!(planned["resources"][0]["status"], "ok", "{planned}");
        assert!(planned["resources"][0].get("output").is_none(), "{planned}");
        assert!(!ran.exists(), "a plan ran the read");

        let read = apply(&state, false).await;
        assert_eq!(
            (&read["changed"], &read["failed"]),
            (&json!(0), &json!(0)),
            "{read}"
        );
        assert_eq!(read["resources"][0]["status"], "ok", "{read}");
        assert_eq!(read["resources"][0]["output"], "3 here, 1 away\n");
        assert_eq!(read["resources"][1]["id"], "after", "the run goes on");
    }

    fn a_read(run: &str) -> Value {
        json!({ "id": "look", "kind": "command", "read": true, "run": ["sh", "-c", run] })
    }

    #[tokio::test]
    async fn a_read_that_fails_says_so() {
        let state = json!({ "resources": [a_read("echo half; echo 'no database' >&2; exit 3")] });
        let failed = apply(&state, false).await;
        assert_eq!(failed["failed"], 1, "{failed}");
        assert_eq!(failed["resources"][0]["diff"], "no database");
        assert!(failed["resources"][0].get("output").is_none(), "{failed}");
    }

    /// An answer is cut at the end of a line, one that never ends is not
    /// waited for, and it holds no character that a database refuses.
    #[tokio::test]
    async fn a_read_is_bounded() {
        for endless in ["yes answer | head -c 40000", "yes answer"] {
            let mut look = a_read(endless);
            look["report"] = json!({ "private": [], "secret_lines": [] });
            let long = apply(&json!({ "resources": [look] }), false).await;
            assert_eq!(long["resources"][0]["status"], "ok", "{long}");
            let said = long["resources"][0]["output"].as_str().unwrap();
            assert!(said.len() <= READ_MAX + 10, "{}", said.len());
            assert!(said.ends_with("answer\n(cut)"), "{endless}");
        }
        let odd = json!({ "resources": [a_read("printf 'a\\000b'")] });
        let odd = apply(&odd, false).await;
        assert_eq!(odd["resources"][0]["output"], "a b", "{odd}");

        let limit = std::time::Duration::from_millis(200);
        let (slow, said) = read(&a_read("exec sleep 30"), false, limit).await;
        assert_eq!(slow.outcome, Outcome::Failed);
        assert!(slow.diff.contains("did not end"), "{}", slow.diff);
        assert!(said.is_none());
    }

    /// Core takes a secret's value out of an answer. It cannot take out a
    /// part of one, so an answer that would be cut is not told.
    #[tokio::test]
    async fn an_answer_to_a_command_that_holds_a_secret_is_told_whole_or_not() {
        let marked = |run: &str, private: Value| {
            let mut r = a_read(run);
            r["report"] = json!({ "private": private, "secret_lines": [] });
            json!({ "resources": [r] })
        };
        let whole = apply(&marked("echo 4 rows", json!(["run"])), false).await;
        assert_eq!(whole["resources"][0]["output"], "4 rows\n", "{whole}");
        for unsure in [json!(["run"]), json!("run")] {
            let long = apply(&marked("yes marker-value", unsure), false).await;
            assert_eq!(long["resources"][0]["status"], "failed", "{long}");
            assert!(!long.to_string().contains("marker-value\\n"), "{long}");
        }
        // A core that sends no marks has not said that nothing is private.
        let unmarked = json!({ "resources": [a_read("yes marker-value")] });
        let long = apply(&unmarked, false).await;
        assert_eq!(long["resources"][0]["status"], "failed", "{long}");
        assert_eq!(long["resources"][0]["diff"], "ask for less", "{long}");
        assert!(!long.to_string().contains("marker-value\\n"), "{long}");
    }

    #[tokio::test]
    async fn a_changed_file_is_rewritten_and_absent_removes_it() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x");
        std::fs::write(&p, "old").unwrap();
        let r = apply(
            &json!({ "resources": [{ "id": "x", "kind": "file", "path": p, "content": "new" }] }),
            false,
        )
        .await;
        assert_eq!(r["resources"][0]["status"], "changed");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "new");
        let gone = apply(
            &json!({ "resources": [{ "id": "x", "kind": "file", "path": p, "state": "absent" }] }),
            false,
        )
        .await;
        assert_eq!(gone["resources"][0]["status"], "changed");
        assert!(!p.exists());
    }

    fn mode_at(path: &Path) -> u32 {
        std::fs::symlink_metadata(path)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777
    }

    fn write_with_mode(path: &Path, content: &str, mode: u32) {
        std::fs::write(path, content).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// A replaced file with no `mode` keeps the one it had, and nothing is
    /// written through a link left at a temporary name.
    #[tokio::test]
    async fn a_replaced_file_keeps_its_mode_and_follows_no_leftover_link() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("app.conf");
        let elsewhere = dir.path().join("elsewhere");
        std::fs::write(&elsewhere, "untouched").unwrap();
        write_with_mode(&p, "old", 0o600);
        for leftover in ["app.aegis-edge-tmp", "app.conf.aegis-edge-tmp"] {
            std::os::unix::fs::symlink(&elsewhere, dir.path().join(leftover)).unwrap();
        }
        let state =
            json!({ "resources": [{ "id": "x", "kind": "file", "path": p, "content": "new" }] });
        let r = apply(&state, false).await;
        assert_eq!(r["failed"], 0, "{r}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "new");
        assert_eq!(mode_at(&p), 0o600);
        assert_eq!(std::fs::read_to_string(&elsewhere).unwrap(), "untouched");
    }

    const POD_VALUE: &str = "value-0c4b-never-shown";

    /// A pod that podman refuses, for the user the tests run as.
    async fn refused_pod() -> Value {
        let (_, user, _) = run(&["id".into(), "-un".into()]).await;
        let user = user.unwrap();
        json!({
            "id": "p",
            "kind": "pod",
            "name": "edge-host-test-pod",
            "user": user.trim(),
            "spec": format!("kind: Nothing\nenv:\n- name: A\n  value: {POD_VALUE}\n"),
        })
    }

    /// A pod's text is placed with its final mode and owner, in the daemon's
    /// own folder, and nothing is written through a leftover link.
    #[tokio::test]
    async fn a_pods_text_is_placed_with_its_final_mode() {
        let dir = tempfile::tempdir().unwrap();
        let pods = dir.path().join("pods");
        std::fs::create_dir(&pods).unwrap();
        std::fs::set_permissions(&pods, std::fs::Permissions::from_mode(0o755)).unwrap();
        let text = pods.join("edge-host-test-pod.yaml");
        write_with_mode(&text, "old", 0o644);
        let elsewhere = dir.path().join("elsewhere");
        std::fs::write(&elsewhere, "untouched").unwrap();
        std::os::unix::fs::symlink(
            &elsewhere,
            pods.join("edge-host-test-pod.yaml.aegis-edge-tmp"),
        )
        .unwrap();

        let r = refused_pod().await;
        let report = pod_in(&pods, &r, false, false).await;
        assert!(!report.diff.contains(POD_VALUE), "{}", report.diff);
        assert_eq!(std::fs::read_to_string(&text).unwrap(), r["spec"]);
        assert_eq!(mode_at(&text), 0o600);
        assert_eq!(mode_at(&pods), 0o711);
        assert_eq!(std::fs::read_to_string(&elsewhere).unwrap(), "untouched");
    }

    /// A plan names the modes that differ, shows no text and changes nothing.
    #[tokio::test]
    async fn a_plan_names_a_pods_mode_differences_and_no_text() {
        let dir = tempfile::tempdir().unwrap();
        let pods = dir.path().join("pods");
        std::fs::create_dir(&pods).unwrap();
        std::fs::set_permissions(&pods, std::fs::Permissions::from_mode(0o755)).unwrap();
        let r = refused_pod().await;
        let text = pods.join("edge-host-test-pod.yaml");
        write_with_mode(&text, r["spec"].as_str().unwrap(), 0o644);

        let plan = pod_in(&pods, &r, true, false).await;
        assert!(plan.outcome == Outcome::Changed);
        for want in ["mode 755 -> 711", "mode 644 -> 600", "would start"] {
            assert!(plan.diff.contains(want), "{want}: {}", plan.diff);
        }
        assert!(!plan.diff.contains(POD_VALUE), "{}", plan.diff);
        assert_eq!(mode_at(&text), 0o644);
        assert_eq!(mode_at(&pods), 0o755);
    }

    /// Every file in the pods' folder converges to its mode on each apply,
    /// and the second time finds nothing to do.
    #[tokio::test]
    async fn the_pods_folder_converges_to_its_modes() {
        let dir = tempfile::tempdir().unwrap();
        let pods = dir.path().join("pods");
        std::fs::create_dir(&pods).unwrap();
        for name in ["a.yaml", "a.sha256", "gone.yaml"] {
            write_with_mode(&pods.join(name), "text", 0o644);
        }
        let uid = std::fs::metadata(&pods).unwrap().uid();
        let first = keep_pods_private(&pods, &pods.join("a.yaml"), uid, false).unwrap();
        assert!(first.len() >= 3, "{first:?}");
        for name in ["a.yaml", "a.sha256", "gone.yaml"] {
            assert_eq!(mode_at(&pods.join(name)), 0o600, "{name}");
        }
        assert_eq!(mode_at(&pods), 0o711);
        let second = keep_pods_private(&pods, &pods.join("a.yaml"), uid, false).unwrap();
        assert!(second.is_empty(), "{second:?}");
    }

    /// A folder that lets one group pass, as a state may set it, is kept; one
    /// no pod's user could pass through is not.
    #[test]
    fn a_pods_folder_closed_further_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let pods = dir.path().join("pods");
        std::fs::create_dir(&pods).unwrap();
        let uid = std::fs::metadata(&pods).unwrap().uid();
        for (before, after) in [
            (0o710, 0o710),
            (0o750, 0o710),
            (0o700, 0o711),
            (0o777, 0o711),
        ] {
            std::fs::set_permissions(&pods, std::fs::Permissions::from_mode(before)).unwrap();
            keep_pods_private(&pods, &pods.join("a.yaml"), uid, false).unwrap();
            assert_eq!(mode_at(&pods), after, "from {before:o}");
        }
    }

    #[test]
    fn a_pods_values_are_left_out_of_what_podman_says() {
        let spec = "kind: Secret\nstringData:\n  k: first-value\n---\nkind: Pod\nenv:\n- name: A\n  value: other-value\n";
        assert_eq!(
            without_pod_values("Error: A: first-value and other-value are wrong", spec),
            "Error: A: [value] and [value] are wrong"
        );
        let unreadable = without_pod_values("Error: near first-value", "a: [first-value");
        assert!(!unreadable.contains("first-value"), "{unreadable}");
    }

    /// What core sends beside a file's content: how many lines it declares,
    /// which of them hold a secret, and by that count that lines may be named.
    fn marked_file(path: &Path, content: &str, secret_lines: &[usize]) -> Value {
        json!({ "id": "conf", "kind": "file", "path": path, "content": content, "report": {
            "private": if secret_lines.is_empty() { json!([]) } else { json!(["content"]) },
            // As they arrive: a command carries every number as a float.
            "secret_lines": secret_lines.iter().map(|n| *n as f64).collect::<Vec<_>>(),
            "lines": content.lines().count() as f64,
        }})
    }

    #[tokio::test]
    async fn a_plan_names_the_lines_of_a_file_that_differ() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("app.conf");
        std::fs::write(&p, "a = 1\nb = 2\nby-hand = yes\nc = 3\n").unwrap();
        let state = json!({ "resources": [marked_file(&p, "a = 1\nb = 5\nc = 3\n", &[])] });
        let report = apply(&state, true).await;
        assert_eq!(
            report["resources"][0]["changes"],
            json!([
                { "what": "server_lines", "name": "2-3", "change": "removed" },
                { "what": "line", "name": "2", "change": "added", "to": "b = 5" },
            ]),
            "{report}"
        );
        // What only the server holds is counted and placed, never shown.
        assert!(!report.to_string().contains("by-hand"), "{report}");
    }

    #[tokio::test]
    async fn neither_side_of_a_line_that_holds_a_secret_is_sent() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("app.conf");
        std::fs::write(&p, "user = app\npassword = replaced-long-ago\n").unwrap();
        let content = "user = app\npassword = the-new-one\nport = 1\n";
        let state = json!({ "resources": [marked_file(&p, content, &[2])] });
        for check in [true, false] {
            let report = apply(&state, check).await;
            assert_eq!(
                report["resources"][0]["changes"],
                json!([
                    { "what": "server_lines", "name": "2", "change": "removed" },
                    { "what": "line", "name": "2", "change": "added", "secret": true },
                    { "what": "line", "name": "3", "change": "added", "to": "port = 1" },
                ]),
                "{report}"
            );
            assert_eq!(
                report["resources"][0]["diff"], "content differs, holds a secret",
                "its size is not told either"
            );
            let told = report.to_string();
            assert!(!told.contains("replaced-long-ago"), "{told}");
            assert!(!told.contains("the-new-one"), "{told}");
        }
    }

    #[tokio::test]
    async fn no_line_is_named_unless_core_says_that_it_may_be() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("app.conf");
        std::fs::write(&p, "a = 1\n").unwrap();
        let mut unmarked = marked_file(&p, "a = 2\n", &[]);
        unmarked["report"].as_object_mut().unwrap().remove("lines");
        let mut miscounted = marked_file(&p, "a = 2\n", &[]);
        miscounted["report"]["lines"] = json!(7);
        for resource in [unmarked, miscounted] {
            let report = apply(&json!({ "resources": [resource] }), true).await;
            assert_eq!(
                report["resources"][0]["changes"],
                json!([{ "what": "content", "change": "changed" }]),
                "{report}"
            );
        }
        // A core that sends no marks gets the report it knows.
        let plain = json!({ "id": "conf", "kind": "file", "path": &p, "content": "a = 2\n" });
        let report = apply(&json!({ "resources": [plain] }), true).await;
        assert!(report["resources"][0].get("changes").is_none(), "{report}");
    }

    #[tokio::test]
    async fn a_detailed_report_also_says_what_is_equal_and_how_long_it_took() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("app.conf");
        std::fs::write(&p, "a = 1\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o640)).unwrap();
        let mut resource = marked_file(&p, "a = 1\n", &[]);
        resource["mode"] = json!("0600");
        let mut state = json!({ "resources": [resource] });
        let normal = apply(&state, true).await;
        assert_eq!(
            normal["resources"][0]["changes"],
            json!([{ "what": "mode", "change": "changed", "from": "640", "to": "600" }])
        );
        assert!(normal["resources"][0].get("equal").is_none(), "{normal}");
        state["detailed"] = json!(true);
        let detailed = apply(&state, true).await;
        assert_eq!(detailed["resources"][0]["equal"], json!(["content"]));
        assert!(detailed["resources"][0]["took_ms"].is_u64(), "{detailed}");
    }

    #[tokio::test]
    async fn a_command_says_which_guard_let_it_run() {
        let state = json!({ "resources": [
            { "id": "c", "kind": "command", "run": ["true"], "unless": ["false"], "report": { "private": [] } },
        ]});
        let report = apply(&state, true).await;
        assert_eq!(
            report["resources"][0]["changes"],
            json!([{ "what": "guard", "name": "unless", "change": "changed", "to": "did not hold" }])
        );
    }

    #[tokio::test]
    async fn the_words_of_a_resource_that_holds_a_secret_stay_on_the_host() {
        let failure = "failed; its words are not shown, because it holds a secret";
        let command = json!({
            "id": "c", "kind": "command", "unless": ["false"],
            "run": ["sh", "-c", "echo the-value >&2; exit 1"],
            "report": { "private": ["run"] },
        });
        let state = json!({ "resources": [command] });
        let plan = apply(&state, true).await;
        assert_eq!(
            plan["resources"][0]["diff"],
            "would run a command that holds a secret"
        );
        let ran = apply(&state, false).await;
        assert_eq!(ran["resources"][0]["status"], "failed", "{ran}");
        assert_eq!(
            ran["resources"][0]["diff"],
            "failed at its command, exit code 1; its words are not shown, because it holds a secret"
        );
        assert_eq!(
            ran["resources"][0]["failed_at"],
            json!({ "step": "its command", "exit_code": 1 })
        );
        let key = json!({
            "id": "k", "kind": "sysctl", "key": "the-value/x", "value": "1",
            "report": { "private": ["key"] },
        });
        let refused = apply(&json!({ "resources": [key] }), true).await;
        assert_eq!(refused["resources"][0]["diff"], failure);
        let dir = tempfile::tempdir().unwrap();
        let made = json!({
            "id": "m", "kind": "command", "run": ["true"], "creates": dir.path(),
            "report": { "private": ["creates"] },
        });
        let held = apply(&json!({ "resources": [made] }), true).await;
        assert_eq!(held["resources"][0]["status"], "ok", "{held}");
        assert_eq!(held["resources"][0]["diff"], "in place");
        for report in [plan, ran, refused] {
            assert!(!report.to_string().contains("the-value"), "{report}");
        }
    }

    /// Marks that cannot be read never count as "no secret here".
    #[tokio::test]
    async fn marks_that_cannot_be_read_leave_only_that_it_changed() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("app.conf");
        std::fs::write(&p, "a = 1\n").unwrap();
        for marks in [
            json!(null),
            json!("private"),
            json!({}),
            json!({ "private": "content", "secret_lines": [1], "lines": 1 }),
            json!({ "private": [1], "secret_lines": [], "lines": 1 }),
            json!({ "private": [], "lines": 1 }),
            json!({ "private": ["content"], "secret_lines": [], "lines": 1 }),
            json!({ "private": [], "secret_lines": [1], "lines": 1 }),
            json!({ "private": ["content"], "secret_lines": ["1"], "lines": 1 }),
            json!({ "private": ["content"], "secret_lines": [0], "lines": 1 }),
        ] {
            let resource = json!({
                "id": "conf", "kind": "file", "path": &p, "content": "a = the-value\n",
                "report": marks,
            });
            let report = apply(&json!({ "resources": [resource] }), true).await;
            let told = &report["resources"][0];
            assert_eq!(told["status"], "changed", "{marks}: {report}");
            assert_eq!(told["diff"], "changed", "{marks}: {report}");
            assert!(told.get("changes").is_none(), "{marks}: {report}");
        }
    }

    /// A look comes before the resource refuses a key that is a path.
    #[tokio::test]
    async fn a_sysctl_key_that_is_a_path_reads_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("private");
        std::fs::write(&p, "kept-here").unwrap();
        let state = json!({ "resources": [
            { "id": "k", "kind": "sysctl", "key": &p, "value": "1", "report": { "private": [] } },
        ]});
        let report = apply(&state, true).await;
        assert_eq!(report["resources"][0]["status"], "failed", "{report}");
        assert!(!report.to_string().contains("kept-here"), "{report}");
    }

    #[tokio::test]
    async fn a_field_that_holds_a_secret_is_told_as_one() {
        let state = json!({ "resources": [
            { "id": "k", "kind": "sysctl", "key": "kernel.ostype", "value": "a-secret",
              "report": { "private": ["value"] } },
        ]});
        let report = apply(&state, true).await;
        assert_eq!(report["resources"][0]["diff"], "differs, holds a secret");
        assert_eq!(
            report["resources"][0]["changes"],
            json!([{ "what": "sysctl", "change": "changed", "secret": true }])
        );
        assert!(!report.to_string().contains("a-secret"), "{report}");
    }

    /// However much a command prints, its failure is told by its last line, and
    /// a last line that is itself very long is not told in part.
    #[tokio::test]
    async fn a_command_that_prints_very_much_is_told_by_its_last_line() {
        let told = |script: &'static str| async move {
            let state = json!({ "resources": [
                { "id": "c", "kind": "command", "unless": ["false"], "run": ["sh", "-c", script] },
            ]});
            apply(&state, false).await["resources"][0].clone()
        };
        let lines = told(
            "yes 'a line of output' | head -c 52428800 >&2; echo >&2; echo 'the disk is full' >&2; exit 3",
        )
        .await;
        assert_eq!(lines["status"], "failed");
        assert_eq!(lines["diff"], "the disk is full");

        let one_line = told("head -c 52428800 /dev/zero | tr '\\0' x >&2; exit 3").await;
        assert_eq!(one_line["status"], "failed");
        let diff = one_line["diff"].as_str().unwrap();
        assert!(diff.len() < 200, "{} bytes", diff.len());
        assert!(!diff.contains("xxx"), "{diff}");

        // What nobody reads of an output does not make the command fail.
        let printed = told("head -c 52428800 /dev/zero").await;
        assert_eq!(printed["status"], "changed", "{}", printed["diff"]);
    }

    /// A hub reads 4 MiB of a spoke's report or none of it. Of a longer one,
    /// each resource is still named with its status, and some without what it
    /// said.
    #[tokio::test]
    async fn a_long_report_names_every_resource_and_leaves_texts_out() {
        let script = "head -c 15000 /dev/zero | tr '\\0' x >&2; exit 3";
        let resources: Vec<Value> = (0..300)
            .map(|i| {
                json!({ "id": format!("c{i}"), "kind": "command",
                        "unless": ["false"], "run": ["sh", "-c", script] })
            })
            .collect();
        let state = json!({ "continue_on_failure": true, "resources": resources });
        let report = apply(&state, false).await;

        let bytes = report.to_string().len();
        assert!(bytes < 4 * 1024 * 1024, "{bytes} bytes");
        assert_eq!(report["failed"], 300);
        let told = report["resources"].as_array().unwrap();
        assert_eq!(told.len(), 300);
        for (i, resource) in told.iter().enumerate() {
            assert_eq!(resource["id"], format!("c{i}"));
            assert_eq!(resource["status"], "failed");
        }
        let left_out = told.iter().filter(|r| r["diff"] == NOT_TOLD).count();
        assert!(left_out > 0 && left_out < 300, "{left_out}");
        assert_eq!(report["texts_left_out"], left_out);
    }

    /// The longest texts go first, and each goes whole.
    #[test]
    fn a_report_leaves_the_longest_texts_out_first() {
        let long = "x".repeat(1000);
        let mut told = vec![
            json!({ "id": "a", "status": "failed", "diff": "the disk is full" }),
            json!({ "id": "b", "status": "ok", "diff": "read", "output": long }),
            json!({ "id": "c", "status": "changed", "diff": "image", "changes": [long] }),
        ];
        let as_told = told.clone();
        assert_eq!(leave_texts_out(&mut told, 10_000), 0);
        assert_eq!(told, as_told);

        assert_eq!(leave_texts_out(&mut told, 500), 2);
        assert_eq!(told[0], as_told[0]);
        assert_eq!(
            told[1],
            json!({ "id": "b", "status": "ok", "diff": NOT_TOLD })
        );
        assert_eq!(
            told[2],
            json!({ "id": "c", "status": "changed", "diff": NOT_TOLD })
        );
    }

    /// A list is never read in part, and how the program ended is still known.
    #[tokio::test]
    async fn an_output_too_long_to_read_is_a_sentence() {
        let argv = ["head", "-c", "52428800", "/dev/zero"].map(String::from);
        let (code, out, err) = run_coded(&argv).await;
        assert_eq!((code, err.as_str()), (Some(0), ""));
        let why = out.unwrap_err();
        assert!(why.starts_with("head answered more than 4 MiB"), "{why}");
    }

    #[tokio::test]
    async fn an_unguarded_command_is_refused_and_failure_stops_the_run() {
        let r = apply(
            &json!({ "resources": [
                { "id": "bad", "kind": "command", "run": ["true"] },
                { "id": "after", "kind": "directory", "path": "/nonexistent-never-reached" },
            ]}),
            false,
        )
        .await;
        assert_eq!(r["failed"], 1);
        assert_eq!(
            r["resources"].as_array().unwrap().len(),
            1,
            "the run stops at the first failure"
        );
    }

    /// A command that watches a resource runs when that one changed, although
    /// its guard holds, and is guarded as ever when it did not.
    #[tokio::test]
    async fn a_command_that_watches_runs_again_after_the_change() {
        let dir = tempfile::tempdir().unwrap();
        let (conf, log) = (dir.path().join("conf"), dir.path().join("log"));
        let again = format!("echo x >>{}", log.display());
        let state = json!({ "resources": [
            { "id": "conf", "kind": "file", "path": conf, "content": "a" },
            { "id": "again", "kind": "command", "run": again, "unless": ["true"], "watch": ["conf"] },
        ]});
        let plan = apply(&state, true).await;
        assert_eq!(plan["resources"][1]["status"], "changed", "{plan}");
        assert!(!log.exists(), "a plan runs nothing");
        for _ in 0..2 {
            apply(&state, false).await;
            assert_eq!(std::fs::read_to_string(&log).unwrap(), "x\n");
        }
    }

    /// Its guard was not asked, so the report does not say what it answered.
    #[tokio::test]
    async fn a_command_that_runs_again_names_the_watch_and_not_its_guard() {
        let dir = tempfile::tempdir().unwrap();
        for private in [json!([]), json!(["run"])] {
            let state = json!({ "resources": [
                { "id": "conf", "kind": "file", "path": dir.path().join("conf"), "content": "a" },
                { "id": "again", "kind": "command", "run": ["true"], "unless": ["true"],
                  "watch": ["conf"], "report": { "private": private } },
            ]});
            let plan = apply(&state, true).await;
            assert_eq!(
                plan["resources"][1]["changes"],
                json!([{ "what": "guard", "name": "watch", "change": "changed",
                         "to": "a watched resource changed" }]),
                "{plan}"
            );
        }
    }

    #[tokio::test]
    async fn duplicate_ids_and_unknown_kinds_fail() {
        let r = apply(
            &json!({ "continue_on_failure": true, "resources": [
                { "id": "a", "kind": "mystery" },
                { "id": "a", "kind": "directory", "path": "/tmp" },
            ]}),
            true,
        )
        .await;
        assert_eq!(r["failed"], 2, "{r}");
    }

    // ── A leaf certificate from OpenBao's PKI engine (zaru ITEM-1549 v3) ──

    /// A self-signed pair for `cn`, made by openssl, standing in for what
    /// OpenBao issues: a certificate and its EC P-256 key.
    fn openssl_pair(dir: &Path, cn: &str) -> (String, String) {
        let key = dir.join(format!("{cn}.key"));
        let crt = dir.join(format!("{cn}.crt"));
        let out = std::process::Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:P-256",
            ])
            .args(["-nodes", "-days", "30", "-subj"])
            .arg(format!("/CN={cn}"))
            .arg("-addext")
            .arg(format!("subjectAltName=DNS:{cn}"))
            .arg("-keyout")
            .arg(&key)
            .arg("-out")
            .arg(&crt)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        (
            std::fs::read_to_string(crt).unwrap(),
            std::fs::read_to_string(key).unwrap(),
        )
    }

    fn certificate_state(dir: &Path, openbao: &str) -> Value {
        json!({ "resources": [{
            "id": "tls",
            "kind": "certificate",
            "pki": "pki-cluster/issue/seal-gateway",
            "openbao": openbao,
            "role_id": "role-7f1e",
            "secret_id": "secret-0c4b-never-shown",
            "common_name": "aegis-seal-gateway",
            "cert_path": dir.join("tls/seal-gateway.crt"),
            "key_path": dir.join("tls/seal-gateway.key"),
            "ca_path": dir.join("tls/ca.crt"),
        }]})
    }

    async fn login_mock(bao: &mut mockito::ServerGuard, status: usize) -> mockito::Mock {
        bao.mock("POST", "/v1/auth/approle/login")
            .match_body(mockito::Matcher::Json(
                json!({ "role_id": "role-7f1e", "secret_id": "secret-0c4b-never-shown" }),
            ))
            .with_status(status)
            .with_body(if status == 200 {
                json!({ "auth": { "client_token": "tok-5a1d" } }).to_string()
            } else {
                json!({ "errors": ["invalid role or secret ID"] }).to_string()
            })
            .expect(1)
            .create_async()
            .await
    }

    async fn issue_mock(bao: &mut mockito::ServerGuard, cert: &str, key: &str) -> mockito::Mock {
        bao.mock("POST", "/v1/pki-cluster/issue/seal-gateway")
            .match_header("x-vault-token", "tok-5a1d")
            .match_body(mockito::Matcher::PartialJson(
                json!({ "common_name": "aegis-seal-gateway" }),
            ))
            .with_status(200)
            .with_body(
                json!({ "data": {
                    "certificate": cert,
                    "private_key": key,
                    "issuing_ca": cert,
                    "serial_number": "1a:2b:3c",
                    "expiration": 1_767_225_600_i64,
                }})
                .to_string(),
            )
            .expect(1)
            .create_async()
            .await
    }

    /// No line of a PEM block, the AppRole's secret ID or the token is in
    /// `report`.
    fn assert_nothing_secret_in(report: &Value, pems: &[&str]) {
        let text = report.to_string();
        for pem in pems {
            for line in pem
                .lines()
                .filter(|l| !l.starts_with("-----") && l.len() > 8)
            {
                assert!(!text.contains(line), "a PEM line in the report: {text}");
            }
        }
        for never in ["secret-0c4b-never-shown", "tok-5a1d", "role-7f1e"] {
            assert!(!text.contains(never), "{never} in the report: {text}");
        }
    }

    #[tokio::test]
    async fn a_certificate_is_issued_once_written_0600_and_never_reported() {
        let dir = tempfile::tempdir().unwrap();
        let (cert, key) = openssl_pair(dir.path(), "aegis-seal-gateway");
        let mut bao = mockito::Server::new_async().await;
        let login = login_mock(&mut bao, 200).await;
        let issue = issue_mock(&mut bao, &cert, &key).await;
        let state = certificate_state(dir.path(), &bao.url());

        let dry = apply(&state, true).await;
        assert_eq!(dry["changed"], 1, "{dry}");
        assert!(!dir.path().join("tls").exists(), "check mode wrote nothing");

        let first = apply(&state, false).await;
        assert_eq!(first["changed"], 1, "{first}");
        assert_eq!(first["failed"], 0, "{first}");
        for (name, want) in [
            ("seal-gateway.crt", &cert),
            ("seal-gateway.key", &key),
            ("ca.crt", &cert),
        ] {
            let p = dir.path().join("tls").join(name);
            assert_eq!(&std::fs::read_to_string(&p).unwrap(), want, "{name}");
            assert_eq!(
                std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
                0o600,
                "{name}'s mode"
            );
        }
        assert_nothing_secret_in(&first, &[&cert, &key]);
        assert!(
            std::fs::read_dir(dir.path().join("tls"))
                .unwrap()
                .all(|e| !e.unwrap().file_name().to_string_lossy().contains("tmp")),
            "no temporary file is left"
        );

        let second = apply(&state, false).await;
        assert_eq!(
            second["changed"], 0,
            "a current certificate is kept: {second}"
        );
        assert_nothing_secret_in(&second, &[&cert, &key]);
        login.assert_async().await;
        issue.assert_async().await;
    }

    #[tokio::test]
    async fn a_refused_login_fails_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut bao = mockito::Server::new_async().await;
        let login = login_mock(&mut bao, 400).await;
        let r = apply(&certificate_state(dir.path(), &bao.url()), false).await;
        assert_eq!(r["failed"], 1, "{r}");
        assert!(!dir.path().join("tls").exists(), "nothing written: {r}");
        assert_nothing_secret_in(&r, &[]);
        login.assert_async().await;
    }

    #[tokio::test]
    async fn a_certificate_for_another_name_is_issued_again() {
        let dir = tempfile::tempdir().unwrap();
        let (cert, key) = openssl_pair(dir.path(), "aegis-seal-gateway");
        let (stale_cert, stale_key) = openssl_pair(dir.path(), "some-other-host");
        std::fs::create_dir_all(dir.path().join("tls")).unwrap();
        std::fs::write(dir.path().join("tls/seal-gateway.crt"), &stale_cert).unwrap();
        std::fs::write(dir.path().join("tls/seal-gateway.key"), &stale_key).unwrap();
        std::fs::write(dir.path().join("tls/ca.crt"), &stale_cert).unwrap();
        let mut bao = mockito::Server::new_async().await;
        let _login = login_mock(&mut bao, 200).await;
        let issue = issue_mock(&mut bao, &cert, &key).await;
        let r = apply(&certificate_state(dir.path(), &bao.url()), false).await;
        assert_eq!(r["changed"], 1, "{r}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("tls/seal-gateway.crt")).unwrap(),
            cert
        );
        issue.assert_async().await;
    }

    #[test]
    fn only_a_pki_issue_endpoint_is_accepted() {
        assert!(pki_issue_path_ok("pki-cluster/issue/seal-gateway"));
        for bad in [
            "pki-cluster/sign/seal-gateway",
            "pki-cluster/issue",
            "../issue/x",
            "pki-cluster/issue/a/b",
            "pki-cluster/issue/",
        ] {
            assert!(!pki_issue_path_ok(bad), "{bad}");
        }
    }

    // ── A key for a rootless container's own user (zaru ITEM-1549 v6) ──

    #[test]
    fn a_container_uid_maps_through_the_owners_subordinate_range() {
        let subuid = "nuclear:165536:65536\naegis:100000:65536\n1002:300000:65536\n";
        assert_eq!(
            subuid_host_uid(subuid, "aegis", 1000, 0),
            Some(1000),
            "container root is the owner"
        );
        assert_eq!(subuid_host_uid(subuid, "aegis", 1000, 1), Some(100_000));
        assert_eq!(subuid_host_uid(subuid, "aegis", 1000, 10000), Some(109_999));
        assert_eq!(
            subuid_host_uid(subuid, "other", 1002, 10000),
            Some(309_999),
            "a line may name the uid"
        );
        assert_eq!(
            subuid_host_uid(subuid, "aegis", 1000, 65537),
            None,
            "past the range"
        );
        assert_eq!(
            subuid_host_uid(subuid, "nobody", 1003, 10000),
            None,
            "no range"
        );
    }

    #[tokio::test]
    async fn a_container_uid_without_an_owner_is_refused_and_nothing_is_asked() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = certificate_state(dir.path(), "http://127.0.0.1:9");
        state["resources"][0]["container_uid"] = json!(10000);
        let r = apply(&state, false).await;
        assert_eq!(r["failed"], 1, "{r}");
        assert!(r.to_string().contains("container_uid needs owner"), "{r}");
        assert!(!dir.path().join("tls").exists());
    }

    /// No subordinate range holds this uid, so the answer names the uid that
    /// was read, on a host with an `/etc/subuid` or without one.
    #[tokio::test]
    async fn a_container_uid_that_is_a_decimal_is_read_when_it_is_whole() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = certificate_state(dir.path(), "http://127.0.0.1:9");
        state["resources"][0]["owner"] = json!("root");
        for uid in [json!(4_294_967_295.0), json!(4_294_967_295_u32)] {
            state["resources"][0]["container_uid"] = uid;
            let r = apply(&state, true).await;
            let diff = r["resources"][0]["diff"].as_str().unwrap();
            assert!(
                diff.contains("holds container uid 4294967295")
                    || diff.contains("read /etc/subuid"),
                "{diff}"
            );
        }
    }

    /// The certificate is good for 30 days: more than the 240 hours that hold
    /// when none are named, and less than the 1000 named here.
    #[tokio::test]
    async fn the_hours_a_certificate_is_renewed_before_its_end_are_the_ones_named() {
        let dir = tempfile::tempdir().unwrap();
        let (cert, key) = openssl_pair(dir.path(), "aegis-seal-gateway");
        let tls = dir.path().join("tls");
        std::fs::create_dir_all(&tls).unwrap();
        for (name, text) in [
            ("seal-gateway.crt", &cert),
            ("seal-gateway.key", &key),
            ("ca.crt", &cert),
        ] {
            write_with_mode(&tls.join(name), text, 0o600);
        }
        let mut state = certificate_state(dir.path(), "http://127.0.0.1:9");
        for (hours, says) in [
            (json!(1000.0), "would issue"),
            (json!(1000), "would issue"),
            (json!(100.0), "certificate current"),
            (Value::Null, "certificate current"),
        ] {
            state["resources"][0]["renew_before_hours"] = hours;
            let r = apply(&state, true).await;
            let diff = r["resources"][0]["diff"].as_str().unwrap();
            assert!(diff.contains(says), "{says}: {diff}");
        }
    }

    /// Never passed over: the host would then do something else in silence.
    #[tokio::test]
    async fn a_number_that_is_not_whole_is_refused_with_a_sentence() {
        let dir = tempfile::tempdir().unwrap();
        let certificate = certificate_state(dir.path(), "http://127.0.0.1:9");
        let certificate = &certificate["resources"][0];
        for (resource, field) in [
            (json!({ "kind": "user", "name": "no-such" }), "uid"),
            (json!({ "kind": "group", "name": "no-such" }), "gid"),
            (certificate.clone(), "renew_before_hours"),
            (certificate.clone(), "container_uid"),
        ] {
            for number in [json!(10.5), json!(-1), json!("10"), json!(1_u64 << 32)] {
                let mut resource = resource.clone();
                resource["id"] = json!("r");
                resource["owner"] = json!("root");
                resource[field] = number.clone();
                let r = apply(&json!({ "resources": [resource] }), true).await;
                let told = &r["resources"][0];
                assert_eq!(told["status"], "failed", "{field} {number}: {r}");
                assert_eq!(
                    told["diff"],
                    format!("{field} must be a whole number from 0 to 4294967295")
                );
            }
        }
    }
}

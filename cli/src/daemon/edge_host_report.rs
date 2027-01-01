// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What differs in a resource, for `host.apply`'s report: the entries of
//! `changes`, each `{ what, name?, change, from?, to?, secret? }`, beside
//! the one-line `diff`.
//!
//! Core says beside each resource, in `report`, what may be told of it:
//! `private` names the fields that hold a secret, `secret_lines` the lines of
//! a file's content that do, and `lines`, how many lines the content has, is
//! there only when lines may be named at all. Core knows a secret's value of
//! today, so it cannot scrub the one a server held before: neither side of
//! such a line or field leaves the host. A line that only the server holds is
//! counted and placed, and its text stays there. What a program said when a
//! resource with a secret failed stays there too. Marks that cannot be read
//! leave only "changed" or "failed". Without `report` nothing is added.
//!
//! A pod compares itself and brings its own entries; the same rules hold for
//! them. With a private `spec` only its images, its network and its containers'
//! states are told with both sides, and every other difference by its name.

use std::collections::HashSet;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::edge_host::{gid_of, mode_of, run, s, uid_of, want_present, FailedAt};

/// The largest file whose lines are compared.
const FILE_MAX: u64 = 1024 * 1024;
/// The most entries a resource's `changes` holds; one more says how many are left out.
const CHANGES_MAX: usize = 100;
/// The most characters of a line that are shown.
const LINE_MAX: usize = 200;
/// The most pairs of lines compared; past it the part that differs is told whole.
const PAIRS_MAX: usize = 1_000_000;

/// What a look at the host found before the resource acted.
#[derive(Default)]
pub(super) struct Look {
    changes: Vec<Value>,
    equal: Vec<&'static str>,
    /// A resource this one watches changed.
    again: bool,
}

impl Look {
    /// `what` as it is and as the state wants it.
    fn compare(&mut self, what: &'static str, from: String, to: String) {
        if from == to {
            self.equal.push(what);
        } else {
            self.changes
                .push(json!({ "what": what, "change": "changed", "from": from, "to": to }));
        }
    }
}

/// The fields of `r` that hold a secret, as core marked them; an error when
/// its marks cannot be read, which never counts as "none". None: core sent no
/// marks.
fn marks(r: &Value) -> Option<Result<HashSet<&str>, ()>> {
    let report = r.get("report")?;
    Some(read_marks(r, report).ok_or(()))
}

fn read_marks<'a>(r: &Value, report: &'a Value) -> Option<HashSet<&'a str>> {
    let private = report.get("private")?.as_array()?;
    let private: HashSet<&str> = private.iter().map(Value::as_str).collect::<Option<_>>()?;
    if s(r, "kind") == Some("file") && r.get("content").is_some() {
        // A content holds a secret exactly when one of its lines does.
        let held = secret_lines(report)?;
        if private.contains("content") == held.is_empty() {
            return None;
        }
    }
    Some(private)
}

/// The numbers of the lines that hold a secret, or none when one is no number
/// of a line.
fn secret_lines(report: &Value) -> Option<HashSet<usize>> {
    let lines = report.get("secret_lines")?.as_array()?;
    lines.iter().map(|n| number(n).filter(|n| *n > 0)).collect()
}

/// A field that holds a secret is told as a whole, but for those whose kind
/// never puts them into its words when it changes.
fn told_as_secret(r: &Value, private: &HashSet<&str>) -> bool {
    let quiet: &[&str] = match s(r, "kind") {
        Some("file") => &["content"],
        Some("pod") => &["spec"],
        Some("certificate") => &["role_id", "secret_id"],
        _ => &[],
    };
    private.iter().any(|field| !quiet.contains(field))
}

/// Look at the host for what `r` would change. `restart`: a resource it
/// watches changed.
pub(super) async fn look(r: &Value, restart: bool) -> Look {
    let mut look = Look {
        again: restart,
        ..Look::default()
    };
    match marks(r) {
        Some(Ok(private)) if !told_as_secret(r, &private) => {}
        _ => return look,
    }
    match s(r, "kind") {
        Some("file") => file(r, &mut look).await,
        Some("directory") => {
            let Some(path) = s(r, "path").map(Path::new) else {
                return look;
            };
            if path.is_dir() {
                attrs(path, r, &mut look).await;
            } else {
                look.changes
                    .push(json!({ "what": "directory", "change": "added" }));
            }
        }
        Some("package") => package(r, &mut look).await,
        Some("service") => service(r, restart, &mut look).await,
        Some("user") => user(r, &mut look).await,
        Some("group") => {
            if let Some(name) = s(r, "name") {
                // Of what could not be read nothing is said here: the resource
                // itself then fails and says why. So for every kind below.
                match gid_of(name).await {
                    Ok(Some(_)) => look.equal.push("group"),
                    Ok(None) => look
                        .changes
                        .push(json!({ "what": "group", "name": name, "change": "added" })),
                    Err(_) => {}
                }
            }
        }
        Some("sysctl") => {
            // Only a key, as the resource itself requires: never another path.
            let is_key = |key: &&str| {
                key.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            };
            if let (Some(key), Some(value)) = (s(r, "key").filter(is_key), r.get("value")) {
                let to = value
                    .as_str()
                    .map_or_else(|| value.to_string(), str::to_string);
                let from =
                    std::fs::read_to_string(Path::new("/proc/sys").join(key.replace('.', "/")))
                        .map(|v| v.split_whitespace().collect::<Vec<_>>().join(" "))
                        .unwrap_or_default();
                look.compare("value", from, to);
            }
        }
        Some("firewall") => {
            if let Some(rule) = s(r, "rule") {
                let (_, added, _) = run(&["ufw".into(), "show".into(), "added".into()]).await;
                if let Ok(added) = added {
                    let present = added.lines().any(|l| l.trim() == format!("ufw {rule}"));
                    presence("rule", rule, present, want_present(r), &mut look);
                }
            }
        }
        _ => {}
    }
    look
}

/// A thing that is there or not, against whether the state wants it.
fn presence(what: &'static str, name: &str, have: bool, want: bool, look: &mut Look) {
    if have == want {
        look.equal.push(what);
    } else {
        let change = if want { "added" } else { "removed" };
        look.changes
            .push(json!({ "what": what, "name": name, "change": change }));
    }
}

/// Owner, group and mode, by number, as the state names them.
async fn attrs(path: &Path, r: &Value, look: &mut Look) {
    let Ok(meta) = std::fs::metadata(path) else {
        return;
    };
    if let Ok(Some(mode)) = mode_of(r) {
        let have = meta.permissions().mode() & 0o7777;
        look.compare("mode", format!("{have:o}"), format!("{mode:o}"));
    }
    if let Some(owner) = s(r, "owner") {
        if let Ok(Some(uid)) = uid_of(owner).await {
            look.compare("owner", meta.uid().to_string(), uid.to_string());
        }
    }
    if let Some(group) = s(r, "group") {
        if let Ok(Some(gid)) = gid_of(group).await {
            look.compare("group", meta.gid().to_string(), gid.to_string());
        }
    }
}

async fn file(r: &Value, look: &mut Look) {
    let Some(path) = s(r, "path").map(Path::new) else {
        return;
    };
    if !want_present(r) || !path.exists() {
        let name = path.display().to_string();
        presence("file", &name, path.exists(), want_present(r), look);
        return;
    }
    let Some(want) = s(r, "content") else {
        return;
    };
    // Lines are named only when core says so, for the content it counted.
    let may = number(&r["report"]["lines"]) == Some(want.lines().count());
    match read_regular(path) {
        // Compared whole by the resource itself; without a look nothing is said.
        None => {}
        Some(have) if have == want.as_bytes() => look.equal.push("content"),
        Some(have) if may => {
            let secret = secret_lines(&r["report"]).unwrap_or_default();
            let have = String::from_utf8_lossy(&have);
            let differ = lines(&have, want, &secret);
            if differ.is_empty() {
                look.changes
                    .push(json!({ "what": "line_ends", "change": "changed" }));
            }
            look.changes.extend(differ);
        }
        Some(_) => look
            .changes
            .push(json!({ "what": "content", "change": "changed" })),
    }
    attrs(path, r, look).await;
}

/// A count core sent: its command travels with every number as a float.
fn number(v: &Value) -> Option<usize> {
    let n = v.as_f64()?;
    (n >= 0.0 && n.fract() == 0.0).then_some(n as usize)
}

/// Where the digest of what this daemon last wrote to `path` is kept.
fn record_of(dir: &Path, path: &Path) -> PathBuf {
    let name = hex::encode(Sha256::digest(path.as_os_str().as_encoded_bytes()));
    dir.join("files").join(format!("{name}.sha256"))
}

/// Keep what was written to `path`, or forget it (`None`). A record that
/// cannot be written is taken away: an old one would say that somebody else
/// changed the file. It stays on this host, for its owner alone.
pub(super) fn record(dir: &Path, path: &Path, content: Option<&str>) {
    use std::io::Write;
    use std::os::unix::fs::DirBuilderExt;
    let kept = record_of(dir, path);
    let write = |content: &str| -> std::io::Result<()> {
        let files = dir.join("files");
        std::fs::create_dir_all(dir)?;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&files)?;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&kept)?;
        file.write_all(hex::encode(Sha256::digest(content.as_bytes())).as_bytes())
    };
    if content.map(write).is_none_or(|written| written.is_err()) {
        let _ = std::fs::remove_file(&kept);
    }
}

/// The file at `path` in one word, before anything is done to it: `missing`,
/// `as_last_applied`, `changed_since`, or `not_recorded` when it is there and
/// this daemon keeps no record of writing it. No size and no digest is told.
/// None for what is not a file, or too large to look at.
pub(super) fn on_server(dir: &Path, path: &Path) -> Option<&'static str> {
    if let Err(e) = std::fs::symlink_metadata(path) {
        return (e.kind() == std::io::ErrorKind::NotFound).then_some("missing");
    }
    let have = read_regular(path)?;
    let Ok(kept) = std::fs::read_to_string(record_of(dir, path)) else {
        return Some("not_recorded");
    };
    if kept.trim() == hex::encode(Sha256::digest(&have)) {
        Some("as_last_applied")
    } else {
        Some("changed_since")
    }
}

/// The bytes of a regular file of at most `FILE_MAX`; None for anything else.
fn read_regular(path: &Path) -> Option<Vec<u8>> {
    let real = std::fs::canonicalize(path).ok()?;
    if ["/dev", "/proc", "/sys"]
        .iter()
        .any(|d| real.starts_with(d))
        || !std::fs::metadata(&real).ok()?.is_file()
    {
        return None;
    }
    let opened = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(&real)
        .ok()?;
    if !opened.metadata().ok()?.is_file() {
        return None;
    }
    let mut have = Vec::new();
    opened.take(FILE_MAX + 1).read_to_end(&mut have).ok()?;
    (have.len() as u64 <= FILE_MAX).then_some(have)
}

/// The lines that differ: those only the server holds by their numbers there,
/// those the state adds by their numbers in it and, unless `secret` holds the
/// number, their text.
fn lines(have: &str, want: &str, secret: &HashSet<usize>) -> Vec<Value> {
    let h: Vec<&str> = have.lines().collect();
    let w: Vec<&str> = want.lines().collect();
    let head = h.iter().zip(&w).take_while(|(a, b)| a == b).count();
    let tail = h[head..]
        .iter()
        .rev()
        .zip(w[head..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let (hm, wm) = (&h[head..h.len() - tail], &w[head..w.len() - tail]);
    let (mut h_kept, mut w_kept) = (vec![false; hm.len()], vec![false; wm.len()]);
    if hm.len().saturating_mul(wm.len()) <= PAIRS_MAX {
        // The longest run of lines both hold in the same order.
        let width = wm.len() + 1;
        let mut best = vec![0u32; (hm.len() + 1) * width];
        for i in (0..hm.len()).rev() {
            for j in (0..wm.len()).rev() {
                best[i * width + j] = if hm[i] == wm[j] {
                    best[(i + 1) * width + j + 1] + 1
                } else {
                    best[(i + 1) * width + j].max(best[i * width + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < hm.len() && j < wm.len() {
            if hm[i] == wm[j] {
                h_kept[i] = true;
                w_kept[j] = true;
                i += 1;
                j += 1;
            } else if best[(i + 1) * width + j] >= best[i * width + j + 1] {
                i += 1;
            } else {
                j += 1;
            }
        }
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i < h_kept.len() {
        if h_kept[i] {
            i += 1;
            continue;
        }
        let from = i;
        while i < h_kept.len() && !h_kept[i] {
            i += 1;
        }
        let (first, last) = (head + from + 1, head + i);
        let name = if first == last {
            first.to_string()
        } else {
            format!("{first}-{last}")
        };
        out.push(json!({ "what": "server_lines", "name": name, "change": "removed" }));
    }
    for (j, text) in wm.iter().enumerate().filter(|(j, _)| !w_kept[*j]) {
        let number = head + j + 1;
        let mut line = json!({ "what": "line", "name": number.to_string(), "change": "added" });
        if secret.contains(&number) {
            line["secret"] = json!(true);
        } else {
            line["to"] = json!(shortened(text));
        }
        out.push(line);
    }
    out
}

fn shortened(text: &str) -> String {
    let mut out: String = text.chars().take(LINE_MAX).collect();
    if text.chars().nth(LINE_MAX).is_some() {
        out.push('…');
    }
    out
}

async fn package(r: &Value, look: &mut Look) {
    let Some(name) = s(r, "name") else {
        return;
    };
    let (_, out, _) = run(&[
        "dpkg-query".into(),
        "-W".into(),
        "-f=${Status}\t${Version}".into(),
        name.into(),
    ])
    .await;
    let Ok(out) = out else {
        return;
    };
    let installed = out
        .split_once('\t')
        .filter(|(status, _)| status.contains("install ok installed"))
        .map(|(_, version)| version.trim().to_string());
    match (installed, want_present(r)) {
        (Some(_), true) | (None, false) => look.equal.push("package"),
        (Some(from), false) => look
            .changes
            .push(json!({ "what": "package", "name": name, "change": "removed", "from": from })),
        (None, true) => {
            let (_, policy, _) = run(&["apt-cache".into(), "policy".into(), name.into()]).await;
            let mut added = json!({ "what": "package", "name": name, "change": "added" });
            let version = policy
                .as_deref()
                .unwrap_or_default()
                .lines()
                .find_map(|l| l.trim().strip_prefix("Candidate:"))
                .map(str::trim);
            if let Some(version) = version {
                added["to"] = json!(version);
            }
            look.changes.push(added);
        }
    }
}

async fn service(r: &Value, restart: bool, look: &mut Look) {
    let Some(name) = s(r, "name") else {
        return;
    };
    for (field, verb) in [("enabled", "is-enabled"), ("running", "is-active")] {
        if let Some(want) = r.get(field).and_then(Value::as_bool) {
            let (have, _, _) = run(&[
                "systemctl".into(),
                verb.into(),
                "--quiet".into(),
                name.into(),
            ])
            .await;
            look.compare(field, have.to_string(), want.to_string());
        }
    }
    if restart {
        look.changes.push(
            json!({ "what": "restart", "change": "changed", "to": "a watched resource changed" }),
        );
    }
}

async fn user(r: &Value, look: &mut Look) {
    let Some(name) = s(r, "name") else {
        return;
    };
    let (_, out, _) = run(&["id".into(), "-nG".into(), name.into()]).await;
    let (Ok(uid), Ok(out)) = (uid_of(name).await, out) else {
        return;
    };
    presence("user", name, uid.is_some(), true, look);
    let have: HashSet<&str> = out.split_whitespace().collect();
    let groups = r.get("groups").and_then(Value::as_array);
    for group in groups.into_iter().flatten().filter_map(Value::as_str) {
        presence("member_of", group, have.contains(group), true, look);
    }
    if r.get("linger").and_then(Value::as_bool) == Some(true) {
        let on = Path::new("/var/lib/systemd/linger").join(name).exists();
        look.compare("linger", on.to_string(), "true".into());
    }
}

/// Which guard let a command run: the resource asks them in this order, and
/// none of them when one it watches changed.
fn guard(r: &Value, again: bool) -> Option<Value> {
    if again {
        return Some(
            json!({ "what": "guard", "name": "watch", "change": "changed", "to": "a watched resource changed" }),
        );
    }
    let (name, to) = [
        ("creates", "does not exist"),
        ("unless", "did not hold"),
        ("onlyif", "held"),
    ]
    .into_iter()
    .find(|(name, _)| r.get(*name).is_some())?;
    Some(json!({ "what": "guard", "name": name, "change": "changed", "to": to }))
}

/// Add to a resource's answer what the look found, and take from its `diff`
/// what a secret must not tell.
pub(super) fn tell(
    told: &mut Value,
    r: &Value,
    look: Look,
    at: Option<FailedAt>,
    detailed: bool,
    took_ms: u64,
) {
    // A resource that compares itself has told its own: taken out here, and
    // put back only as far as core's marks allow.
    let mut own = match told.as_object_mut().and_then(|t| t.remove("changes")) {
        Some(Value::Array(own)) => own,
        _ => Vec::new(),
    };
    let Some(marks) = marks(r) else {
        return;
    };
    let unsure = marks.is_err();
    let private = marks.unwrap_or_default();
    if unsure {
        own.clear();
    }
    if private.contains("spec") {
        for change in own.iter_mut().filter_map(Value::as_object_mut) {
            let what = change.get("what").and_then(Value::as_str);
            if !matches!(what, Some("image" | "network" | "container")) {
                change.remove("from");
                change.remove("to");
            }
        }
    }
    let whole = unsure || told_as_secret(r, &private);
    let kind = s(r, "kind").unwrap_or_default();
    let mut changes = [own, look.changes].concat();
    if told["status"] != "ok" && kind == "command" && !unsure {
        changes.extend(guard(r, look.again));
    }
    let words = told["diff"].as_str().unwrap_or_default();
    let words = match told["status"].as_str() {
        // A failure in the daemon's own words names none of the fields that
        // `told_as_secret` passes over; what a program said may quote them.
        Some("failed") if whole || (at.is_some() && !private.is_empty()) => {
            changes.clear();
            let step = at.as_ref().map(|at| match at.code {
                Some(code) => format!(" at {}, exit code {code}", at.step),
                None => format!(" at {}", at.step),
            });
            let step = step.unwrap_or_default();
            let why = if unsure {
                ""
            } else {
                "; its words are not shown, because it holds a secret"
            };
            format!("failed{step}{why}")
        }
        Some("changed") if unsure => "changed".to_string(),
        Some("changed") if whole && kind == "command" => {
            if words.starts_with("would run") {
                "would run a command that holds a secret".to_string()
            } else {
                "ran".to_string()
            }
        }
        Some("changed") if whole => {
            changes = vec![json!({ "what": kind, "change": "changed", "secret": true })];
            "differs, holds a secret".to_string()
        }
        Some("ok") if whole => "in place".to_string(),
        _ if private.contains("content") => without_sizes(words),
        _ => words.to_string(),
    };
    told["diff"] = json!(words);
    if told["status"] == "failed" {
        // Also says to core that these words were looked at here.
        told["failed_at"] = match at {
            Some(at) => json!({ "step": at.step, "exit_code": at.code }),
            None => json!({}),
        };
    }
    if told["status"] != "ok" && !changes.is_empty() {
        let left_out = changes.len().saturating_sub(CHANGES_MAX);
        if left_out > 0 {
            changes.truncate(CHANGES_MAX);
            changes
                .push(json!({ "what": "more", "change": "changed", "to": left_out.to_string() }));
        }
        told["changes"] = json!(changes);
    }
    if detailed {
        told["equal"] = json!(look.equal);
        told["took_ms"] = json!(took_ms);
    }
}

/// A file's `diff` without the sizes of a content that holds a secret.
fn without_sizes(diff: &str) -> String {
    diff.split("; ")
        .map(|part| {
            if part.starts_with("content ") && part.ends_with(" bytes") {
                "content differs, holds a secret"
            } else if part.starts_with("created (") {
                "created, holds a secret"
            } else {
                part
            }
        })
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What is told of the pod `r` when it compared itself.
    fn told_of_a_pod(r: &Value, status: &str, at: Option<FailedAt>) -> Value {
        let mut told = json!({ "status": status, "diff": "in its own words", "changes": [
            { "what": "image", "name": "app", "change": "changed", "from": "app:1", "to": "app:2" },
            { "what": "label", "name": "key", "change": "changed", "from": "held-before", "to": "now" },
        ]});
        tell(&mut told, r, Look::default(), at, false, 0);
        told
    }

    /// Core knows a secret of today and not the one a label held before.
    #[test]
    fn a_pod_with_a_private_spec_tells_its_images_and_only_names_the_rest() {
        let open = json!({ "kind": "pod", "report": { "private": [] } });
        let told = told_of_a_pod(&open, "changed", None);
        assert_eq!(told["changes"][1]["from"], "held-before");
        let private = json!({ "kind": "pod", "report": { "private": ["spec"] } });
        let told = told_of_a_pod(&private, "changed", None);
        assert_eq!(
            told["changes"],
            json!([
                { "what": "image", "name": "app", "change": "changed", "from": "app:1", "to": "app:2" },
                { "what": "label", "name": "key", "change": "changed" },
            ])
        );
    }

    #[test]
    fn a_pods_own_differences_go_where_the_look_of_others_would() {
        let unmarked = json!({ "kind": "pod" });
        let unreadable = json!({ "kind": "pod", "report": { "private": "spec" } });
        for r in [unmarked, unreadable] {
            let told = told_of_a_pod(&r, "changed", None);
            assert!(told.get("changes").is_none(), "{told}");
        }
        let private = json!({ "kind": "pod", "report": { "private": ["spec"] } });
        let at = FailedAt {
            step: "podman kube play",
            code: Some(125),
        };
        let told = told_of_a_pod(&private, "failed", Some(at));
        assert!(told.get("changes").is_none(), "{told}");
        assert!(!told.to_string().contains("in its own words"), "{told}");
    }

    /// The word says whether the file is as this daemon last wrote it, and
    /// nothing of what it holds.
    #[test]
    fn a_file_is_told_in_one_word() {
        let kept = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("app.conf");
        assert_eq!(on_server(kept.path(), &file), Some("missing"));
        std::fs::write(&file, "by hand").unwrap();
        assert_eq!(on_server(kept.path(), &file), Some("not_recorded"));
        std::fs::write(&file, "a = 1").unwrap();
        record(kept.path(), &file, Some("a = 1"));
        assert_eq!(on_server(kept.path(), &file), Some("as_last_applied"));
        std::fs::write(&file, "a = 2").unwrap();
        assert_eq!(on_server(kept.path(), &file), Some("changed_since"));
        record(kept.path(), &file, None);
        assert_eq!(on_server(kept.path(), &file), Some("not_recorded"));
        // Neither a directory nor a device is looked into.
        assert_eq!(on_server(kept.path(), dir.path()), None);
        assert_eq!(on_server(kept.path(), Path::new("/dev/null")), None);
    }

    /// A pod's user passes the daemon's folder to reach the pod's text.
    #[test]
    fn a_record_closes_its_own_folder_and_not_the_daemons() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;
        let dir = tempfile::tempdir().unwrap();
        let (plain, kept) = (dir.path().join("plain"), dir.path().join("kept"));
        std::fs::create_dir_all(&plain).unwrap();
        record(&kept, Path::new("/etc/app.conf"), Some("a = 1"));
        assert_eq!(mode(&kept.join("files")), 0o700);
        assert_eq!(mode(&kept), mode(&plain));
    }

    #[test]
    fn a_record_can_be_read_by_its_owner_only() {
        let kept = tempfile::tempdir().unwrap();
        let file = Path::new("/etc/app.conf");
        record(kept.path(), file, Some("a = 1"));
        let made = record_of(kept.path(), file);
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&made), 0o600);
        assert_eq!(mode(made.parent().unwrap()), 0o700);
    }
}

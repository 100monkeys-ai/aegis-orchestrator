// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What `host.facts` answers beyond the basics (ADR-157 D2, D3): named
//! groups the caller asks for.
//!
//! A group is a fixed read in this file. The caller names groups and, for
//! `units`, systemd units by name; it can send no command and no path. Each
//! group picks the fields it answers one by one, so a field the host's own
//! tools add later is not answered until it is added here. No group reads a
//! process's or a container's environment, a command line, a file's content
//! or a log.
//!
//! Each group is bounded: a command it runs by `COMMAND_TIME` and
//! `MAX_OUTPUT`, a list by `MAX_ROWS`, a word by `MAX_WORD` and the
//! whole group by `GROUP_TIME` and `MAX_GROUP`, past which rows are left
//! out and counted. A group that cannot be read answers its own `error`, and
//! the others still answer.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use super::edge_host::HOST_STATE_DIR;

/// The groups `host.facts` knows.
pub const GROUPS: &[&str] = &[
    "memory",
    "load",
    "disks",
    "uptime",
    "containers",
    "units",
    "ports",
    "sysctls",
    "certificates",
    "clock",
    "daemon",
    "packages",
];

/// The host settings the `sysctls` group answers.
const SYSCTLS: &[&str] = &[
    "fs.file-max",
    "fs.inotify.max_user_instances",
    "fs.inotify.max_user_watches",
    "kernel.pid_max",
    "net.bridge.bridge-nf-call-iptables",
    "net.core.somaxconn",
    "net.ipv4.ip_forward",
    UNPRIVILEGED_PORT_START,
    "user.max_user_namespaces",
    "vm.max_map_count",
    "vm.overcommit_memory",
    "vm.swappiness",
];

/// The setting the `sysctls` group also answers inside each running pod,
/// which has a value of its own.
const UNPRIVILEGED_PORT_START: &str = "net.ipv4.ip_unprivileged_port_start";

/// What `systemctl show` is asked for: never `ExecStart` or `Environment`.
const UNIT_PROPERTIES: &str =
    "Id,LoadState,ActiveState,SubState,Result,NRestarts,ActiveEnterTimestamp";

const COMMAND_TIME: Duration = Duration::from_secs(10);
const GROUP_TIME: Duration = Duration::from_secs(20);
const MAX_OUTPUT: u64 = 4 * 1024 * 1024;
const MAX_ROWS: usize = 150;
const MAX_WORD: usize = 256;
const MAX_GROUP: usize = 64 * 1024;
const MAX_UNITS: usize = 20;
/// The most pods, or certificates, read one by one.
const MAX_EACH: usize = 50;

/// What a call asks for: groups of [`GROUPS`], and units by name.
#[derive(Debug, PartialEq, Eq)]
pub struct Asked {
    pub groups: Vec<&'static str>,
    pub units: Vec<String>,
}

impl Asked {
    /// The arguments of `host.facts`; `None` when no group is asked for.
    /// Anything but `groups` and `units` is refused, so a call cannot be
    /// read as asking for more than it gets.
    pub fn from_args(args: &Value) -> Result<Option<Self>, String> {
        let named = match args {
            Value::Null => return Ok(None),
            Value::Object(named) => named,
            _ => return Err("the arguments must be an object".into()),
        };
        if let Some(other) = named.keys().find(|k| *k != "groups" && *k != "units") {
            return Err(format!(
                "{other:?} is not an argument: only groups and units are"
            ));
        }
        let words = |key: &str| -> Result<Vec<String>, String> {
            match named.get(key) {
                None | Some(Value::Null) => Ok(Vec::new()),
                Some(value) => serde_json::from_value(value.clone())
                    .map_err(|_| format!("{key} must be a list of names")),
            }
        };
        let mut groups = Vec::new();
        for name in words("groups")? {
            let known = GROUPS.iter().find(|g| **g == name).ok_or_else(|| {
                format!(
                    "{name:?} is not a group of facts: this host knows {}",
                    GROUPS.join(", ")
                )
            })?;
            if !groups.contains(known) {
                groups.push(*known);
            }
        }
        let units = words("units")?;
        if units.len() > MAX_UNITS {
            return Err(format!("at most {MAX_UNITS} units can be named"));
        }
        if let Some(bad) = units.iter().find(|u| !is_unit_name(u)) {
            return Err(format!("{bad:?} is not a systemd unit's name"));
        }
        if !units.is_empty() && !groups.contains(&"units") {
            return Err("units are named only with the group \"units\"".into());
        }
        Ok((!groups.is_empty()).then_some(Self { groups, units }))
    }
}

/// Read what `args` ask for: the basics, and under `groups` each group asked
/// for. With no group asked for, the basics alone.
pub async fn read(args: &Value) -> Result<Value, String> {
    let asked = Asked::from_args(args)?;
    let mut facts = super::edge_host::facts().await?;
    if let Some(asked) = asked {
        let units = asked.units.as_slice();
        let reading = asked.groups.iter().map(|group| async move {
            let reading = group_of(group, units);
            let answer = match tokio::time::timeout(GROUP_TIME, reading).await {
                Ok(answer) => bounded(answer),
                Err(_) => failure("it took too long to read"),
            };
            (group.to_string(), answer)
        });
        let answers = futures::future::join_all(reading).await;
        facts["groups"] = Value::Object(answers.into_iter().collect());
    }
    Ok(facts)
}

type Read<'a> = Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>>;

fn group_of<'a>(group: &str, units: &'a [String]) -> Read<'a> {
    match group {
        "memory" => Box::pin(async { memory_from(&proc_file("meminfo")?) }),
        "load" => Box::pin(async { load_from(&proc_file("loadavg")?) }),
        "disks" => Box::pin(disks()),
        "uptime" => Box::pin(async { uptime_from(&proc_file("uptime")?, Utc::now()) }),
        "containers" => Box::pin(containers()),
        "units" => Box::pin(units_named(units)),
        "ports" => Box::pin(async { Ok::<_, String>(ports()) }),
        "sysctls" => Box::pin(sysctls()),
        "certificates" => Box::pin(certificates()),
        "clock" => Box::pin(clock()),
        "daemon" => Box::pin(async {
            Ok::<_, String>(json!({
                "version": env!("CARGO_PKG_VERSION"),
                "commit": option_env!("AEGIS_BUILD_COMMIT"),
            }))
        }),
        "packages" => Box::pin(async { Ok::<_, String>(packages()) }),
        _ => Box::pin(async { Err("this host does not know the group".to_string()) }),
    }
}

fn failure(why: &str) -> Value {
    json!({ "error": why })
}

/// A group's answer within its bounds: long words cut, then the last rows of
/// a list left out, and an answer still too large refused whole.
pub(super) fn bounded(answer: Result<Value, String>) -> Value {
    fn cut(value: Value) -> Value {
        match value {
            Value::String(word) if word.chars().count() > MAX_WORD => {
                Value::String(word.chars().take(MAX_WORD).collect::<String>() + "...")
            }
            Value::Array(items) => Value::Array(items.into_iter().map(cut).collect()),
            Value::Object(named) => {
                Value::Object(named.into_iter().map(|(k, v)| (k, cut(v))).collect())
            }
            other => other,
        }
    }
    let mut value = match answer.map(cut) {
        Ok(value) => value,
        Err(why) => return failure(&why),
    };
    while value.to_string().len() > MAX_GROUP {
        let rows = value.get_mut("rows").and_then(Value::as_array_mut);
        let Some(rows) = rows.filter(|rows| !rows.is_empty()) else {
            return failure("the answer is too large");
        };
        let gone = rows.len().div_ceil(10);
        rows.truncate(rows.len() - gone);
        let before = value["left_out"].as_u64().unwrap_or(0);
        value["left_out"] = json!(before + gone as u64);
    }
    value
}

/// At most `MAX_ROWS` of `rows`, and how many are left out.
pub(super) fn listed(mut rows: Vec<Value>) -> Value {
    let left_out = rows.len().saturating_sub(MAX_ROWS);
    rows.truncate(MAX_ROWS);
    json!({ "rows": rows, "left_out": left_out })
}

fn proc_file(name: &str) -> Result<String, String> {
    std::fs::read_to_string(Path::new("/proc").join(name))
        .map_err(|e| format!("/proc/{name} could not be read: {}", e.kind()))
}

/// What the fixed command `argv` prints. It runs with an environment of its
/// own, and its error output, which may say anything, is never answered.
async fn printed(argv: &[&str]) -> Result<String, String> {
    let name = argv[0].to_string();
    let mut child = Command::new(argv[0])
        .args(&argv[1..])
        .env_clear()
        .env(
            "PATH",
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        )
        .env("LC_ALL", "C")
        .current_dir("/")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("{name} could not be run: {}", e.kind()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| format!("{name} has no output"))?;
    let said = name.clone();
    let read = async move {
        let mut out = Vec::new();
        stdout
            .take(MAX_OUTPUT + 1)
            .read_to_end(&mut out)
            .await
            .map_err(|e| format!("{said} could not be read: {}", e.kind()))?;
        if out.len() as u64 > MAX_OUTPUT {
            return Err(format!("{said} answered too much"));
        }
        let status = child
            .wait()
            .await
            .map_err(|e| format!("{said} did not end: {}", e.kind()))?;
        if !status.success() {
            return Err(format!("{said} failed"));
        }
        Ok(String::from_utf8_lossy(&out).into_owned())
    };
    tokio::time::timeout(COMMAND_TIME, read)
        .await
        .unwrap_or_else(|_| Err(format!("{name} took too long")))
}

pub(super) fn memory_from(meminfo: &str) -> Result<Value, String> {
    let bytes = |key: &str| -> Option<u64> {
        let line = meminfo.lines().find_map(|l| l.strip_prefix(key))?;
        let kib = line
            .split_whitespace()
            .find_map(|w| w.parse::<u64>().ok())?;
        Some(kib * 1024)
    };
    Ok(json!({
        "total": bytes("MemTotal"),
        "available": bytes("MemAvailable"),
        "free": bytes("MemFree"),
        "swap_total": bytes("SwapTotal"),
        "swap_free": bytes("SwapFree"),
    }))
}

pub(super) fn load_from(loadavg: &str) -> Result<Value, String> {
    let mut over = loadavg.split_whitespace().map(|w| w.parse::<f64>().ok());
    Ok(json!({
        "1m": over.next().flatten(),
        "5m": over.next().flatten(),
        "15m": over.next().flatten(),
        "cpus": std::thread::available_parallelism().map(|n| n.get()).unwrap_or(0),
    }))
}

pub(super) fn uptime_from(uptime: &str, now: DateTime<Utc>) -> Result<Value, String> {
    let seconds = uptime
        .split('.')
        .next()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .ok_or("the uptime is not a number")?;
    Ok(json!({
        "seconds": seconds,
        "booted_at": (now - chrono::Duration::seconds(seconds)).to_rfc3339(),
    }))
}

/// The disks of the host itself: network, FUSE and container file systems
/// are not asked, so one that hangs is not waited for.
async fn disks() -> Result<Value, String> {
    let out = printed(&[
        "df",
        "-B1",
        "-t",
        "ext4",
        "-t",
        "ext3",
        "-t",
        "xfs",
        "-t",
        "btrfs",
        "-t",
        "zfs",
        "-t",
        "vfat",
        "--output=fstype,size,used,avail,itotal,iused,iavail,target",
    ])
    .await?;
    Ok(listed(disks_from(&out)))
}

pub(super) fn disks_from(df: &str) -> Vec<Value> {
    df.lines()
        .skip(1)
        .filter_map(|line| {
            let words: Vec<&str> = line.split_whitespace().collect();
            if words.len() < 8 {
                return None;
            }
            let (known, mount) = words.split_at(7);
            let count = |i: usize| known[i].parse::<u64>().ok();
            Some(json!({
                "mount": mount.join(" "),
                "type": known[0],
                "size": count(1),
                "used": count(2),
                "available": count(3),
                "inodes": count(4),
                "inodes_used": count(5),
                "inodes_available": count(6),
            }))
        })
        .collect()
}

/// A user whose containers are read: root, and each user systemd keeps
/// running (linger), as a managed host's pods need.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Account {
    pub name: String,
    pub uid: u32,
    pub home: String,
}

pub(super) fn accounts_from(passwd: &str, lingering: &BTreeSet<String>) -> Vec<Account> {
    passwd
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split(':').collect();
            let (name, uid, home) = (*fields.first()?, fields.get(2)?, *fields.get(5)?);
            (name == "root" || lingering.contains(name)).then(|| {
                Some(Account {
                    name: name.to_string(),
                    uid: uid.parse().ok()?,
                    home: home.to_string(),
                })
            })?
        })
        .collect()
}

fn accounts() -> Vec<Account> {
    let lingering = std::fs::read_dir("/var/lib/systemd/linger")
        .map(|dir| {
            dir.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    accounts_from(
        &std::fs::read_to_string("/etc/passwd").unwrap_or_default(),
        &lingering,
    )
}

/// `podman` with `args`, as `account`. It ends by itself before
/// `COMMAND_TIME`, since that would kill `runuser` and not what it started.
pub(super) fn podman_argv(account: &Account, args: &[&str]) -> Vec<String> {
    let mut argv: Vec<String> = ["runuser", "-u", &account.name, "--", "env"]
        .map(String::from)
        .into();
    argv.push(format!("HOME={}", account.home));
    if account.uid != 0 {
        argv.push(format!("XDG_RUNTIME_DIR=/run/user/{}", account.uid));
    }
    argv.extend(["timeout", "--kill-after=1", "8", "podman"].map(String::from));
    argv.extend(args.iter().map(|a| a.to_string()));
    argv
}

async fn podman(account: &Account, args: &[&str]) -> Result<Value, String> {
    let argv = podman_argv(account, args);
    let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
    let out = printed(&argv)
        .await
        .map_err(|_| format!("podman did not answer for {}", account.name))?;
    serde_json::from_str(&out)
        .map_err(|_| format!("podman's answer for {} is not JSON", account.name))
}

const PODMAN_PS: &[&str] = &["ps", "--all", "--format", "json"];

async fn containers() -> Result<Value, String> {
    let (mut rows, mut unread) = (Vec::new(), Vec::new());
    for account in accounts() {
        match podman(&account, PODMAN_PS).await {
            Ok(ps) => {
                let images = podman(&account, &["images", "--all", "--format", "json"])
                    .await
                    .unwrap_or(Value::Null);
                rows.extend(containers_from(&ps, &images, &account.name));
            }
            Err(why) => unread.push(json!(why)),
        }
    }
    let mut answer = listed(rows);
    answer["unread"] = Value::Array(unread);
    Ok(answer)
}

/// Each container of `ps`: what it is called, what it runs and how it is.
/// Its command, labels, mounts and environment are left behind here.
pub(super) fn containers_from(ps: &Value, images: &Value, user: &str) -> Vec<Value> {
    let digests: BTreeMap<&str, &str> = images
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|i| Some((i["Id"].as_str()?, i["Digest"].as_str()?)))
        .collect();
    ps.as_array()
        .into_iter()
        .flatten()
        .map(|c| {
            let status = c["Status"].as_str().unwrap_or("");
            let health = ["healthy", "unhealthy", "starting"]
                .into_iter()
                .find(|h| status.contains(&format!("({h})")));
            let started = c["StartedAt"]
                .as_i64()
                .filter(|at| *at > 0)
                .and_then(|at| DateTime::<Utc>::from_timestamp(at, 0))
                .map(|at| at.to_rfc3339());
            json!({
                "user": user,
                "pod": c["PodName"].as_str().filter(|p| !p.is_empty()),
                "name": c["Names"][0].as_str(),
                "image": c["Image"].as_str(),
                "digest": c["ImageID"].as_str().and_then(|id| digests.get(id)),
                "state": c["State"].as_str(),
                "health": health,
                "started_at": started,
            })
        })
        .collect()
}

/// A unit's name as systemd writes it, and nothing a command could read as
/// an option.
fn is_unit_name(name: &str) -> bool {
    let kinds = [
        ".service",
        ".socket",
        ".timer",
        ".mount",
        ".automount",
        ".target",
        ".path",
        ".swap",
        ".scope",
        ".slice",
    ];
    name.len() <= 200
        && !name.starts_with('-')
        && kinds.iter().any(|k| name.ends_with(k))
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "@_.:-\\".contains(c))
}

async fn units_named(named: &[String]) -> Result<Value, String> {
    let failed = printed(&[
        "systemctl",
        "list-units",
        "--state=failed",
        "--all",
        "--plain",
        "--no-legend",
        "--no-pager",
    ])
    .await?;
    let mut names: BTreeSet<&str> = failed
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .filter(|n| is_unit_name(n))
        .take(MAX_ROWS)
        .collect();
    names.extend(named.iter().map(String::as_str));
    if names.is_empty() {
        return Ok(listed(Vec::new()));
    }
    let property = format!("--property={UNIT_PROPERTIES}");
    let mut argv = vec!["systemctl", "show", "--no-pager", &property, "--"];
    argv.extend(names);
    Ok(listed(units_from(&printed(&argv).await?)))
}

pub(super) fn units_from(show: &str) -> Vec<Value> {
    let answered = [
        ("Id", "unit"),
        ("LoadState", "load"),
        ("ActiveState", "state"),
        ("SubState", "sub_state"),
        ("Result", "result"),
        ("NRestarts", "restarts"),
        ("ActiveEnterTimestamp", "active_since"),
    ];
    show.split("\n\n")
        .filter(|block| !block.trim().is_empty())
        .map(|block| {
            let of = |key: &str| {
                block
                    .lines()
                    .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
                    .filter(|v| !v.is_empty())
            };
            Value::Object(
                answered
                    .iter()
                    .map(|(key, name)| (name.to_string(), json!(of(key))))
                    .collect(),
            )
        })
        .collect()
}

/// The addresses and ports the host listens on, from the kernel's own
/// tables, which name no process.
fn ports() -> Value {
    let mut seen = BTreeSet::new();
    for protocol in ["tcp", "tcp6", "udp", "udp6"] {
        let table = proc_file(&format!("net/{protocol}")).unwrap_or_default();
        for (address, port) in listening_from(&table, protocol) {
            seen.insert((port, protocol, address));
        }
    }
    listed(
        seen.into_iter()
            .map(|(port, protocol, address)| {
                json!({ "port": port, "protocol": protocol, "address": address })
            })
            .collect(),
    )
}

pub(super) fn listening_from(table: &str, protocol: &str) -> Vec<(String, u16)> {
    // A listening TCP socket is in state 0A; an open UDP socket with no peer
    // is in 07.
    let wanted = if protocol.starts_with("tcp") {
        "0A"
    } else {
        "07"
    };
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let words: Vec<&str> = line.split_whitespace().collect();
            if *words.get(3)? != wanted {
                return None;
            }
            let (address, port) = words[1].split_once(':')?;
            Some((address_from(address)?, u16::from_str_radix(port, 16).ok()?))
        })
        .collect()
}

/// An address as `/proc/net` writes it: words of the host's byte order.
fn address_from(hex: &str) -> Option<String> {
    let mut bytes = Vec::new();
    for at in (0..hex.len()).step_by(8) {
        let word = u32::from_str_radix(hex.get(at..at + 8)?, 16).ok()?;
        bytes.extend(word.to_ne_bytes());
    }
    if let Ok(v4) = <[u8; 4]>::try_from(bytes.as_slice()) {
        return Some(std::net::Ipv4Addr::from(v4).to_string());
    }
    let v6 = <[u8; 16]>::try_from(bytes.as_slice()).ok()?;
    Some(std::net::Ipv6Addr::from(v6).to_string())
}

fn sysctl_path(name: &str) -> String {
    format!("/proc/sys/{}", name.replace('.', "/"))
}

async fn sysctls() -> Result<Value, String> {
    let host: Map<String, Value> = SYSCTLS
        .iter()
        .map(|name| {
            let value = std::fs::read_to_string(sysctl_path(name)).ok();
            (name.to_string(), json!(value.map(|v| v.trim().to_string())))
        })
        .collect();
    let mut pods = Vec::new();
    for account in accounts() {
        let Ok(ps) = podman(&account, PODMAN_PS).await else {
            continue;
        };
        for (pod, pid) in pod_processes(&ps) {
            if pods.len() == MAX_EACH {
                break;
            }
            // The pod's own network settings, read by a fixed `cat` that has
            // joined the pod's network and nothing else of it.
            let net = format!("--net=/proc/{pid}/ns/net");
            let path = sysctl_path(UNPRIVILEGED_PORT_START);
            let value = printed(&["nsenter", &net, "--", "cat", &path]).await.ok();
            pods.push(json!({
                "user": account.name,
                "pod": pod,
                UNPRIVILEGED_PORT_START: value.map(|v| v.trim().to_string()),
            }));
        }
    }
    Ok(json!({ "host": host, "pods": pods }))
}

/// One running process of each pod: its containers share the pod's network.
pub(super) fn pod_processes(ps: &Value) -> BTreeMap<String, u64> {
    let mut found = BTreeMap::new();
    for c in ps.as_array().into_iter().flatten() {
        let (Some(pod), Some(pid)) = (c["PodName"].as_str(), c["Pid"].as_u64()) else {
            continue;
        };
        if !pod.is_empty() && pid > 0 {
            found.entry(pod.to_string()).or_insert(pid);
        }
    }
    found
}

fn certificate_marks() -> PathBuf {
    Path::new(HOST_STATE_DIR).join("certificates")
}

/// Remember that a host state keeps a certificate at `path`, so its expiry
/// can be read later without a caller naming a path.
pub fn remember_certificate(path: &Path) {
    let shown = path.display().to_string();
    let mark = certificate_marks().join(hex::encode(Sha256::digest(shown.as_bytes())));
    let kept =
        std::fs::create_dir_all(certificate_marks()).and_then(|_| std::fs::write(&mark, &shown));
    if let Err(e) = kept {
        tracing::warn!(error = %e, "the certificate's place was not remembered");
    }
}

/// When each certificate that host states keep on this host, or certbot
/// does, runs out. The certificate is public; its key is not touched.
async fn certificates() -> Result<Value, String> {
    let entries = |dir: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .map(|d| d.flatten().map(|e| e.path()).collect())
            .unwrap_or_default()
    };
    let mut paths: BTreeSet<PathBuf> = entries(&certificate_marks())
        .iter()
        .filter_map(|mark| std::fs::read_to_string(mark).ok())
        .map(PathBuf::from)
        .collect();
    paths.extend(
        entries(Path::new("/etc/letsencrypt/live"))
            .into_iter()
            .map(|d| d.join("cert.pem"))
            .filter(|p| p.is_file()),
    );
    let mut rows = Vec::new();
    for path in paths.iter().take(MAX_EACH) {
        let shown = path.display().to_string();
        let end = printed(&["openssl", "x509", "-in", &shown, "-noout", "-enddate"]).await;
        rows.push(match end.as_deref().map(expiry_from) {
            Ok(Some(at)) => json!({ "path": shown, "expires_at": at }),
            _ => json!({ "path": shown, "error": "its expiry could not be read" }),
        });
    }
    let mut answer = listed(rows);
    answer["left_out"] = json!(paths.len().saturating_sub(MAX_EACH));
    Ok(answer)
}

pub(super) fn expiry_from(enddate: &str) -> Option<String> {
    let text = enddate.trim().strip_prefix("notAfter=")?;
    let text = text.strip_suffix(" GMT")?;
    chrono::NaiveDateTime::parse_from_str(text, "%b %e %H:%M:%S %Y")
        .ok()
        .map(|at| at.and_utc().to_rfc3339())
}

async fn clock() -> Result<Value, String> {
    let shown = printed(&[
        "timedatectl",
        "show",
        "--property=NTPSynchronized,NTP,Timezone",
    ])
    .await?;
    let of = |key: &str| {
        shown
            .lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
    };
    Ok(json!({
        "now": Utc::now().to_rfc3339(),
        "timezone": of("Timezone"),
        "kept_in_time": of("NTP").map(|v| v == "yes"),
        "in_time": of("NTPSynchronized").map(|v| v == "yes"),
    }))
}

/// When packages last changed, by the times of the package manager's own
/// files; none of them is opened.
fn packages() -> Value {
    let changed = |path: &str| {
        std::fs::metadata(path)
            .and_then(|m| m.modified())
            .ok()
            .map(|at| DateTime::<Utc>::from(at).to_rfc3339())
    };
    json!({
        "installed_at": changed("/var/lib/dpkg/status"),
        "lists_updated_at": changed("/var/lib/apt/periodic/update-success-stamp"),
        "restart_required": Path::new("/run/reboot-required").exists(),
    })
}

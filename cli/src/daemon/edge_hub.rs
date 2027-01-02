// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Hub and spoke (ADR-157 D10): a hub edge reaches a spoke over SSH.
//!
//! An edge daemon whose configuration declares `ssh-hub` is a hub. For
//! `ssh.host.apply` it opens one SSH session to the spoke and, inside it:
//!
//! 1. checks the spoke's architecture is the hub's own;
//! 2. ships its own executable to a private temporary directory on the
//!    spoke, so the spoke runs the *same* resource implementations as
//!    `host.apply` (the way Ansible ships its modules);
//! 3. runs `aegis edge host-apply` there with the state on standard input
//!    (`sudo -n` for a user other than `root`), reading back its report;
//! 4. removes the directory, whatever happened before.
//!
//! Trust, as the record decides it:
//!
//! - **Host keys:** the spoke's host key is pinned in its registration and
//!   arrives with the command. A presented key that differs, or a
//!   certificate, is refused before authentication, and nothing runs.
//! - **Keys:** the private key arrives inside the sealed command, read by
//!   the orchestrator from the tenant's store for this run. It is decoded in
//!   memory, never written to disk, never logged, and dropped with the
//!   session.
//! - **Audit:** every session is returned in the tool's result as
//!   `ssh_session`: hub, spoke, address, user, the host key presented, and
//!   each command with its exit status. Standard input (the state, which may
//!   carry secrets) is never recorded. The orchestrator keeps the result in
//!   the run's sealed record.
//!
//! For `ssh.host.run` (ADR-157 clause 29) the same session runs `aegis edge
//! host-run` with a command or a checkout on standard input, and holds that
//! input open while it runs: its end tells the spoke that the caller went
//! away. See [`run_on_spoke`].

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use russh::client;
use russh::keys::{HashAlg, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate};
use russh::ChannelMsg;
use serde_json::{json, Value};
use tokio::sync::{watch, Mutex};
use tokio::time::Instant;

use aegis_orchestrator_core::domain::secrets::SensitiveString;

use super::bounded_output::{LastLines, Whole};

/// The capability a hub's configuration declares, advertised among its
/// local tools.
pub const SSH_HUB: &str = "ssh-hub";

/// The longest one command on a spoke may take (a package install, an image
/// pull in a pod resource).
const COMMAND_DEADLINE: Duration = Duration::from_secs(600);
const CONNECT_DEADLINE: Duration = Duration::from_secs(20);
/// The longest a whole read of facts on a spoke may take up to its answer:
/// signing in, copying the executable, reading. A hub runs one command at a
/// time, so a read that hangs would hold back the next one.
const FACTS_DEADLINE: Duration = Duration::from_secs(45);
/// The longest removing the copy may take after it.
const FACTS_REMOVAL: Duration = Duration::from_secs(10);
// The orchestrator waits 60 seconds for a read. A hub still busy with it then
// would let reads pile up.
const _: () = assert!(FACTS_DEADLINE.as_secs() + FACTS_REMOVAL.as_secs() < 60);
/// How much sooner than its session a command on a spoke must end, so that
/// its answer is read before the session's time is over.
const RUN_ANSWER: Duration = Duration::from_secs(5);

/// How a hub reaches one spoke, from the `spoke` argument the orchestrator
/// sends. Prints without its key.
pub struct SpokeAccess {
    pub id: String,
    pub name: String,
    pub address: String,
    pub port: u16,
    pub user: String,
    pub host_key: PublicKey,
    pub private_key: SensitiveString,
    /// The enrolled daemon this host runs, when it runs one.
    pub daemon: Option<String>,
}

impl std::fmt::Debug for SpokeAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpokeAccess")
            .field("name", &self.name)
            .field("address", &self.address)
            .field("port", &self.port)
            .field("user", &self.user)
            .finish_non_exhaustive()
    }
}

impl SpokeAccess {
    pub fn from_args(v: &Value) -> Result<Self, String> {
        let s = |k: &str| {
            v.get(k)
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| format!("spoke.{k} is missing"))
        };
        let host_key = s("host_key")?;
        if host_key.trim().is_empty() {
            return Err("the spoke has no pinned host key; a hub refuses an unpinned host".into());
        }
        let host_key = PublicKey::from_openssh(host_key.trim())
            .map_err(|e| format!("spoke.host_key is not a public key: {e}"))?;
        let user = s("user")?;
        if user.is_empty() || user.starts_with('-') {
            return Err("spoke.user is not a user name".into());
        }
        let port = v
            .get("port")
            .and_then(Value::as_f64)
            .map(|p| p as u16)
            .unwrap_or(22);
        Ok(Self {
            id: s("id").unwrap_or_default(),
            name: s("name")?,
            address: s("address")?,
            port,
            user,
            host_key,
            private_key: SensitiveString::new(s("private_key")?),
            daemon: s("daemon").ok().filter(|d| !d.is_empty()),
        })
    }
}

/// One command run on a spoke, as the session record keeps it.
#[derive(Debug, Clone)]
struct CommandRecord {
    command: String,
    exit_status: Option<u32>,
}

/// The session record: who reached whom, on which key, and what ran.
struct Session {
    hub: String,
    spoke_name: String,
    spoke_id: String,
    address: String,
    user: String,
    presented_host_key: Arc<Mutex<Option<String>>>,
    commands: Vec<CommandRecord>,
    /// When what the session does now must have ended. Without it, each
    /// command has [`COMMAND_DEADLINE`].
    until: Option<Instant>,
}

impl Session {
    /// The time the next step has.
    fn left(&self) -> Duration {
        self.until.map_or(COMMAND_DEADLINE, |until| {
            until.saturating_duration_since(Instant::now())
        })
    }

    async fn record(&self, error: Option<&str>) -> Value {
        json!({
            "hub": self.hub,
            "spoke": self.spoke_name,
            "spoke_id": self.spoke_id,
            "address": self.address,
            "user": self.user,
            "host_key": *self.presented_host_key.lock().await,
            "commands": self.commands.iter().map(|c| json!({
                "command": c.command,
                "exit_status": c.exit_status,
            })).collect::<Vec<_>>(),
            "error": error,
        })
    }
}

/// The client side of the session: accepts only the pinned host key.
struct Pinned {
    pinned: PublicKey,
    presented: Arc<Mutex<Option<String>>>,
}

impl client::Handler for Pinned {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        match key {
            PublicKeyOrCertificate::PublicKey { key, .. } => {
                *self.presented.lock().await = Some(format!(
                    "{} {}",
                    key.algorithm(),
                    key.fingerprint(HashAlg::Sha256)
                ));
                Ok(key.key_data() == self.pinned.key_data())
            }
            // A certificate is not the key that was pinned.
            PublicKeyOrCertificate::Certificate(_) => Ok(false),
        }
    }
}

/// The output of one command. The spoke, another machine, may send any amount
/// of it.
struct Output {
    exit_status: Option<u32>,
    /// All of it, or a sentence that it was too much to read.
    stdout: Result<Vec<u8>, String>,
    /// Its last lines.
    stderr: String,
}

impl Output {
    fn answer(&self) -> Result<&[u8], String> {
        self.stdout.as_deref().map_err(String::clone)
    }
}

async fn exec(
    handle: &client::Handle<Pinned>,
    session: &mut Session,
    command: &str,
    stdin: Option<&[u8]>,
) -> Result<Output, String> {
    let who = format!("spoke {}", session.spoke_name);
    let run = async {
        let mut channel = handle
            .channel_open_session()
            .await
            .map_err(|e| format!("open a channel: {e}"))?;
        channel
            .exec(true, command)
            .await
            .map_err(|e| format!("exec: {e}"))?;
        if let Some(bytes) = stdin {
            channel
                .data(bytes)
                .await
                .map_err(|e| format!("send standard input: {e}"))?;
        }
        channel.eof().await.map_err(|e| format!("eof: {e}"))?;
        let (mut stdout, mut stderr) = (Whole::default(), LastLines::default());
        let mut ended = None;
        while let Some(msg) = channel.wait().await {
            match msg {
                ChannelMsg::Data { data } => stdout.take(&data),
                ChannelMsg::ExtendedData { data, .. } => stderr.take(&data),
                ChannelMsg::ExitStatus { exit_status } => ended = Some(exit_status),
                _ => {}
            }
        }
        Ok::<_, String>(Output {
            exit_status: ended,
            stdout: stdout.finish(&who),
            stderr: stderr.finish(),
        })
    };
    let time = session.left();
    let result = tokio::time::timeout(time, run)
        .await
        .unwrap_or_else(|_| Err(format!("{command:?} exceeded the {time:.0?} it had")));
    session.commands.push(CommandRecord {
        command: command.to_string(),
        exit_status: result.as_ref().ok().and_then(|o| o.exit_status),
    });
    result
}

/// [`exec`] for a command that reads `stdin` and then runs for as long as
/// its standard input stays open: the input is ended only when `gone` says
/// that the caller went away, and the command is then waited for.
async fn exec_until(
    handle: &client::Handle<Pinned>,
    session: &mut Session,
    command: &str,
    stdin: &[u8],
    gone: &watch::Receiver<()>,
) -> Result<Output, String> {
    let who = format!("spoke {}", session.spoke_name);
    let mut gone = gone.clone();
    let run = async {
        let mut channel = handle
            .channel_open_session()
            .await
            .map_err(|e| format!("open a channel: {e}"))?;
        channel
            .exec(true, command)
            .await
            .map_err(|e| format!("exec: {e}"))?;
        channel
            .data(stdin)
            .await
            .map_err(|e| format!("send standard input: {e}"))?;
        let (mut stdout, mut stderr) = (Whole::default(), LastLines::default());
        let mut ended = None;
        let mut told = false;
        loop {
            tokio::select! {
                msg = channel.wait() => match msg {
                    Some(ChannelMsg::Data { data }) => stdout.take(&data),
                    Some(ChannelMsg::ExtendedData { data, .. }) => stderr.take(&data),
                    Some(ChannelMsg::ExitStatus { exit_status }) => ended = Some(exit_status),
                    Some(_) => {}
                    None => break,
                },
                // The sender is only ever dropped: that is the word.
                _ = gone.changed(), if !told => {
                    told = true;
                    let _ = channel.eof().await;
                }
            }
        }
        Ok::<_, String>(Output {
            exit_status: ended,
            stdout: stdout.finish(&who),
            stderr: stderr.finish(),
        })
    };
    let time = session.left();
    let result = tokio::time::timeout(time, run)
        .await
        .unwrap_or_else(|_| Err(format!("{command:?} exceeded the {time:.0?} it had")));
    session.commands.push(CommandRecord {
        command: command.to_string(),
        exit_status: result.as_ref().ok().and_then(|o| o.exit_status),
    });
    result
}

fn ok_status(o: &Output) -> bool {
    o.exit_status == Some(0)
}

fn tail(text: &str) -> String {
    let s = text.trim();
    let start = s.len().saturating_sub(400);
    let start = (start..=s.len())
        .find(|i| s.is_char_boundary(*i))
        .unwrap_or(s.len());
    s[start..].to_string()
}

/// The failed report of an apply that never reached the resources.
fn refused(message: String, record: Value) -> Value {
    json!({
        "changed": 0,
        "failed": 1,
        "resources": [{ "id": "ssh", "kind": "ssh", "status": "failed", "diff": message }],
        "ssh_session": record,
    })
}

/// Open a session to `spoke`, pinned and authenticated with its key.
async fn connect(
    spoke: &SpokeAccess,
    presented: Arc<Mutex<Option<String>>>,
) -> Result<client::Handle<Pinned>, String> {
    let config = Arc::new(client::Config {
        inactivity_timeout: Some(COMMAND_DEADLINE),
        ..Default::default()
    });
    let handler = Pinned {
        pinned: spoke.host_key.clone(),
        presented,
    };
    let mut handle = tokio::time::timeout(
        CONNECT_DEADLINE,
        client::connect(config, (spoke.address.as_str(), spoke.port), handler),
    )
    .await
    .map_err(|_| format!("{}:{} did not answer", spoke.address, spoke.port))?
    .map_err(|e| match e {
        russh::Error::UnknownKey => format!(
            "the host key {} presented does not match the key pinned for spoke {}; refused",
            spoke.address, spoke.name
        ),
        other => format!("connect to {}:{}: {other}", spoke.address, spoke.port),
    })?;
    let key = russh::keys::decode_secret_key(spoke.private_key.expose(), None)
        .map_err(|_| format!("the SSH key for spoke {} is not a private key", spoke.name))?;
    let hash = handle
        .best_supported_rsa_hash()
        .await
        .map_err(|e| format!("negotiate: {e}"))?
        .flatten();
    let auth = handle
        .authenticate_publickey(
            spoke.user.clone(),
            PrivateKeyWithHashAlg::new(Arc::new(key), hash),
        )
        .await
        .map_err(|e| format!("authenticate: {e}"))?;
    if !auth.success() {
        return Err(format!(
            "spoke {} refused the key for user {}",
            spoke.name, spoke.user
        ));
    }
    Ok(handle)
}

/// What a session does on a spoke, with an executable it ships there.
enum Operation<'a> {
    /// `host.apply`'s resources: `aegis edge host-apply`, the state on
    /// standard input.
    Apply { state: &'a Value, check: bool },
    /// `host.facts`: `aegis edge host-facts`, what is asked on standard
    /// input, all of it up to the answer within `time`.
    Facts { asked: &'a Value, time: Duration },
    /// Install the shipped release as the spoke's edge daemon: `aegis edge
    /// install-host`, an enrollment token (or nothing) on standard input,
    /// with `--ssh-hub` when the spoke is to come up a hub.
    Install {
        sha256: &'a str,
        token: Option<&'a SensitiveString>,
        ssh_hub: bool,
    },
    /// A command or a checkout: `aegis edge host-run`, what is asked on
    /// standard input, which stays open until `gone` says that the caller
    /// went away.
    Run {
        asked: &'a Value,
        gone: &'a watch::Receiver<()>,
    },
}

/// The architecture an ELF executable was built for, as `uname -m` names
/// it; `None` for anything else (a script has no architecture).
fn elf_arch(bytes: &[u8]) -> Option<&'static str> {
    if bytes.get(..4) != Some(b"\x7fELF") {
        return None;
    }
    match bytes.get(18..20).map(|m| u16::from_le_bytes([m[0], m[1]])) {
        Some(0x3e) => Some("x86_64"),
        Some(0xb7) => Some("aarch64"),
        Some(0xf3) => Some("riscv64"),
        _ => Some("unknown"),
    }
}

/// Apply `state` (or plan it, with `check`) on `spoke` from hub `hub`,
/// shipping `payload` (the hub's own executable) for the apply and removing
/// it after. The report is `host.apply`'s, with the session's record as
/// `ssh_session`.
pub async fn apply_on_spoke(
    hub: &str,
    spoke: &SpokeAccess,
    payload: &Path,
    state: &Value,
    check: bool,
) -> Value {
    let bytes = match tokio::fs::read(payload).await {
        Ok(b) => b,
        Err(e) => {
            return refused(
                format!("read this hub's executable {}: {e}", payload.display()),
                Value::Null,
            )
        }
    };
    on_spoke(hub, spoke, &bytes, Operation::Apply { state, check }).await
}

/// Read the facts `asked` for on `spoke` from hub `hub`, shipping `payload`
/// (the hub's own executable) for the read and removing it after. The answer
/// is `host.facts`', with the session's record as `ssh_session`.
pub async fn facts_on_spoke(
    hub: &str,
    spoke: &SpokeAccess,
    payload: &Path,
    asked: &Value,
) -> Value {
    let bytes = match tokio::fs::read(payload).await {
        Ok(b) => b,
        Err(e) => {
            return refused(
                format!("read this hub's executable {}: {e}", payload.display()),
                Value::Null,
            )
        }
    };
    let op = Operation::Facts {
        asked,
        time: FACTS_DEADLINE,
    };
    on_spoke(hub, spoke, &bytes, op).await
}

/// Install `release` (its bytes, whose SHA-256 is `sha256`) as `spoke`'s edge
/// daemon from hub `hub`, enrolling it with `token` when the spoke is not
/// yet enrolled (bootstrap), and declaring it a hub with `ssh_hub`. The
/// report carries `install`, the spoke's own account of what changed and its
/// node id, and `ssh_session`.
pub async fn install_on_spoke(
    hub: &str,
    spoke: &SpokeAccess,
    release: &[u8],
    sha256: &str,
    token: Option<&SensitiveString>,
    ssh_hub: bool,
) -> Value {
    let op = Operation::Install {
        sha256,
        token,
        ssh_hub,
    };
    on_spoke(hub, spoke, release, op).await
}

/// Run what `asked` names, a command or a checkout with its arguments, on
/// `spoke` from hub `hub`, shipping `payload` (the hub's own executable) for
/// it and removing it after, all within `time`. Answers what the spoke
/// printed last, or why there is no answer, and the session's record.
///
/// The session runs beside its caller. When the caller is dropped before the
/// answer, as a cancelled command's is, the spoke is told by the end of the
/// command's standard input, and what was shipped is still removed.
pub async fn run_on_spoke(
    hub: &str,
    spoke: SpokeAccess,
    payload: &Path,
    asked: Value,
    time: Duration,
) -> (Result<Value, String>, Value) {
    let bytes = match tokio::fs::read(payload).await {
        Ok(b) => b,
        Err(e) => {
            let why = format!("read this hub's executable {}: {e}", payload.display());
            return (Err(why), Value::Null);
        }
    };
    let hub = hub.to_string();
    // Dropped with this call, which is how the session learns of it.
    let (here, gone) = watch::channel(());
    let session = tokio::spawn(async move {
        let op = Operation::Run {
            asked: &asked,
            gone: &gone,
        };
        session_on_spoke(&hub, &spoke, &bytes, op, time).await
    });
    let answered = session.await;
    drop(here);
    answered.unwrap_or_else(|e| {
        let why = format!("the session with the spoke broke off: {e}");
        (Err(why), Value::Null)
    })
}

/// One session for `op` on `spoke`, all of it up to the answer within `time`
/// less the time removing the copy may take. Answers what the operation
/// answered and the session's record.
async fn session_on_spoke(
    hub: &str,
    spoke: &SpokeAccess,
    payload: &[u8],
    op: Operation<'_>,
    time: Duration,
) -> (Result<Value, String>, Value) {
    let presented = Arc::new(Mutex::new(None));
    let mut session = Session {
        hub: hub.to_string(),
        spoke_name: spoke.name.clone(),
        spoke_id: spoke.id.clone(),
        address: spoke.address.clone(),
        user: spoke.user.clone(),
        presented_host_key: presented.clone(),
        commands: Vec::new(),
        until: Some(Instant::now() + time.saturating_sub(FACTS_REMOVAL)),
    };
    let connected = tokio::time::timeout(session.left(), connect(spoke, presented))
        .await
        .unwrap_or_else(|_| Err(format!("{}:{} did not answer", spoke.address, spoke.port)));
    let handle = match connected {
        Ok(h) => h,
        Err(e) => {
            let record = session.record(Some(&e)).await;
            return (Err(e), record);
        }
    };
    let result = run_on(&handle, &mut session, spoke, payload, &op).await;
    let _ = tokio::time::timeout(
        session.left(),
        handle.disconnect(russh::Disconnect::ByApplication, "", "en"),
    )
    .await;
    let record = session
        .record(result.as_ref().err().map(String::as_str))
        .await;
    (result, record)
}

async fn on_spoke(hub: &str, spoke: &SpokeAccess, payload: &[u8], op: Operation<'_>) -> Value {
    let presented = Arc::new(Mutex::new(None));
    let mut session = Session {
        hub: hub.to_string(),
        spoke_name: spoke.name.clone(),
        spoke_id: spoke.id.clone(),
        address: spoke.address.clone(),
        user: spoke.user.clone(),
        presented_host_key: presented.clone(),
        commands: Vec::new(),
        until: match op {
            Operation::Facts { time, .. } => Some(Instant::now() + time),
            _ => None,
        },
    };
    let connected = tokio::time::timeout(session.left(), connect(spoke, presented))
        .await
        .unwrap_or_else(|_| Err(format!("{}:{} did not answer", spoke.address, spoke.port)));
    let handle = match connected {
        Ok(h) => h,
        Err(e) => {
            let record = session.record(Some(&e)).await;
            return refused(e, record);
        }
    };
    let result = run_on(&handle, &mut session, spoke, payload, &op).await;
    let _ = tokio::time::timeout(
        session.left(),
        handle.disconnect(russh::Disconnect::ByApplication, "", "en"),
    )
    .await;
    match result {
        Ok(mut report) => {
            report["ssh_session"] = session.record(None).await;
            report
        }
        Err(e) => {
            let record = session.record(Some(&e)).await;
            refused(e, record)
        }
    }
}

async fn run_on(
    handle: &client::Handle<Pinned>,
    session: &mut Session,
    spoke: &SpokeAccess,
    payload: &[u8],
    op: &Operation<'_>,
) -> Result<Value, String> {
    let arch = exec(handle, session, "uname -m", None).await?;
    if !ok_status(&arch) {
        return Err(format!("uname failed on spoke {}", spoke.name));
    }
    let theirs = String::from_utf8_lossy(arch.answer()?).trim().to_string();
    if let Some(built_for) = elf_arch(payload) {
        if built_for != theirs {
            return Err(format!(
                "spoke {} is {theirs:?} and the executable is built for {built_for:?}",
                spoke.name
            ));
        }
    }
    // Named here, so that it can be removed when the answer to making it does
    // not arrive. `mkdir` refuses a name that is taken.
    let dir = format!("/tmp/aegis-hub.{}", uuid::Uuid::new_v4().simple());
    let done = match exec(handle, session, &format!("mkdir -m 700 {dir}"), None).await {
        Ok(made) if !ok_status(&made) => {
            return Err(format!(
                "could not make a private directory: {}",
                tail(&made.stderr)
            ))
        }
        Ok(_) => ship_and_run(handle, session, spoke, payload, &dir, op).await,
        Err(e) => Err(e),
    };
    // Removed whatever happened: nothing shipped stays on the spoke.
    if session.until.is_some() {
        session.until = Some(Instant::now() + FACTS_REMOVAL);
    }
    let removed = exec(handle, session, &format!("rm -rf {dir}"), None).await;
    let report = done?;
    match removed {
        Ok(o) if ok_status(&o) => Ok(report),
        Ok(o) => Err(format!("{dir} was not removed: {}", tail(&o.stderr))),
        Err(e) => Err(format!("{dir} was not removed: {e}")),
    }
}

/// What `command`, which may have changed the spoke, answered there.
fn answer_of<'a>(command: &str, ran: &'a Output) -> Result<&'a [u8], String> {
    ran.answer().map_err(|e| {
        format!(
            "{e}; {command} ended there (exit {:?}), and what it did is not known",
            ran.exit_status
        )
    })
}

/// The last non-empty line of `stdout` as JSON: the report a command
/// prints last, after anything a logger wrote.
fn last_json(stdout: &[u8]) -> Option<Value> {
    let text = String::from_utf8_lossy(stdout);
    let last = text.lines().rev().find(|l| !l.trim().is_empty())?;
    serde_json::from_str(last).ok()
}

async fn ship_and_run(
    handle: &client::Handle<Pinned>,
    session: &mut Session,
    spoke: &SpokeAccess,
    payload: &[u8],
    dir: &str,
    op: &Operation<'_>,
) -> Result<Value, String> {
    let shipped = exec(
        handle,
        session,
        &format!("cat > {dir}/aegis && chmod 700 {dir}/aegis"),
        Some(payload),
    )
    .await?;
    if !ok_status(&shipped) {
        return Err(format!(
            "could not ship the executable: {}",
            tail(&shipped.stderr)
        ));
    }
    let sudo = if spoke.user == "root" { "" } else { "sudo -n " };
    match op {
        Operation::Apply { state, check } => {
            let flag = if *check { " --check" } else { "" };
            let input = serde_json::to_vec(state).map_err(|e| e.to_string())?;
            let ran = exec(
                handle,
                session,
                &format!("{sudo}{dir}/aegis --log-level error edge host-apply{flag}"),
                Some(&input),
            )
            .await?;
            last_json(answer_of("host-apply", &ran)?).ok_or_else(|| {
                format!(
                    "host-apply on spoke {} answered no report (exit {:?}): {}",
                    spoke.name,
                    ran.exit_status,
                    tail(&ran.stderr)
                )
            })
        }
        Operation::Facts { asked, .. } => {
            let ran = exec(
                handle,
                session,
                &format!("{sudo}{dir}/aegis --log-level error edge host-facts"),
                Some(asked.to_string().as_bytes()),
            )
            .await?;
            last_json(ran.answer()?)
                .filter(|_| ok_status(&ran))
                .ok_or_else(|| {
                    format!(
                        "host-facts on spoke {} answered nothing (exit {:?}): {}",
                        spoke.name,
                        ran.exit_status,
                        tail(&ran.stderr)
                    )
                })
        }
        Operation::Install {
            sha256,
            token,
            ssh_hub,
        } => {
            // What arrived is what was released.
            let sum = exec(handle, session, &format!("sha256sum {dir}/aegis"), None).await?;
            let arrived = String::from_utf8_lossy(sum.answer()?)
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_string();
            if !ok_status(&sum) || !arrived.eq_ignore_ascii_case(sha256) {
                return Err(format!(
                    "the executable on spoke {} has SHA-256 {arrived:?}, not the release's {sha256}",
                    spoke.name
                ));
            }
            let input = token
                .map(|t| format!("{}\n", t.expose()))
                .unwrap_or_default();
            let ran = exec(
                handle,
                session,
                &format!(
                    "{sudo}{dir}/aegis --log-level error edge install-host{}",
                    if *ssh_hub { " --ssh-hub" } else { "" }
                ),
                Some(input.as_bytes()),
            )
            .await?;
            let install = last_json(answer_of("install-host", &ran)?)
                .filter(|_| ok_status(&ran))
                .ok_or_else(|| {
                    format!(
                        "install-host on spoke {} failed (exit {:?}): {}",
                        spoke.name,
                        ran.exit_status,
                        tail(&ran.stderr)
                    )
                })?;
            let changed = ["installed", "enrolled", "host_admin_declared", "restarted"]
                .iter()
                .any(|k| install[k] == true);
            Ok(json!({
                "changed": u8::from(changed),
                "failed": 0,
                "resources": [{
                    "id": "edge-daemon",
                    "kind": "edge_daemon",
                    "status": if changed { "changed" } else { "ok" },
                    "diff": format!("release {sha256}"),
                }],
                "install": install,
            }))
        }
        Operation::Run { asked, gone } => {
            let Some(limit) = session
                .left()
                .checked_sub(RUN_ANSWER)
                .map(|left| left.as_secs())
                .filter(|secs| *secs > 0)
            else {
                return Err(format!(
                    "no time was left to run it on spoke {}: nothing was run there",
                    spoke.name
                ));
            };
            let mut asked = match asked {
                Value::Object(asked) => asked.clone(),
                _ => return Err("what is asked of the spoke is not an object".to_string()),
            };
            asked.insert("deadline_secs".to_string(), limit.into());
            // One line: what follows it on standard input is only its end.
            let mut input = serde_json::to_vec(&asked).map_err(|e| e.to_string())?;
            input.push(b'\n');
            let ran = exec_until(
                handle,
                session,
                &format!("{sudo}{dir}/aegis --log-level error edge host-run"),
                &input,
                gone,
            )
            .await?;
            last_json(answer_of("host-run", &ran)?).ok_or_else(|| {
                format!(
                    "host-run on spoke {} answered nothing (exit {:?}), and what it did is not known: {}",
                    spoke.name,
                    ran.exit_status,
                    tail(&ran.stderr)
                )
            })
        }
    }
}

/// The most bytes of a release that are read: this hub holds it in memory,
/// and what it is shows only when all of it was read.
const RELEASE_MOST: u64 = 512 * 1024 * 1024;
/// How long fetching a release may take, from the call to its last byte.
const RELEASE_TIME: Duration = Duration::from_secs(600);

/// Fetch a release's executable and check it is the release: its SHA-256
/// must be `sha256`. Nothing is shipped otherwise.
pub async fn fetch_release(url: &str, sha256: &str) -> Result<Vec<u8>, String> {
    if !url.starts_with("https://") {
        return Err(format!("release url {url:?} must be https"));
    }
    let resp = reqwest::Client::builder()
        .https_only(true)
        .timeout(RELEASE_TIME)
        .build()
        .map_err(|e| format!("http client: {e}"))?
        .get(url)
        .send()
        .await
        .map_err(|e| format!("fetch {url}: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("fetch {url}: {}", resp.status()));
    }
    let bytes = read_within(resp, RELEASE_MOST)
        .await
        .map_err(|e| format!("fetch {url}: {e}"))?;
    verify_release(bytes, sha256).map_err(|e| format!("the release at {url} {e}"))
}

/// The body of `resp`, of at most `most` bytes: refused by the length it
/// announces, or at the piece that passes `most`.
async fn read_within(mut resp: reqwest::Response, most: u64) -> Result<Vec<u8>, String> {
    let too_much = || {
        let most = most / (1024 * 1024);
        format!("it has more than {most} MiB, so it was not read")
    };
    if resp.content_length().is_some_and(|bytes| bytes > most) {
        return Err(too_much());
    }
    let mut body = Vec::new();
    while let Some(piece) = resp.chunk().await.map_err(|e| e.to_string())? {
        if (body.len() + piece.len()) as u64 > most {
            return Err(too_much());
        }
        body.extend_from_slice(&piece);
    }
    Ok(body)
}

/// `bytes` when their SHA-256 is `sha256`.
pub fn verify_release(bytes: Vec<u8>, sha256: &str) -> Result<Vec<u8>, String> {
    use sha2::{Digest, Sha256};
    let got = hex::encode(Sha256::digest(&bytes));
    if got.eq_ignore_ascii_case(sha256) {
        Ok(bytes)
    } else {
        Err(format!("has SHA-256 {got}, not {sha256}; refused"))
    }
}

#[cfg(test)]
pub(crate) mod test_spoke {
    //! An SSH server double that stands in for a spoke: it runs each exec
    //! request with `sh -c` on this machine, under the test's control.

    use std::collections::HashMap;
    use std::process::Stdio;
    use std::sync::Arc;

    use russh::keys::ssh_key::private::{Ed25519Keypair, KeypairData};
    use russh::keys::{PrivateKey, PublicKey};
    use russh::server::{self, Auth, Msg, Session};
    use russh::{Channel, ChannelId};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::process::ChildStdin;
    use tokio::sync::Mutex;

    pub fn key(seed: u8) -> PrivateKey {
        PrivateKey::new(
            KeypairData::Ed25519(Ed25519Keypair::from_seed(&[seed; 32])),
            "",
        )
        .unwrap()
    }

    pub fn public_line(k: &PrivateKey) -> String {
        k.public_key().to_openssh().unwrap()
    }

    /// Every command the double ran, in order.
    pub type Ran = Arc<Mutex<Vec<String>>>;

    #[derive(Clone)]
    struct Spoke {
        client: PublicKey,
        ran: Ran,
        stdins: Arc<Mutex<HashMap<ChannelId, ChildStdin>>>,
        /// The seconds it waits before each command.
        slow: u8,
    }

    impl server::Handler for Spoke {
        type Error = russh::Error;

        async fn auth_publickey(
            &mut self,
            _user: &str,
            key: server::VerifiedPublicKey<'_>,
        ) -> Result<Auth, Self::Error> {
            Ok(if key.public_key.key_data() == self.client.key_data() {
                Auth::Accept
            } else {
                Auth::reject()
            })
        }

        async fn channel_open_session(
            &mut self,
            _channel: Channel<Msg>,
            reply: server::ChannelOpenHandle,
            _session: &mut Session,
        ) -> Result<(), Self::Error> {
            reply.accept().await;
            Ok(())
        }

        async fn exec_request(
            &mut self,
            channel: ChannelId,
            data: &[u8],
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            let command = String::from_utf8_lossy(data).into_owned();
            self.ran.lock().await.push(command.clone());
            session.channel_success(channel)?;
            let mut child = tokio::process::Command::new("sh")
                .arg("-c")
                .arg(format!("sleep {}; {command}", self.slow))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(russh::Error::IO)?;
            self.stdins
                .lock()
                .await
                .insert(channel, child.stdin.take().unwrap());
            let handle = session.handle();
            tokio::spawn(async move {
                let mut out = Vec::new();
                let mut err = Vec::new();
                let mut so = child.stdout.take().unwrap();
                let mut se = child.stderr.take().unwrap();
                let _ = tokio::join!(so.read_to_end(&mut out), se.read_to_end(&mut err));
                let status = child.wait().await.ok().and_then(|s| s.code()).unwrap_or(1);
                if !out.is_empty() {
                    let _ = handle.data(channel, out).await;
                }
                if !err.is_empty() {
                    let _ = handle.extended_data(channel, 1, err).await;
                }
                let _ = handle.exit_status_request(channel, status as u32).await;
                let _ = handle.eof(channel).await;
                let _ = handle.close(channel).await;
            });
            Ok(())
        }

        async fn data(
            &mut self,
            channel: ChannelId,
            data: &[u8],
            _session: &mut Session,
        ) -> Result<(), Self::Error> {
            if let Some(stdin) = self.stdins.lock().await.get_mut(&channel) {
                let _ = stdin.write_all(data).await;
            }
            Ok(())
        }

        async fn channel_eof(
            &mut self,
            channel: ChannelId,
            _session: &mut Session,
        ) -> Result<(), Self::Error> {
            self.stdins.lock().await.remove(&channel);
            Ok(())
        }
    }

    /// Start a spoke double presenting `host_key` and accepting `client`.
    /// Answers its port and the commands it runs.
    pub async fn start(host_key: PrivateKey, client: PublicKey) -> (u16, Ran) {
        start_slow(host_key, client, 0).await
    }

    /// [`start`], each command `slow` seconds late.
    pub async fn start_slow(host_key: PrivateKey, client: PublicKey, slow: u8) -> (u16, Ran) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let config = Arc::new(server::Config {
            keys: vec![host_key],
            auth_rejection_time: std::time::Duration::from_millis(0),
            auth_rejection_time_initial: Some(std::time::Duration::from_millis(0)),
            ..Default::default()
        });
        let ran: Ran = Arc::default();
        let spoke = Spoke {
            client,
            ran: ran.clone(),
            stdins: Arc::default(),
            slow,
        };
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let config = config.clone();
                let handler = spoke.clone();
                tokio::spawn(async move {
                    if let Ok(running) = server::run_stream(config, stream, handler).await {
                        let _ = running.await;
                    }
                });
            }
        });
        (port, ran)
    }
}

#[cfg(test)]
mod tests {
    use super::test_spoke::{self, key, public_line};
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A stand-in for the hub's executable: answers `edge host-apply` with a
    /// report naming the state's first resource and the mode, and records
    /// the state it was given beside itself.
    fn payload(dir: &Path) -> std::path::PathBuf {
        let p = dir.join("aegis-payload");
        std::fs::write(
            &p,
            "#!/bin/sh\nstate=$(cat)\ncase \"$*\" in \"--log-level error edge host-apply\"*) ;; *) exit 9 ;; esac\n\
             check=false; [ \"$5\" = \"--check\" ] && check=true\n\
             printf '{\"check\":%s,\"changed\":1,\"failed\":0,\"resources\":[{\"id\":\"motd\",\"status\":\"changed\",\"diff\":\"%s bytes of state\"}]}' \"$check\" \"${#state}\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    fn access(port: u16, host_key_line: &str, client: &russh::keys::PrivateKey) -> SpokeAccess {
        SpokeAccess::from_args(&json!({
            "id": "spoke-1",
            "name": "appliance-1",
            "address": "127.0.0.1",
            "port": port,
            "user": "root",
            "host_key": host_key_line,
            "private_key": client.to_openssh(russh::keys::ssh_key::LineEnding::LF).unwrap().to_string(),
        }))
        .unwrap()
    }

    fn state() -> Value {
        json!({ "resources": [{ "id": "motd", "kind": "file", "path": "/etc/motd", "content": "hi\n" }] })
    }

    #[tokio::test]
    async fn a_hub_applies_on_a_spoke_shipping_the_executable_and_removing_it_after() {
        let (host, client) = (key(1), key(2));
        let (port, ran) = test_spoke::start(host.clone(), client.public_key().clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let spoke = access(port, &public_line(&host), &client);

        let report = apply_on_spoke("hub-1", &spoke, &payload(dir.path()), &state(), true).await;

        assert_eq!(report["failed"], 0, "{report}");
        assert_eq!(
            report["check"], true,
            "check mode reaches the spoke: {report}"
        );
        assert_eq!(report["resources"][0]["id"], "motd");
        let session = &report["ssh_session"];
        assert_eq!(session["hub"], "hub-1");
        assert_eq!(session["spoke"], "appliance-1");
        assert_eq!(session["user"], "root");
        assert!(
            session["host_key"]
                .as_str()
                .unwrap()
                .contains(&host.public_key().fingerprint(HashAlg::Sha256).to_string()),
            "{session}"
        );
        let commands: Vec<&str> = session["commands"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["command"].as_str().unwrap())
            .collect();
        assert_eq!(commands.len(), 5, "{commands:?}");
        assert!(commands[3].ends_with("/aegis --log-level error edge host-apply --check"));
        assert!(
            session["commands"]
                .as_array()
                .unwrap()
                .iter()
                .all(|c| c["exit_status"] == 0),
            "{session}"
        );
        // The temporary directory was removed.
        let tmp = commands[4].strip_prefix("rm -rf ").unwrap();
        assert!(tmp.starts_with("/tmp/aegis-hub."), "{tmp}");
        assert!(!Path::new(tmp).exists(), "{tmp} was left on the spoke");
        assert_eq!(ran.lock().await.len(), 5);
    }

    /// A spoke's facts are read by the hub's own executable, asked on
    /// standard input, and nothing is left on the spoke.
    #[tokio::test]
    async fn a_hub_reads_a_spokes_facts_with_the_executable_it_ships() {
        let (host, client) = (key(1), key(2));
        let (port, _ran) = test_spoke::start(host.clone(), client.public_key().clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let payload = dir.path().join("aegis-payload");
        std::fs::write(
            &payload,
            "#!/bin/sh\n[ \"$*\" = \"--log-level error edge host-facts\" ] || exit 9\n\
             printf '{\"hostname\":\"appliance-1\",\"groups\":%s}' \"$(cat)\"\n",
        )
        .unwrap();
        let spoke = access(port, &public_line(&host), &client);
        let asked = json!({ "groups": ["memory"] });

        let read = facts_on_spoke("hub-1", &spoke, &payload, &asked).await;

        assert_eq!(read["hostname"], "appliance-1", "{read}");
        assert_eq!(read["groups"], asked, "what was asked reached the spoke");
        assert!(read.get("failed").is_none(), "{read}");
        let commands = read["ssh_session"]["commands"].as_array().unwrap();
        assert_eq!(commands.len(), 5, "{commands:?}");
        let removed = commands[4]["command"].as_str().unwrap();
        let tmp = removed.strip_prefix("rm -rf ").unwrap();
        assert!(!Path::new(tmp).exists(), "{tmp} was left on the spoke");
    }

    /// `script` as the hub's executable.
    fn executable(dir: &Path, script: &str) -> std::path::PathBuf {
        let path = dir.join("aegis-payload");
        std::fs::write(&path, script).unwrap();
        path
    }

    /// ADR-157 clause 29: a command for a spoke, its secrets with it, is asked
    /// on standard input; the session's record holds none of it.
    #[tokio::test]
    async fn a_hub_runs_a_command_on_a_spoke_and_leaves_nothing_there() {
        let (host, client) = (key(1), key(2));
        let (port, ran) = test_spoke::start(host.clone(), client.public_key().clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let payload = executable(
            dir.path(),
            "#!/bin/sh\n[ \"$*\" = \"--log-level error edge host-run\" ] || exit 9\n\
             read -r asked\nprintf '{\"asked\":%s}\\n' \"$asked\"\n",
        );
        let spoke = access(port, &public_line(&host), &client);
        let asked = json!({
            "tool": "cmd.run",
            "args": { "command": "make", "secrets": { "a/b#c": "canary-363" } },
        });

        let (answer, session) = run_on_spoke(
            "hub-1",
            spoke,
            &payload,
            asked.clone(),
            Duration::from_secs(60),
        )
        .await;

        let answer = answer.unwrap();
        assert_eq!(answer["asked"]["tool"], "cmd.run");
        assert_eq!(answer["asked"]["args"], asked["args"]);
        let limit = answer["asked"]["deadline_secs"].as_u64().unwrap();
        assert!(limit < 60, "the command ends before the session: {limit}");
        assert_eq!(session["hub"], "hub-1");
        assert!(!session.to_string().contains("canary-363"), "{session}");
        assert!(!format!("{:?}", ran.lock().await).contains("canary-363"));
        let commands = session["commands"].as_array().unwrap();
        assert_eq!(commands.len(), 5, "{commands:?}");
        let removed = commands[4]["command"].as_str().unwrap();
        let tmp = removed.strip_prefix("rm -rf ").unwrap();
        assert!(!Path::new(tmp).exists(), "{tmp} was left on the spoke");
    }

    /// A command whose caller goes away is told so by the end of its standard
    /// input, and what was shipped for it is removed.
    #[tokio::test]
    async fn a_command_that_is_cancelled_is_stopped_on_the_spoke_and_cleaned_up() {
        let (host, client) = (key(1), key(2));
        let (port, _ran) = test_spoke::start(host.clone(), client.public_key().clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let (began, stopped) = (dir.path().join("began"), dir.path().join("stopped"));
        let payload = executable(
            dir.path(),
            &format!(
                "#!/bin/sh\nread -r asked\ndirname \"$0\" > {}\ncat > /dev/null\n\
                 touch {}\necho '{{}}'\n",
                began.display(),
                stopped.display()
            ),
        );
        let spoke = access(port, &public_line(&host), &client);
        let asked = json!({ "tool": "cmd.run", "args": { "command": "sleep" } });
        let running = tokio::spawn(async move {
            run_on_spoke("hub-1", spoke, &payload, asked, Duration::from_secs(60)).await
        });
        let shipped = loop {
            match std::fs::read_to_string(&began) {
                Ok(dir) if dir.ends_with('\n') => break dir.trim().to_string(),
                _ => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        };
        assert!(Path::new(&shipped).exists());
        assert!(!stopped.exists(), "it was stopped before it was cancelled");

        running.abort();

        for _ in 0..500 {
            if stopped.exists() && !Path::new(&shipped).exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!(
            "stopped: {}, removed: {}",
            stopped.exists(),
            !Path::new(&shipped).exists()
        );
    }

    /// A spoke's answer is read as a whole or not at all: one that is too long
    /// is refused with a sentence, though its last line is a report, and
    /// nothing is left on the spoke.
    #[tokio::test]
    async fn a_spoke_that_answers_very_much_is_refused() {
        let (host, client) = (key(1), key(2));
        let (port, _ran) = test_spoke::start(host.clone(), client.public_key().clone()).await;
        let spoke = access(port, &public_line(&host), &client);
        let loud = b"#!/bin/sh\ncat > /dev/null\nhead -c 52428800 /dev/zero | tr '\\0' x\n\
            echo\necho '{\"changed\":0,\"failed\":0,\"resources\":[]}'\n";
        let state = state();
        let op = Operation::Apply {
            state: &state,
            check: false,
        };

        let report = on_spoke("hub-1", &spoke, loud, op).await;

        assert_eq!(report["failed"], 1, "{report}");
        let why = report["resources"][0]["diff"].as_str().unwrap();
        assert!(why.contains("appliance-1"), "{why}");
        assert!(why.contains("more than 4 MiB"), "{why}");
        assert!(why.len() < 400, "{} bytes", why.len());
        let commands = report["ssh_session"]["commands"].as_array().unwrap();
        assert_eq!(commands.len(), 5, "{commands:?}");
        assert_eq!(commands[3]["exit_status"], 0, "how it ended is kept");
        let removed = commands[4]["command"].as_str().unwrap();
        let tmp = removed.strip_prefix("rm -rf ").unwrap();
        assert!(!Path::new(tmp).exists(), "{tmp} was left on the spoke");
    }

    /// A read that does not end is given up after its own time, and nothing
    /// is left on the spoke.
    #[tokio::test]
    async fn a_read_that_does_not_end_is_given_up_and_cleaned_up() {
        let (host, client) = (key(1), key(2));
        let (port, _ran) = test_spoke::start(host.clone(), client.public_key().clone()).await;
        let spoke = access(port, &public_line(&host), &client);
        let op = Operation::Facts {
            asked: &json!({ "groups": ["memory"] }),
            time: Duration::from_secs(3),
        };
        let started = std::time::Instant::now();

        let read = on_spoke("hub-1", &spoke, b"#!/bin/sh\nsleep 30\n", op).await;

        assert!(started.elapsed() < Duration::from_secs(20), "{read}");
        assert_eq!(read["failed"], 1, "{read}");
        let why = read["resources"][0]["diff"].as_str().unwrap();
        assert!(why.contains("exceeded"), "{why}");
        let commands = read["ssh_session"]["commands"].as_array().unwrap();
        let removed = commands.last().unwrap()["command"].as_str().unwrap();
        let tmp = removed.strip_prefix("rm -rf ").unwrap();
        assert!(!Path::new(tmp).exists(), "{tmp} was left on the spoke");
    }

    /// The steps of a read share one time: a spoke that answers each of them
    /// late does not make the read longer. The time here ends while the spoke
    /// makes the directory, and that is removed too.
    #[tokio::test]
    async fn a_read_of_a_slow_spoke_ends_in_one_time_and_leaves_nothing() {
        let (host, client) = (key(1), key(2));
        let (port, _ran) =
            test_spoke::start_slow(host.clone(), client.public_key().clone(), 3).await;
        let spoke = access(port, &public_line(&host), &client);
        let op = Operation::Facts {
            asked: &json!({ "groups": ["memory"] }),
            time: Duration::from_secs(5),
        };
        let started = std::time::Instant::now();

        let read = on_spoke("hub-1", &spoke, b"#!/bin/sh\necho '{}'\n", op).await;

        let took = started.elapsed();
        assert!(took < Duration::from_secs(12), "{took:?}: {read}");
        assert_eq!(read["failed"], 1, "{read}");
        let why = read["resources"][0]["diff"].as_str().unwrap();
        assert!(why.contains("exceeded"), "{why}");
        let commands = read["ssh_session"]["commands"].as_array().unwrap();
        let removed = commands.last().unwrap()["command"].as_str().unwrap();
        let tmp = removed.strip_prefix("rm -rf ").unwrap();
        assert!(!Path::new(tmp).exists(), "{tmp} was left on the spoke");
    }

    #[tokio::test]
    async fn a_changed_host_key_is_refused_and_nothing_runs() {
        let (host, client, pinned) = (key(1), key(2), key(3));
        let (port, ran) = test_spoke::start(host, client.public_key().clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let spoke = access(port, &public_line(&pinned), &client);

        let report = apply_on_spoke("hub-1", &spoke, &payload(dir.path()), &state(), false).await;

        assert_eq!(report["failed"], 1, "{report}");
        let why = report["resources"][0]["diff"].as_str().unwrap();
        assert!(
            why.contains("does not match the key pinned"),
            "the refusal says why: {why}"
        );
        assert_eq!(report["ssh_session"]["commands"], json!([]));
        assert!(
            ran.lock().await.is_empty(),
            "a command ran on an unverified host"
        );
    }

    /// A stand-in release: records its standard input to `seen` and its
    /// arguments beside it, then answers `edge install-host` as the real
    /// command does, after a line of log noise.
    fn release(seen: &Path) -> Vec<u8> {
        format!(
            "#!/bin/sh\ncat > {0}\necho \"$*\" > {0}.args\n\
             case \"$*\" in \"--log-level error edge install-host\"|\"--log-level error edge install-host --ssh-hub\") ;; *) exit 9 ;; esac\n\
             echo starting\n\
             echo '{{\"node_id\":\"node-new\",\"installed\":true,\"enrolled\":true,\"host_admin_declared\":true,\"restarted\":true}}'\n",
            seen.display()
        )
        .into_bytes()
    }

    fn sha(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(bytes))
    }

    #[tokio::test]
    async fn a_hub_bootstraps_a_spoke_with_the_token_on_standard_input_only() {
        let (host, client) = (key(1), key(2));
        let (port, _ran) = test_spoke::start(host.clone(), client.public_key().clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let seen = dir.path().join("stdin-seen");
        let bytes = release(&seen);
        let token = SensitiveString::new("Mk7-enrollment-token-marker".to_string());
        let spoke = access(port, &public_line(&host), &client);

        let report =
            install_on_spoke("hub-1", &spoke, &bytes, &sha(&bytes), Some(&token), false).await;

        assert_eq!(report["failed"], 0, "{report}");
        assert_eq!(report["install"]["node_id"], "node-new", "{report}");
        assert_eq!(report["install"]["enrolled"], true);
        assert_eq!(
            std::fs::read_to_string(&seen).unwrap().trim(),
            "Mk7-enrollment-token-marker",
            "the token reached the spoke on standard input"
        );
        assert!(
            !report.to_string().contains("Mk7-enrollment-token-marker"),
            "the token is in the record: {report}"
        );
        let commands = report["ssh_session"]["commands"].as_array().unwrap();
        assert!(commands
            .iter()
            .any(|c| c["command"].as_str().unwrap().starts_with("sha256sum ")));
        let last = commands.last().unwrap()["command"].as_str().unwrap();
        assert!(last.starts_with("rm -rf /tmp/aegis-hub."), "{last}");
        assert!(!Path::new(last.strip_prefix("rm -rf ").unwrap()).exists());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("stdin-seen.args"))
                .unwrap()
                .trim(),
            "--log-level error edge install-host",
            "a spoke not bootstrapped as a hub is not declared one"
        );
    }

    #[tokio::test]
    async fn a_hub_bootstraps_another_hub_declaring_it_one() {
        let (host, client) = (key(1), key(2));
        let (port, _ran) = test_spoke::start(host.clone(), client.public_key().clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let seen = dir.path().join("stdin-seen");
        let bytes = release(&seen);
        let token = SensitiveString::new("enrollment-token".to_string());
        let spoke = access(port, &public_line(&host), &client);

        let report =
            install_on_spoke("hub-1", &spoke, &bytes, &sha(&bytes), Some(&token), true).await;

        assert_eq!(report["failed"], 0, "{report}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("stdin-seen.args"))
                .unwrap()
                .trim(),
            "--log-level error edge install-host --ssh-hub"
        );
    }

    #[tokio::test]
    async fn an_executable_that_is_not_the_release_is_not_installed() {
        let (host, client) = (key(1), key(2));
        let (port, ran) = test_spoke::start(host.clone(), client.public_key().clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let bytes = release(&dir.path().join("seen"));
        let spoke = access(port, &public_line(&host), &client);

        let report = install_on_spoke("hub-1", &spoke, &bytes, &sha(b"another"), None, false).await;

        assert_eq!(report["failed"], 1, "{report}");
        assert!(report.to_string().contains("not the release's"), "{report}");
        assert!(
            !ran.lock().await.iter().any(|c| c.contains("install-host")),
            "install-host ran"
        );
        assert!(verify_release(bytes.clone(), &sha(&bytes)).is_ok());
        assert!(verify_release(bytes, &sha(b"another")).is_err());
    }

    /// The address of a server that answers its one caller `head` and then
    /// `piece`, once or until the caller goes away.
    async fn sending(head: &'static str, piece: Vec<u8>, endless: bool) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let url = format!("http://{}/aegis", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut asked = [0; 4096];
            let _ = stream.read(&mut asked).await;
            let _ = stream.write_all(head.as_bytes()).await;
            while stream.write_all(&piece).await.is_ok() && endless {}
        });
        url
    }

    #[tokio::test]
    async fn a_release_is_read_up_to_a_limit() {
        const MOST: u64 = 1024 * 1024;
        let unsaid = "HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n";
        let said = "HTTP/1.1 200 OK\r\ncontent-length: 1048577\r\nconnection: close\r\n\r\n";
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let whole = vec![b'x'; MOST as usize];
        let url = sending(unsaid, whole.clone(), false).await;
        let answer = client.get(url).send().await.unwrap();
        assert_eq!(read_within(answer, MOST).await.unwrap(), whole);

        // The first sends nothing of what it announces: it is refused by the
        // length alone. The second announces nothing and never ends.
        for (head, piece, endless) in [(said, Vec::new(), false), (unsaid, vec![b'x'; 4096], true)]
        {
            let url = sending(head, piece, endless).await;
            let answer = client.get(url).send().await.unwrap();
            let read = tokio::time::timeout(Duration::from_secs(20), read_within(answer, MOST));
            let why = read.await.expect("refused at the limit").unwrap_err();
            assert_eq!(why, "it has more than 1 MiB, so it was not read");
        }
    }

    #[test]
    fn an_unpinned_spoke_is_refused() {
        let client = key(2);
        let err = SpokeAccess::from_args(&json!({
            "name": "appliance-1", "address": "127.0.0.1", "user": "root",
            "host_key": "",
            "private_key": client.to_openssh(russh::keys::ssh_key::LineEnding::LF).unwrap().to_string(),
        }))
        .unwrap_err();
        assert!(err.contains("unpinned"), "{err}");
    }

    #[tokio::test]
    async fn the_private_key_appears_in_no_log_and_no_record() {
        let captured = crate::daemon::test_log_capture::capture();

        let (host, client) = (key(1), key(2));
        let pem = client
            .to_openssh(russh::keys::ssh_key::LineEnding::LF)
            .unwrap()
            .to_string();
        // The base64 body of the key: any line of it in the output is a leak.
        let body: Vec<&str> = pem
            .lines()
            .filter(|l| !l.starts_with("-----") && l.len() > 16)
            .collect();
        let (port, _ran) = test_spoke::start(host.clone(), client.public_key().clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let spoke = access(port, &public_line(&host), &client);
        tracing::info!(?spoke, "spoke access");
        let report = apply_on_spoke("hub-1", &spoke, &payload(dir.path()), &state(), false).await;
        assert_eq!(report["failed"], 0, "{report}");

        let output = captured.text();
        assert!(
            output.contains("appliance-1"),
            "precondition: nothing was logged, so nothing was tested:\n{output}"
        );
        let record = report.to_string();
        for line in body {
            assert!(!output.contains(line), "the key is in the log:\n{output}");
            assert!(!record.contains(line), "the key is in the record: {record}");
        }
    }
}

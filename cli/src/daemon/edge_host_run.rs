// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A command or a checkout that a hub asks of this host (ADR-157 clause 29).
//!
//! A hub ships its own executable to a spoke and runs `aegis edge host-run`
//! there, as it does for an apply. What is asked arrives on standard input,
//! in one line of JSON: the `tool`, `cmd.run` or `host.checkout`, its `args`
//! as the host's own edge takes them, and `deadline_secs`, the time the hub
//! gives it. The answer is one line of JSON on standard output, [`Ran`].
//!
//! A command's secrets come with its arguments and go into its child's
//! environment alone. They are taken out of what the child prints before the
//! answer is written, as on the host's own edge.
//!
//! The hub holds standard input open while the command runs. Its end says
//! that the hub, or whoever asked it, went away: the command and what it
//! started are then killed. A checkout is finished once started, as on the
//! host's own edge.

use std::future::Future;
use std::process::Stdio;
use std::time::Duration;

use aegis_orchestrator_core::domain::run_tree::HOST_CHECKOUT_TOOL;
use aegis_orchestrator_core::domain::step_log::LogStream;
use aegis_orchestrator_core::domain::step_output::{KeptOutput, StreamCapture};
use aegis_orchestrator_core::infrastructure::aegis_cluster_proto::EdgeResult;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::edge_step_env::StepEnv;

/// The longest a command may take when neither it nor its hub names a time.
const COMMAND_SECS: u64 = 600;
/// How much of a command's output is read at once.
const READ_AT_ONCE: usize = 32 * 1024;

/// Whether a hub runs `tool` on a spoke.
pub fn runs(tool: &str) -> bool {
    tool == "cmd.run" || tool == HOST_CHECKOUT_TOOL
}

/// What a command or a checkout answered on this host, as its hub reads it.
/// It holds no secret: a command's output has them taken out.
#[derive(Debug, Serialize, Deserialize)]
pub struct Ran {
    ok: bool,
    exit_code: i32,
    #[serde(default)]
    stdout: String,
    #[serde(default)]
    stderr: String,
    #[serde(default)]
    error_kind: String,
    #[serde(default)]
    error_message: String,
    /// A checkout's report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    report: Option<Value>,
}

impl Ran {
    /// A command that did not run to its end, or was not run at all.
    fn failed(kind: &str, message: impl Into<String>) -> Self {
        Self {
            ok: false,
            exit_code: -1,
            stdout: String::new(),
            stderr: String::new(),
            error_kind: kind.to_string(),
            error_message: message.into(),
            report: None,
        }
    }

    /// The hub's answer to the orchestrator: what the host's own edge would
    /// have answered, with the SSH session's record as `ssh_session` in its
    /// structured result.
    pub fn into_result(self, session: Value) -> EdgeResult {
        let mut told = match self.report {
            Some(Value::Object(report)) => Value::Object(report),
            _ => json!({}),
        };
        told["ssh_session"] = session;
        EdgeResult {
            ok: self.ok,
            exit_code: self.exit_code,
            stdout: self.stdout.into_bytes(),
            stderr: self.stderr.into_bytes(),
            structured_result:
                aegis_orchestrator_core::application::edge::json_value_to_prost_struct(told).ok(),
            error_kind: self.error_kind,
            error_message: self.error_message,
        }
    }
}

/// Run what `asked` names on this host. `gone` resolves when whoever asked
/// went away, which stops a command. Refused, with nothing run, for any tool
/// but a command and a checkout.
pub async fn run(asked: &Value, gone: impl Future<Output = ()>) -> Result<Ran, String> {
    let tool = asked
        .get("tool")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let none = json!({});
    let args = asked.get("args").unwrap_or(&none);
    if tool == HOST_CHECKOUT_TOOL {
        return Ok(checkout(args).await);
    }
    if tool == "cmd.run" {
        let limit = asked.get("deadline_secs").and_then(Value::as_u64);
        return Ok(command(args, limit, gone).await);
    }
    Err(format!(
        "tool {tool:?} is not run on a spoke: cmd.run and {HOST_CHECKOUT_TOOL} are"
    ))
}

async fn checkout(args: &Value) -> Ran {
    let report = super::edge_checkout::checkout(args).await;
    let ok = report.get("ok").and_then(Value::as_bool) == Some(true);
    let why = report.get("error").and_then(Value::as_str);
    Ran {
        ok,
        exit_code: i32::from(!ok),
        stdout: String::new(),
        stderr: String::new(),
        error_kind: if ok { "" } else { "checkout_failed" }.to_string(),
        error_message: if ok {
            String::new()
        } else {
            why.unwrap_or("the checkout failed").to_string()
        },
        report: Some(report),
    }
}

/// A child that leads a process group of its own. Dropped while it runs, the
/// whole group is killed: the command and what it started.
struct Group(Option<tokio::process::Child>);

impl Group {
    fn child(&mut self) -> &mut tokio::process::Child {
        self.0.as_mut().expect("the child is held until it ended")
    }

    /// The child has ended and was reaped: its group's id may be another's
    /// by now, so nothing is killed.
    fn ended(&mut self) {
        self.0 = None;
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            if let Some(pgid) = child.id().and_then(|pid| i32::try_from(pid).ok()) {
                // SAFETY: killpg takes no pointers. The group may be gone
                // already (`ESRCH`).
                unsafe {
                    libc::killpg(pgid, libc::SIGKILL);
                }
            }
            let _ = child.start_kill();
        }
    }
}

/// `cmd.run`, as the host's own edge runs it, within `limit` seconds when the
/// hub names them and never longer than its own `timeout_secs`.
async fn command(args: &Value, limit: Option<u64>, gone: impl Future<Output = ()>) -> Ran {
    let command = match args.get("command").and_then(Value::as_str) {
        Some(command) if !command.is_empty() => command.to_string(),
        _ => {
            return Ran::failed(
                "envelope_invalid",
                "cmd.run: missing required arg 'command'",
            )
        }
    };
    let extra: Vec<String> = args
        .get("args")
        .and_then(Value::as_array)
        .map(|given| {
            given
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let env = match StepEnv::from_args(args) {
        Ok(env) => env,
        Err(e) => return Ran::failed("envelope_invalid", format!("cmd.run: {e}")),
    };
    let cwd = args.get("cwd").and_then(Value::as_str).unwrap_or("/");
    let own = args
        .get("timeout_secs")
        .and_then(Value::as_u64)
        .unwrap_or(COMMAND_SECS);
    let secs = limit.filter(|l| *l > 0).map_or(own, |l| l.min(own));

    let mut cmd = tokio::process::Command::new(&command);
    cmd.args(&extra)
        .envs(env.vars())
        .current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null())
        // A group of its own, which `Group` kills whole.
        .process_group(0);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    let child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => return Ran::failed("internal", format!("spawn '{command}' failed: {e}")),
    };
    let mut group = Group(Some(child));
    let stdout = group.child().stdout.take();
    let stderr = group.child().stderr.take();
    let stdout = tokio::spawn(read(stdout, LogStream::Stdout, env.kept()));
    let stderr = tokio::spawn(read(stderr, LogStream::Stderr, env.kept()));

    tokio::pin!(gone);
    let exit = tokio::select! {
        waited = tokio::time::timeout_at(deadline, group.child().wait()) => match waited {
            Ok(Ok(status)) => status,
            Ok(Err(e)) => return Ran::failed("internal", format!("wait failed: {e}")),
            Err(_) => {
                return Ran::failed(
                    "timeout",
                    format!("cmd.run '{command}' exceeded {secs}s deadline"),
                )
            }
        },
        _ = &mut gone => return Ran::failed("cancelled", "cancelled by operator"),
    };
    group.ended();

    // A process the command left running may hold its output open for good;
    // the command's deadline bounds that wait too.
    let output = async { (stdout.await, stderr.await) };
    let Ok((stdout, stderr)) = tokio::time::timeout_at(deadline, output).await else {
        return Ran::failed(
            "timeout",
            format!(
                "cmd.run '{command}' ended, but a process it left running held its output open past the {secs}s deadline"
            ),
        );
    };
    Ran {
        ok: exit.success(),
        exit_code: exit.code().unwrap_or(-1),
        stdout: stdout.unwrap_or_default(),
        stderr: stderr.unwrap_or_default(),
        error_kind: if exit.success() { "" } else { "nonzero_exit" }.to_string(),
        error_message: String::new(),
        report: None,
    }
}

/// Read one stream of a command to its end, in memory that does not grow with
/// it. Answers what is kept of it, its secrets taken out.
async fn read(
    source: Option<impl tokio::io::AsyncRead + Unpin>,
    stream: LogStream,
    kept: KeptOutput,
) -> String {
    use tokio::io::AsyncReadExt;
    let Some(mut source) = source else {
        return String::new();
    };
    let mut capture = StreamCapture::of(&kept, stream).of_a_command();
    let mut piece = vec![0; READ_AT_ONCE];
    let broke = loop {
        match source.read(&mut piece).await {
            Ok(0) => break None,
            Ok(read) => capture.take(&piece[..read]),
            Err(e) => break Some(e),
        }
    };
    let mut text = capture.finish().text;
    if let Some(e) = broke {
        let line = format!("\n[The reading of this output broke off here, before its end: {e}]\n");
        text.push_str(&line);
    }
    text
}

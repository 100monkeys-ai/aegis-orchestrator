// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `aegis edge fleet preview|run|cancel|runs`. Preview and runs read the
//! REST surface; `run` and `cancel` call `aegis.edge.fleet.invoke` and
//! `aegis.edge.fleet.cancel` over a SEAL session in the workspace named with
//! `--workspace` (ADR-157: every action runs through SEAL), under the
//! person's own security context.
use anyhow::{anyhow, bail, Result};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Duration;

use super::client::EdgeApiClient;
use super::selector;
use super::spoke::{refused, session};
use crate::commands::secret::{call_and_wait, Outcome};
use crate::daemon::seal_client::SealSession;
use crate::output::{render_serialized, OutputFormat};

/// How often a fleet run waiting for its person's answer reads it.
const POLL_EVERY: Duration = Duration::from_secs(5);

#[derive(Debug, Subcommand)]
pub enum FleetCommand {
    Preview {
        #[arg(long)]
        target: String,
    },
    Run {
        #[arg(long)]
        target: String,
        #[arg(long)]
        tool: String,
        /// JSON object of tool arguments (single string).
        #[arg(long, default_value = "{}")]
        args: String,
        /// `sequential`, `parallel`, or `rolling=N` (N hosts per batch).
        #[arg(long, default_value = "sequential")]
        mode: String,
        #[arg(long)]
        max_concurrency: Option<usize>,
        /// `fail-fast`, `continue`, or `stop-after=N` (N failures).
        #[arg(long, default_value = "fail-fast")]
        on_error: String,
        #[arg(long)]
        require_min: Option<usize>,
        #[arg(long, default_value_t = 60)]
        deadline_secs: u64,
        /// How long to wait for your answer and the run, in seconds: a fleet
        /// run waits for your approval in Zaru before it starts.
        #[arg(long, default_value_t = 3600)]
        wait_seconds: u64,
    },
    Cancel {
        fleet_command_id: String,
    },
    Runs {},
}

#[derive(Serialize)]
struct PreviewBody {
    target: aegis_orchestrator_core::domain::edge::EdgeTarget,
}

#[derive(Deserialize)]
struct PreviewResponse {
    resolved: Vec<String>,
}

/// `N` in `name=N`, at least 1.
fn count(value: &str, what: &str) -> Result<usize> {
    value
        .parse::<usize>()
        .ok()
        .filter(|n| *n >= 1)
        .ok_or_else(|| anyhow!("{what} takes a whole number of at least 1, not `{value}`"))
}

/// `--mode` and `--on-error` as the fleet tool reads them.
pub(crate) fn policy_arguments(mode: &str, on_error: &str) -> Result<Value> {
    let mut policy = json!({});
    match mode.split_once('=') {
        None if mode == "sequential" || mode == "parallel" => policy["mode"] = json!(mode),
        Some(("rolling", n)) => {
            policy["mode"] = json!("rolling");
            policy["batch"] = json!(count(n, "--mode rolling=")?);
        }
        _ => bail!("--mode is `sequential`, `parallel` or `rolling=N`, not `{mode}`"),
    }
    match on_error.split_once('=') {
        None if on_error == "fail-fast" || on_error == "continue" => {
            policy["failure_policy"] = json!(on_error)
        }
        Some(("stop-after", n)) => {
            policy["failure_policy"] = json!("stop-after");
            policy["stop_after"] = json!(count(n, "--on-error stop-after=")?);
        }
        _ => bail!("--on-error is `fail-fast`, `continue` or `stop-after=N`, not `{on_error}`"),
    }
    Ok(policy)
}

/// A finished run: an error when it was cancelled or a host failed.
pub(crate) fn outcome(answer: &Value) -> Result<()> {
    if let Some(reason) = answer.get("cancelled").and_then(Value::as_str) {
        bail!("the fleet run was cancelled: {reason}");
    }
    let hosts = answer["hosts"].as_array().map_or(0, Vec::len);
    let failed = answer["failed_hosts"].as_u64().unwrap_or(0);
    if failed > 0 {
        bail!("{failed} of {hosts} hosts failed");
    }
    Ok(())
}

/// Each host's outcome, then its output indented, then each host skipped.
pub(crate) fn host_lines(answer: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    for host in answer["hosts"].as_array().into_iter().flatten() {
        let node = host["node_id"].as_str().unwrap_or("?");
        match host["ok"].as_bool() {
            Some(true) => lines.push(format!("{node}: ok")),
            _ => lines.push(format!(
                "{node}: failed: {}",
                host["error"].as_str().unwrap_or("failed")
            )),
        }
        for stream in ["stdout", "stderr"] {
            for line in host[stream].as_str().unwrap_or_default().lines() {
                lines.push(format!("  {line}"));
            }
        }
    }
    for skipped in answer["skipped"].as_array().into_iter().flatten() {
        lines.push(format!(
            "{}: skipped: {}",
            skipped["node_id"].as_str().unwrap_or("?"),
            skipped["reason"].as_str().unwrap_or("")
        ));
    }
    lines
}

/// Run `run` (as the run `run_id`) or `cancel` on `session`; the tool's
/// answer.
pub(crate) async fn act(
    session: &SealSession,
    cmd: FleetCommand,
    run_id: uuid::Uuid,
) -> Result<Value> {
    match cmd {
        FleetCommand::Run {
            target,
            tool,
            args,
            mode,
            max_concurrency,
            on_error,
            require_min,
            deadline_secs,
            wait_seconds,
        } => {
            const TOOL: &str = "aegis.edge.fleet.invoke";
            let mut arguments = policy_arguments(&mode, &on_error)?;
            arguments["target"] = serde_json::to_value(selector::parse(&target)?)?;
            arguments["tool_name"] = json!(tool);
            arguments["args"] =
                serde_json::from_str(&args).map_err(|e| anyhow!("--args JSON: {e}"))?;
            if let Some(n) = max_concurrency {
                arguments["max_concurrency"] = json!(n);
            }
            if let Some(n) = require_min {
                arguments["require_min_targets"] = json!(n);
            }
            arguments["deadline_secs"] = json!(deadline_secs);
            arguments["fleet_command_id"] = json!(run_id.to_string());
            // The fleet tool waits for the person's approval (ADR-126): the
            // answer is the approved run, or why nothing ran.
            match call_and_wait(
                session,
                TOOL,
                arguments,
                Duration::from_secs(wait_seconds),
                POLL_EVERY,
            )
            .await?
            {
                Outcome::Done(answer) => {
                    refused(TOOL, &answer)?;
                    Ok(answer)
                }
                Outcome::Failed(error) => bail!("Approved, and it failed: {error}"),
                Outcome::Declined => bail!("Declined in Zaru. Nothing was run."),
                Outcome::Expired => bail!("The request expired unanswered. Nothing was run."),
            }
        }
        FleetCommand::Cancel { fleet_command_id } => {
            const TOOL: &str = "aegis.edge.fleet.cancel";
            let answer = session
                .call_tool(TOOL, json!({ "fleet_command_id": fleet_command_id }))
                .await?;
            refused(TOOL, &answer)?;
            if answer["cancelled"] != true {
                bail!("no fleet run {fleet_command_id} of yours is in flight");
            }
            Ok(answer)
        }
        FleetCommand::Preview { .. } | FleetCommand::Runs {} => {
            bail!("preview and runs change nothing")
        }
    }
}

pub async fn run(cmd: FleetCommand, host: &str, port: u16, output: OutputFormat) -> Result<()> {
    match cmd {
        FleetCommand::Preview { target } => {
            let parsed = selector::parse(&target)?;
            let resp: PreviewResponse = EdgeApiClient::for_session(host, port)
                .await?
                .post("/v1/edge/fleet/preview", &PreviewBody { target: parsed })
                .await?;
            println!("{}", serde_json::to_string_pretty(&resp.resolved)?);
        }
        FleetCommand::Runs {} => {
            let runs: Value = EdgeApiClient::for_session(host, port)
                .await?
                .get("/v1/edge/fleet/runs")
                .await?;
            match output {
                OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&runs)?),
                OutputFormat::Yaml => print!("{}", serde_yaml::to_string(&runs)?),
                OutputFormat::Text | OutputFormat::Table => println!("{runs}"),
            }
        }
        cmd @ FleetCommand::Run { .. } => {
            let workspace = crate::auth::explicit_workspace("aegis edge fleet run")?;
            let session = session(host, port, workspace).await?;
            // Named before the call, which answers only when the run ends, so
            // the run can be cancelled from elsewhere meanwhile.
            let run_id = uuid::Uuid::new_v4();
            eprintln!("fleet run {run_id} started; `aegis edge fleet cancel {run_id}` stops it");
            let answer = act(&session, cmd, run_id).await?;
            if output.is_structured() {
                render_serialized(output, &answer)?;
            } else {
                for line in host_lines(&answer) {
                    println!("{line}");
                }
            }
            outcome(&answer)?;
        }
        cmd @ FleetCommand::Cancel { .. } => {
            let workspace = crate::auth::explicit_workspace("aegis edge fleet cancel")?;
            act(
                &session(host, port, workspace).await?,
                cmd,
                uuid::Uuid::nil(),
            )
            .await?;
            println!("cancelled");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn run(mode: &str, on_error: &str) -> FleetCommand {
        FleetCommand::Run {
            target: "tags=gpu".into(),
            tool: "host.facts".into(),
            args: r#"{"verbose":true}"#.into(),
            mode: mode.into(),
            max_concurrency: Some(2),
            on_error: on_error.into(),
            require_min: Some(1),
            deadline_secs: 30,
            wait_seconds: 5,
        }
    }

    fn answered(tool: &str, args: &Value) -> Value {
        match tool {
            "aegis.edge.fleet.cancel" => json!({ "cancelled": args["fleet_command_id"] == "f-1" }),
            _ => json!({
                "fleet_command_id": "f-1", "resolved": ["n-1"], "skipped": [],
                "hosts": [{ "node_id": "n-1", "ok": true, "exit_code": 0 }], "failed_hosts": 0,
            }),
        }
    }

    /// The fleet tool waits for its person (security-audits/017): pending,
    /// then the approved run.
    fn gated(tool: &str, args: &Value) -> Value {
        match tool {
            "aegis.edge.fleet.invoke" => {
                json!({ "status": "approval_pending", "approval_id": "ap-1" })
            }
            "aegis.edge.fleet.invoke#approved" => answered("aegis.edge.fleet.invoke", args),
            other => answered(other, args),
        }
    }

    #[tokio::test]
    async fn a_fleet_run_waits_for_its_persons_answer_and_reports_the_approved_run() {
        let (seen, session) = super::super::seal_fake::session(gated).await;
        let answer = act(
            &session,
            run("sequential", "fail-fast"),
            uuid::Uuid::new_v4(),
        )
        .await
        .expect("the approved run is reported");
        assert_eq!(answer["fleet_command_id"], "f-1", "{answer}");
        assert_eq!(answer["failed_hosts"], 0, "{answer}");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.calls.len(), 1, "the run was sent once");
        assert!(
            seen.rest.is_empty(),
            "a REST route was called: {:?}",
            seen.rest
        );
    }

    #[tokio::test]
    async fn a_fleet_run_calls_the_fleet_tool_with_its_policy_never_the_rest_route() {
        let (seen, session) = super::super::seal_fake::session(answered).await;
        let named = uuid::Uuid::new_v4();
        let answer = act(&session, run("rolling=5", "stop-after=3"), named)
            .await
            .unwrap();
        assert_eq!(answer["fleet_command_id"], "f-1");
        let seen = seen.lock().unwrap();
        assert!(
            seen.rest.is_empty(),
            "a REST route was called: {:?}",
            seen.rest
        );
        assert_eq!(seen.calls[0]["name"], "aegis.edge.fleet.invoke");
        let args = &seen.calls[0]["arguments"];
        assert!(args["target"]["Selector"].is_object(), "{args}");
        assert_eq!(args["tool_name"], "host.facts");
        assert_eq!(args["args"], json!({ "verbose": true }));
        assert_eq!(args["mode"], "rolling");
        assert_eq!(args["batch"], 5);
        assert_eq!(args["failure_policy"], "stop-after");
        assert_eq!(args["stop_after"], 3);
        assert_eq!(args["max_concurrency"], 2);
        assert_eq!(args["require_min_targets"], 1);
        assert_eq!(args["deadline_secs"], 30);
        assert_eq!(
            args["fleet_command_id"],
            named.to_string(),
            "the run is named before the call"
        );
    }

    #[test]
    fn each_host_is_shown_with_its_output() {
        let lines = host_lines(&json!({
            "hosts": [
                { "node_id": "n-1", "ok": true, "stdout": "6.8.0\n" },
                { "node_id": "n-2", "ok": false, "error": "boom", "stderr": "no such unit\n" },
            ],
            "skipped": [{ "node_id": "n-3", "reason": "Disconnected" }],
        }));
        assert_eq!(
            lines,
            vec![
                "n-1: ok",
                "  6.8.0",
                "n-2: failed: boom",
                "  no such unit",
                "n-3: skipped: Disconnected",
            ]
        );
    }

    #[test]
    fn the_policy_is_named_as_the_tool_reads_it() {
        let policy = |mode, on_error| policy_arguments(mode, on_error);
        let plain = policy("sequential", "fail-fast").unwrap();
        assert_eq!(plain["mode"], "sequential");
        assert_eq!(plain["failure_policy"], "fail-fast");
        let parallel = policy("parallel", "continue").unwrap();
        assert_eq!(parallel["mode"], "parallel");
        assert_eq!(parallel["failure_policy"], "continue");
        assert!(policy("sideways", "fail-fast").is_err());
        assert!(policy("parallel", "shrug").is_err());
        assert!(policy("rolling=0", "fail-fast").is_err());
        assert!(policy("parallel", "stop-after=x").is_err());
    }

    #[test]
    fn a_run_with_a_failed_host_or_cancelled_is_an_error() {
        assert!(outcome(
            &json!({ "hosts": [{ "node_id": "n-1", "ok": true }], "failed_hosts": 0 })
        )
        .is_ok());
        let failed = outcome(&json!({
            "hosts": [{ "node_id": "n-1", "ok": true }, { "node_id": "n-2", "ok": false, "error": "boom" }],
            "failed_hosts": 1,
        }))
        .unwrap_err();
        assert!(
            failed.to_string().contains("1 of 2 hosts failed"),
            "{failed}"
        );
        let cancelled = outcome(&json!({ "hosts": [], "failed_hosts": 0,
            "cancelled": "require_min_targets=2 unmet (1 resolved)" }))
        .unwrap_err();
        assert!(
            cancelled.to_string().contains("require_min_targets=2"),
            "{cancelled}"
        );
    }

    #[tokio::test]
    async fn a_fleet_cancel_calls_the_cancel_tool_and_an_unknown_run_is_an_error() {
        let (seen, session) = super::super::seal_fake::session(answered).await;
        act(
            &session,
            FleetCommand::Cancel {
                fleet_command_id: "f-1".into(),
            },
            uuid::Uuid::nil(),
        )
        .await
        .unwrap();
        let unknown = act(
            &session,
            FleetCommand::Cancel {
                fleet_command_id: "f-2".into(),
            },
            uuid::Uuid::nil(),
        )
        .await
        .unwrap_err();
        assert!(unknown.to_string().contains("f-2"), "{unknown}");
        let seen = seen.lock().unwrap();
        assert!(
            seen.rest.is_empty(),
            "a REST route was called: {:?}",
            seen.rest
        );
        assert_eq!(seen.calls[0]["name"], "aegis.edge.fleet.cancel");
        assert_eq!(
            seen.calls[0]["arguments"],
            json!({ "fleet_command_id": "f-1" })
        );
    }
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
use anyhow::Result;
use clap::Subcommand;
use futures::StreamExt;
use serde::{Deserialize, Serialize};

use super::client::EdgeApiClient;
use super::selector;
use crate::output::OutputFormat;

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
        #[arg(long)]
        security_context: String,
        #[arg(long, default_value = "sequential")]
        mode: String,
        #[arg(long)]
        max_concurrency: Option<usize>,
        #[arg(long, default_value = "fail-fast")]
        on_error: String,
        #[arg(long)]
        require_min: Option<usize>,
        #[arg(long, default_value_t = 60)]
        deadline_secs: u64,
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

#[derive(Serialize)]
struct InvokeBody {
    target: aegis_orchestrator_core::domain::edge::EdgeTarget,
    tool_name: String,
    args: serde_json::Value,
    security_context_name: String,
    user_security_token: String,
    mode: Option<String>,
    max_concurrency: Option<usize>,
    failure_policy: Option<String>,
    require_min_targets: Option<usize>,
    deadline_secs: Option<u64>,
}

pub async fn run(cmd: FleetCommand, output: OutputFormat) -> Result<()> {
    let client = EdgeApiClient::from_env()?;
    match cmd {
        FleetCommand::Preview { target } => {
            let parsed = selector::parse(&target)?;
            let resp: PreviewResponse = client
                .post("/v1/edge/fleet/preview", &PreviewBody { target: parsed })
                .await?;
            println!("{}", serde_json::to_string_pretty(&resp.resolved)?);
        }
        FleetCommand::Run {
            target,
            tool,
            args,
            security_context,
            mode,
            max_concurrency,
            on_error,
            require_min,
            deadline_secs,
        } => {
            let parsed = selector::parse(&target)?;
            let args_value: serde_json::Value =
                serde_json::from_str(&args).map_err(|e| anyhow::anyhow!("--args JSON: {e}"))?;
            let body = InvokeBody {
                target: parsed,
                tool_name: tool,
                args: args_value,
                security_context_name: security_context,
                user_security_token: require_user_token()?,
                mode: Some(mode),
                max_concurrency,
                failure_policy: Some(on_error),
                require_min_targets: require_min,
                deadline_secs: Some(deadline_secs),
            };
            let resp = client.post_streamed("/v1/edge/fleet/invoke", &body).await?;
            if !resp.status().is_success() {
                let status = resp.status();
                let txt = resp
                    .text()
                    .await
                    .unwrap_or_else(|_| String::from("<unreadable response body>"));
                return Err(anyhow::anyhow!("{status}: {txt}"));
            }
            // Read SSE-style stream of `event:` / `data:` frames; print
            // every `data:` payload on its own line.
            let mut stream = resp.bytes_stream();
            let mut buf = String::new();
            while let Some(chunk) = stream.next().await {
                let bytes = chunk?;
                buf.push_str(&String::from_utf8_lossy(&bytes));
                while let Some(idx) = buf.find("\n\n") {
                    let frame = buf[..idx].to_string();
                    buf = buf[idx + 2..].to_string();
                    for line in frame.lines() {
                        if let Some(rest) = line.strip_prefix("data:") {
                            println!("{}", rest.trim());
                        }
                    }
                }
            }
        }
        FleetCommand::Cancel { fleet_command_id } => {
            // Router exposes this as POST returning 204; we don't decode a body.
            let resp = client
                .post_streamed(
                    &format!("/v1/edge/fleet/{fleet_command_id}/cancel"),
                    &serde_json::json!({}),
                )
                .await?;
            if resp.status().is_success() {
                println!("cancelled");
            } else {
                let status = resp.status();
                let txt = resp
                    .text()
                    .await
                    .unwrap_or_else(|_| String::from("<unreadable response body>"));
                return Err(anyhow::anyhow!("{status}: {txt}"));
            }
        }
        FleetCommand::Runs {} => {
            let runs: serde_json::Value = client.get("/v1/edge/fleet/runs").await?;
            match output {
                OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&runs)?),
                OutputFormat::Yaml => print!("{}", serde_yaml::to_string(&runs)?),
                OutputFormat::Text | OutputFormat::Table => println!("{runs}"),
            }
        }
    }
    Ok(())
}

/// Fetch the operator's user-security-token from the env, failing fast if
/// unset. Previously called via `unwrap_or_default()`, which silently sent an
/// empty bearer to the orchestrator. ADR-117 audit pass 3, SEV-3-G.
fn require_user_token() -> Result<String> {
    std::env::var("AEGIS_USER_TOKEN")
        .map_err(|_| anyhow::anyhow!("AEGIS_USER_TOKEN must be set; run `aegis auth login` first"))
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
        assert_eq!(args["fleet_command_id"], named.to_string(), "the run is named before the call");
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
        act(&session, FleetCommand::Cancel { fleet_command_id: "f-1".into() }, uuid::Uuid::nil())
        .await
        .unwrap();
        let unknown = act(&session, FleetCommand::Cancel { fleet_command_id: "f-2".into() }, uuid::Uuid::nil())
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

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `aegis edge daemon release`: install an edge daemon release on the
//! hosts a target names (ADR-157 D10), through the gated tool
//! `aegis.edge.daemon.release` over a SEAL session in the workspace.
//!
//! The release changes hosts, so it names its workspace explicitly with
//! `--workspace` and never falls back to the stored choice. The call waits
//! for the person's answer in Zaru, under Approvals, then for the rollout,
//! and prints what each host came to.

use std::time::Duration;

use anyhow::{anyhow, Result};
use clap::Args;
use serde_json::{json, Value};

use crate::commands::secret::{call_and_wait, Outcome};
use crate::daemon::seal_client::SealSession;
use crate::output::{render_serialized, OutputFormat};

/// The tool this command calls.
pub const TOOL: &str = "aegis.edge.daemon.release";

#[derive(Debug, Args)]
pub struct ReleaseArgs {
    /// An https URL serving the aegis executable, such as
    /// `https://api.myzaru.com/v1/edge/daemon-releases/self/<sha256>`.
    #[arg(long)]
    pub url: String,
    /// The executable's SHA-256, 64 hex digits; checked on the hub and again
    /// on the host.
    #[arg(long)]
    pub sha256: String,
    /// The hosts: `all`, `@<node-id>`, or a selector such as `tags=member`.
    #[arg(long)]
    pub target: String,
    /// How long to wait for your answer and the rollout, in seconds.
    #[arg(long, default_value_t = 3600)]
    pub wait_seconds: u64,
}

/// The arguments `aegis.edge.daemon.release` takes for `args`.
pub fn release_arguments(args: &ReleaseArgs) -> Result<Value> {
    if !args.url.starts_with("https://") {
        // The URL is not echoed: one can carry a credential.
        return Err(anyhow!("--url must be an https URL"));
    }
    let sha = args.sha256.trim();
    if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(anyhow!("--sha256 must be 64 hex digits"));
    }
    let target = super::selector::parse(&args.target)?;
    Ok(json!({
        "release": { "url": args.url, "sha256": sha.to_ascii_lowercase() },
        "target": serde_json::to_value(target)?,
    }))
}

pub async fn run(args: ReleaseArgs, host: &str, port: u16, output: OutputFormat) -> Result<()> {
    let workspace = crate::auth::explicit_workspace("aegis edge daemon release")?;
    let arguments = release_arguments(&args)?;
    let session = super::spoke::session(host, port, workspace).await?;
    let result = release(
        &session,
        arguments,
        Duration::from_secs(args.wait_seconds),
        Duration::from_secs(5),
    )
    .await?;
    if output.is_structured() {
        return render_serialized(output, &result);
    }
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

/// Call the gated tool and wait for the person's card: the release runs
/// only once it is approved in Zaru, never on this call alone. The answer
/// is the run's record; a decline, an expiry or a failure is an error.
pub(crate) async fn release(
    session: &SealSession,
    arguments: Value,
    wait: Duration,
    every: Duration,
) -> Result<Value> {
    match call_and_wait(session, TOOL, arguments, wait, every).await? {
        Outcome::Done(result) => {
            super::spoke::refused(TOOL, &result)?;
            Ok(result)
        }
        Outcome::Failed(error) => anyhow::bail!("Approved, and it failed: {error}"),
        Outcome::Declined => anyhow::bail!("Declined in Zaru. No host was changed."),
        Outcome::Expired => {
            anyhow::bail!("The request expired unanswered. No host was changed.")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::edge::{EdgeArgs, EdgeCommand};
    use crate::daemon::handlers::tool_approvals::as_listed;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        edge: EdgeArgs,
    }

    const SHA: &str = "b0004835762ec22f30916b6685a8f265065ca00e439344a88cc4c7a68ad6cac0";

    fn parsed(target: &str) -> Value {
        let cli = Cli::try_parse_from([
            "edge",
            "daemon",
            "release",
            "--url",
            &format!("https://api.myzaru.com/v1/edge/daemon-releases/self/{SHA}"),
            "--sha256",
            SHA,
            "--target",
            target,
        ])
        .unwrap();
        let EdgeCommand::Daemon(daemon) = cli.edge.command else {
            panic!("not edge daemon");
        };
        let Some(super::super::daemon::DaemonCommand::Release(args)) = daemon.command else {
            panic!("not edge daemon release");
        };
        release_arguments(&args).unwrap()
    }

    #[test]
    fn a_release_to_all_sends_the_url_the_sha256_and_the_target_all() {
        let args = parsed("all");
        assert_eq!(args["release"]["sha256"], SHA);
        assert_eq!(
            args["release"]["url"],
            format!("https://api.myzaru.com/v1/edge/daemon-releases/self/{SHA}")
        );
        // The tool's own form: "All", as aegis.edge.daemon.release takes it.
        assert_eq!(args["target"], json!("All"));
        // The tool resolves the tenant from the session; the CLI never sends one.
        assert!(args.get("tenant_id").is_none() && args.get("tenant").is_none());
    }

    #[test]
    fn a_release_to_one_node_or_a_selector_sends_that_target() {
        let node = parsed("@ea3fcadf-af4f-4ef2-8e8f-3a8abb6f73e9");
        assert_eq!(
            node["target"],
            json!({ "Node": "ea3fcadf-af4f-4ef2-8e8f-3a8abb6f73e9" })
        );
        let tagged = parsed("tags=member");
        assert!(tagged["target"].get("Selector").is_some(), "{tagged}");
    }

    #[test]
    fn a_release_without_an_https_url_or_a_sha256_of_64_hex_digits_is_refused() {
        let args = |url: &str, sha: &str| ReleaseArgs {
            url: url.into(),
            sha256: sha.into(),
            target: "all".into(),
            wait_seconds: 1,
        };
        assert!(release_arguments(&args("http://x/aegis", SHA)).is_err());
        assert!(release_arguments(&args("https://x/aegis", "abc")).is_err());
        assert!(release_arguments(&args("https://x/aegis", &"g".repeat(64))).is_err());
        assert!(release_arguments(&args("https://x/aegis", SHA)).is_ok());
    }

    #[test]
    fn a_release_without_a_target_does_not_parse() {
        assert!(Cli::try_parse_from([
            "edge",
            "daemon",
            "release",
            "--url",
            "https://x",
            "--sha256",
            SHA,
        ])
        .is_err());
    }

    #[test]
    fn edge_daemon_alone_still_runs_the_daemon_with_its_flags() {
        let cli = Cli::try_parse_from(["edge", "daemon", "--once"]).unwrap();
        let EdgeCommand::Daemon(daemon) = cli.edge.command else {
            panic!("not edge daemon");
        };
        assert!(daemon.command.is_none());
        assert!(daemon.once);
    }

    #[test]
    fn a_release_names_its_workspace_explicitly() {
        let refused =
            crate::auth::explicit_workspace_from(None, "aegis edge daemon release").unwrap_err();
        assert!(refused.to_string().contains("--workspace"), "{refused}");
    }

    /// The fake orchestrator: SEAL attest and invoke, the person's
    /// approvals, and the uncarded REST route, which must never be called.
    #[derive(Default)]
    struct Fake {
        paths: Vec<String>,
        invoked: Vec<Value>,
        decision: &'static str,
    }
    type Shared = std::sync::Arc<std::sync::Mutex<Fake>>;

    /// The list, as the orchestrator answers it: through `as_listed`.
    async fn listed(axum::extract::State(f): axum::extract::State<Shared>) -> axum::Json<Value> {
        axum::Json(json!({"requests": [as_listed(card(&f))]}))
    }

    /// The request by its id, whole, as the orchestrator answers it.
    async fn by_id(axum::extract::State(f): axum::extract::State<Shared>) -> axum::Json<Value> {
        axum::Json(json!({"request": card(&f)}))
    }

    /// The request's whole view, as the person's card holds it.
    fn card(f: &Shared) -> Value {
        let mut f = f.lock().unwrap();
        f.paths.push("approvals".into());
        match f.decision {
            "denied" => json!({"id": "ap-9", "status": "denied"}),
            _ => json!({"id": "ap-9", "status": "approved_once",
                        "result": {"hosts": [{"node_id": "n1", "ok": true}], "failed_hosts": 0}}),
        }
    }

    async fn serve(decision: &'static str) -> (Shared, u16) {
        use axum::extract::State;
        use axum::routing::{get, post};
        let fake: Shared = Default::default();
        fake.lock().unwrap().decision = decision;
        let app = axum::Router::new()
            .route(
                "/v1/seal/attest",
                post(|State(f): State<Shared>| async move {
                    f.lock().unwrap().paths.push("attest".into());
                    axum::Json(json!({"status": "ok", "security_token": "t"}))
                }),
            )
            .route(
                "/v1/seal/invoke",
                post(
                    |State(f): State<Shared>, axum::Json(e): axum::Json<Value>| async move {
                        let mut f = f.lock().unwrap();
                        f.paths.push("invoke".into());
                        f.invoked.push(e["payload"]["params"].clone());
                        axum::Json(json!({"status": "approval_pending", "approval_id": "ap-9"}))
                    },
                ),
            )
            .route("/v1/tool-approvals", get(listed))
            .route("/v1/tool-approvals/{id}", get(by_id))
            .route(
                "/v1/edge/daemon-releases",
                post(|State(f): State<Shared>| async move {
                    f.lock().unwrap().paths.push("UNCARDED".into());
                    axum::Json(json!({}))
                }),
            )
            .with_state(fake.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (fake, port)
    }

    async fn session(port: u16) -> SealSession {
        let client = crate::daemon::DaemonClient::new("127.0.0.1", port)
            .unwrap()
            .with_auth("person-access-token".to_string())
            .with_tenant(Some("t-465fa94f-36a6-464b-b82d-88f2bc07b03e".to_string()));
        SealSession::attest(client, "zaru-pro")
            .await
            .expect("attested")
    }

    #[tokio::test]
    async fn a_release_goes_through_the_card_and_a_declined_one_changes_nothing() {
        let (fake, port) = serve("denied").await;
        let s = session(port).await;
        let refused = release(
            &s,
            release_arguments(&ReleaseArgs {
                url: "https://x/aegis".into(),
                sha256: SHA.into(),
                target: "all".into(),
                wait_seconds: 5,
            })
            .unwrap(),
            Duration::from_secs(5),
            Duration::from_millis(10),
        )
        .await
        .unwrap_err();
        assert!(refused.to_string().contains("Declined"), "{refused}");
        let f = fake.lock().unwrap();
        assert_eq!(f.invoked.len(), 1, "the tool was called more than once");
        assert_eq!(f.invoked[0]["name"], TOOL);
        assert!(
            !f.paths.iter().any(|p| p == "UNCARDED"),
            "the release used the route that raises no card: {:?}",
            f.paths
        );
        assert!(
            f.paths.iter().any(|p| p == "approvals"),
            "the card was not waited for"
        );
    }

    #[tokio::test]
    async fn an_approved_release_answers_the_runs_record() {
        let (fake, port) = serve("approved").await;
        let s = session(port).await;
        let record = release(
            &s,
            json!({"target": "All", "release": {"url": "https://x/aegis", "sha256": SHA}}),
            Duration::from_secs(5),
            Duration::from_millis(10),
        )
        .await
        .unwrap();
        assert_eq!(record["failed_hosts"], 0);
        assert!(!fake.lock().unwrap().paths.iter().any(|p| p == "UNCARDED"));
    }
}

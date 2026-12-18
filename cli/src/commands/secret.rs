// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `aegis secret write|list|delete`: a person's secrets in the workspace the
//! CLI acts in (their own, or a team's chosen with `aegis workspace use`),
//! through the same tools and approval gate as Zaru and the MCP server
//! (`aegis.secret.write`, `aegis.secret.list`, `aegis.secret.delete`).
//!
//! A value is read from `--from-file` or standard input only: never from
//! an argument, where the shell history and the process list would hold it,
//! and never from a terminal, where it would be echoed. It is never printed.
//! A write or a delete waits for the person's answer in Zaru, under
//! Approvals, and says what it came to.
//!
//! # Architecture
//!
//! - **Layer:** Interface / Presentation Layer
//! - **Purpose:** Implements `aegis secret` subcommands

use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Subcommand, ValueEnum};
use colored::Colorize;
use serde_json::{json, Value};

use aegis_orchestrator_core::domain::secrets::SensitiveString;

use crate::daemon::seal_client::SealSession;
use crate::output::{render_serialized, OutputFormat};

/// The store a secret is kept in.
#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
pub enum SecretStore {
    /// `secrets/<path>`: what a workflow step names as `((secret.PATH#FIELD))`.
    Workspace,
    /// `host-states/<path>`: what a host state names as `path#field`.
    HostState,
}

impl SecretStore {
    fn as_str(self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::HostState => "host_state",
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum SecretCommand {
    /// Write one field of a secret. The value is read from --from-file, or
    /// from standard input when it is piped; it waits for your answer in
    /// Zaru, under Approvals.
    Write {
        /// The secret's path in the store (e.g. github/deploy).
        #[arg(value_name = "PATH")]
        path: String,
        /// The field to write.
        #[arg(long)]
        field: String,
        /// The store.
        #[arg(long, value_enum, default_value_t = SecretStore::Workspace)]
        store: SecretStore,
        /// A file holding the value (one trailing newline is dropped).
        #[arg(long, value_name = "FILE")]
        from_file: Option<PathBuf>,
        /// How long to wait for your answer, in seconds.
        #[arg(long, default_value_t = 900)]
        wait_seconds: u64,
    },
    /// List the entries under a path, and the field names at it (never a
    /// value).
    List {
        /// The path to list; the store's top when absent.
        #[arg(value_name = "PATH", default_value = "")]
        path: String,
        /// The store.
        #[arg(long, value_enum, default_value_t = SecretStore::Workspace)]
        store: SecretStore,
    },
    /// Delete a secret, or one field of it; it waits for your answer in
    /// Zaru, under Approvals.
    Delete {
        /// The secret's path in the store.
        #[arg(value_name = "PATH")]
        path: String,
        /// Only this field.
        #[arg(long)]
        field: Option<String>,
        /// The store.
        #[arg(long, value_enum, default_value_t = SecretStore::Workspace)]
        store: SecretStore,
        /// How long to wait for your answer, in seconds.
        #[arg(long, default_value_t = 900)]
        wait_seconds: u64,
    },
}

/// The value of a write: the file's contents (one trailing newline
/// dropped), else standard input when it is not a terminal. Never an
/// argument; a terminal is refused, since what is typed there is echoed.
pub(crate) fn read_value(
    from_file: Option<&Path>,
    stdin: &mut dyn Read,
    stdin_is_terminal: bool,
) -> Result<SensitiveString> {
    let mut raw = String::new();
    match from_file {
        Some(file) => {
            raw = std::fs::read_to_string(file)
                .with_context(|| format!("The value could not be read from {}", file.display()))?;
        }
        None if stdin_is_terminal => anyhow::bail!(
            "Give the value on standard input (e.g. `aegis secret write PATH --field F < value.txt`) or with --from-file; it is never read from an argument or typed at a terminal, where it would be echoed."
        ),
        None => {
            stdin
                .read_to_string(&mut raw)
                .context("The value could not be read from standard input")?;
        }
    }
    if raw.ends_with('\n') {
        raw.pop();
        if raw.ends_with('\r') {
            raw.pop();
        }
    }
    if raw.is_empty() {
        anyhow::bail!("The value is empty; nothing was sent.");
    }
    Ok(raw.into())
}

/// What a decided request came to, as the person reads it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Approved and run; its result.
    Done(Value),
    /// Approved and run, and the run failed.
    Failed(String),
    /// Declined.
    Declined,
    /// Expired unanswered.
    Expired,
}

/// The outcome a request's view (`GET /v1/tool-approvals/{id}`) shows, or `None`
/// while it waits, or while an approved call has not yet recorded its
/// result.
pub(crate) fn outcome_of(view: &Value) -> Option<Outcome> {
    let status = view.get("status").and_then(Value::as_str).unwrap_or("");
    match status {
        "denied" => Some(Outcome::Declined),
        "expired" => Some(Outcome::Expired),
        "pending" | "" => None,
        _ => {
            if let Some(error) = view.get("error").and_then(Value::as_str) {
                Some(Outcome::Failed(error.to_string()))
            } else {
                view.get("result")
                    .filter(|r| !r.is_null())
                    .map(|r| Outcome::Done(r.clone()))
            }
        }
    }
}

/// Wait for the answer to the request `approval_id`, reading it by its id in
/// the session's workspace every `every` until `wait` passes. The request
/// is read whole: the list leaves out a settled request's `result` (ADR-126,
/// Status tracking of 2026-12-13), so a wait on the list never ends.
pub(crate) async fn wait_for_answer(
    session: &SealSession,
    approval_id: &str,
    wait: Duration,
    every: Duration,
) -> Result<Outcome> {
    let client = session.client();
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        // A read the network, the gateway or the server fails (a 5xx, a 524
        // timeout) says nothing about the request, which still waits; only a
        // refusal (a 4xx) ends the wait. The deadline bounds the rest.
        let sent = client
            .request(
                reqwest::Method::GET,
                format!("{}/v1/tool-approvals/{approval_id}", client.base_url()),
            )
            .send()
            .await;
        let body: Option<Value> = match sent {
            Ok(response) if response.status().is_success() => response.json().await.ok(),
            Ok(response) if response.status().is_client_error() => {
                let status = response.status();
                let body: Value = response.json().await.unwrap_or(Value::Null);
                anyhow::bail!(
                    "Your approvals could not be read ({status}): {}",
                    crate::daemon::seal_client::refusal_sentence(&body)
                );
            }
            Ok(_) | Err(_) => None,
        };
        let found = body.as_ref().and_then(|b| b.get("request"));
        if let Some(outcome) = found.and_then(outcome_of) {
            return Ok(outcome);
        }
        if tokio::time::Instant::now() >= deadline {
            anyhow::bail!(
                "No answer within {} seconds. The request {approval_id} still waits in Zaru, under Approvals; it runs when you answer it there.",
                wait.as_secs()
            );
        }
        tokio::time::sleep(every).await;
    }
}

/// A gated call made and its answer waited for: the call's answer when it
/// was not gated, else what the person's decision came to.
pub(crate) async fn call_and_wait(
    session: &SealSession,
    tool: &str,
    arguments: Value,
    wait: Duration,
    every: Duration,
) -> Result<Outcome> {
    let answer = session.call_tool(tool, arguments).await?;
    if let Some(error) = answer.get("error").and_then(Value::as_str) {
        anyhow::bail!("{tool} was refused: {error}");
    }
    if answer.get("status").and_then(Value::as_str) != Some("approval_pending") {
        return Ok(Outcome::Done(answer));
    }
    let id = answer
        .get("approval_id")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            anyhow::anyhow!("{tool} waits for an answer the orchestrator did not name.")
        })?
        .to_string();
    eprintln!(
        "{} Waiting for your answer in Zaru, under Approvals (request {id})...",
        "»".dimmed()
    );
    wait_for_answer(session, &id, wait, every).await
}

/// Tell `outcome` of `what`; an outcome that changed nothing is an error.
fn report(outcome: Outcome, what: &str, output_format: OutputFormat) -> Result<()> {
    match outcome {
        Outcome::Done(result) => {
            if output_format.is_structured() {
                return render_serialized(output_format, &result);
            }
            println!("{} {what}: {}", "✓".green(), done_line(&result));
            Ok(())
        }
        Outcome::Failed(error) => anyhow::bail!("Approved, and it failed: {error}"),
        Outcome::Declined => anyhow::bail!("Declined in Zaru. Nothing was changed."),
        Outcome::Expired => anyhow::bail!("The request expired unanswered. Nothing was changed."),
    }
}

/// One line for a write's or a delete's result; never a value.
fn done_line(result: &Value) -> String {
    let path = result.get("path").and_then(Value::as_str).unwrap_or("");
    let field = result.get("field").and_then(Value::as_str);
    let at = match field {
        Some(f) if !f.is_empty() => format!("{path}#{f}"),
        _ => path.to_string(),
    };
    if result.get("written").and_then(Value::as_bool) == Some(true) {
        format!("written {at}")
    } else if let Some(deleted) = result.get("deleted") {
        format!("deleted {at} ({deleted})")
    } else {
        result.to_string()
    }
}

/// The lines of a listing: each entry, then each field as `#field`.
pub(crate) fn listing_lines(answer: &Value) -> Vec<String> {
    let strings = |key: &str| -> Vec<String> {
        answer
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect()
    };
    let mut lines = strings("entries");
    lines.extend(strings("fields").into_iter().map(|f| format!("#{f}")));
    lines
}

/// What an empty listing says, so it is never silent (finding F1).
pub(crate) fn empty_listing(path: &str, store: SecretStore, workspace: &str) -> String {
    let what = match store {
        SecretStore::Workspace => "secrets",
        SecretStore::HostState => "host-state secrets",
    };
    let path = path.trim_matches('/');
    if path.is_empty() {
        format!("No {what} in {workspace}.")
    } else {
        format!("No {what} under {path} in {workspace}.")
    }
}

async fn session_for(host: &str, port: u16) -> Result<SealSession> {
    crate::daemon::seal_client::person_session(host, port, crate::auth::selected_workspace()?).await
}

pub async fn handle_command(
    command: SecretCommand,
    host: &str,
    port: u16,
    output_format: OutputFormat,
) -> Result<()> {
    match command {
        SecretCommand::Write {
            path,
            field,
            store,
            from_file,
            wait_seconds,
        } => {
            let stdin = std::io::stdin();
            let terminal = stdin.is_terminal();
            let value = read_value(from_file.as_deref(), &mut stdin.lock(), terminal)?;
            let session = session_for(host, port).await?;
            let outcome = call_and_wait(
                &session,
                "aegis.secret.write",
                json!({
                    "store": store.as_str(),
                    "path": path,
                    "field": field,
                    // Read to send to the orchestrator, which holds it until
                    // the person's answer and never returns it.
                    "value": value.expose(),
                }),
                Duration::from_secs(wait_seconds),
                Duration::from_secs(3),
            )
            .await?;
            report(outcome, "Secret", output_format)
        }
        SecretCommand::List { path, store } => {
            let session = session_for(host, port).await?;
            let answer = session
                .call_tool(
                    "aegis.secret.list",
                    json!({ "store": store.as_str(), "path": path }),
                )
                .await?;
            if let Some(error) = answer.get("error").and_then(Value::as_str) {
                anyhow::bail!("aegis.secret.list was refused: {error}");
            }
            if output_format.is_structured() {
                return render_serialized(output_format, &answer);
            }
            let lines = listing_lines(&answer);
            if lines.is_empty() {
                let workspace = crate::commands::workspace::current_label(host, port).await?;
                println!("{}", empty_listing(&path, store, &workspace));
            }
            for line in lines {
                println!("{line}");
            }
            Ok(())
        }
        SecretCommand::Delete {
            path,
            field,
            store,
            wait_seconds,
        } => {
            let session = session_for(host, port).await?;
            let outcome = call_and_wait(
                &session,
                "aegis.secret.delete",
                json!({ "store": store.as_str(), "path": path, "field": field }),
                Duration::from_secs(wait_seconds),
                Duration::from_secs(3),
            )
            .await?;
            report(outcome, "Secret", output_format)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::handlers::tool_approvals::as_listed;
    use clap::Parser;
    use std::sync::{Arc, Mutex};

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        command: SecretCommand,
    }

    /// A value is never an argument (decision D6).
    #[test]
    fn a_write_takes_no_value_argument() {
        for args in [
            vec![
                "x",
                "write",
                "github/deploy",
                "--field",
                "token",
                "--value",
                "s3cr3t",
            ],
            vec![
                "x",
                "write",
                "github/deploy",
                "--field",
                "token",
                "--data",
                "{\"v\":1}",
            ],
            vec!["x", "write", "github/deploy", "s3cr3t", "--field", "token"],
        ] {
            assert!(
                Cli::try_parse_from(args.iter().copied()).is_err(),
                "a value was accepted as an argument: {args:?}"
            );
        }
        assert!(Cli::try_parse_from(["x", "write", "github/deploy", "--field", "token"]).is_ok());
    }

    #[test]
    fn the_value_comes_from_the_file_or_piped_standard_input_never_a_terminal() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("v");
        std::fs::write(&file, "from-file\n").unwrap();
        let mut empty: &[u8] = b"";
        assert_eq!(
            read_value(Some(&file), &mut empty, true).unwrap().expose(),
            "from-file"
        );
        let mut piped: &[u8] = b"from-stdin\n";
        assert_eq!(
            read_value(None, &mut piped, false).unwrap().expose(),
            "from-stdin"
        );
        let mut typed: &[u8] = b"typed";
        let refused = read_value(None, &mut typed, true).unwrap_err().to_string();
        assert!(refused.contains("--from-file"), "{refused}");
        let mut nothing: &[u8] = b"\n";
        assert!(read_value(None, &mut nothing, false).is_err());
    }

    #[test]
    fn the_outcome_is_the_decision_and_waits_for_an_approved_calls_result() {
        assert_eq!(outcome_of(&json!({"status": "pending"})), None);
        assert_eq!(
            outcome_of(&json!({"status": "approved_once", "result": null})),
            None
        );
        assert_eq!(
            outcome_of(&json!({"status": "approved_once", "result": {"written": true}})),
            Some(Outcome::Done(json!({"written": true})))
        );
        assert_eq!(
            outcome_of(&json!({"status": "approved_once", "error": "vault sealed"})),
            Some(Outcome::Failed("vault sealed".to_string()))
        );
        assert_eq!(
            outcome_of(&json!({"status": "denied"})),
            Some(Outcome::Declined)
        );
        assert_eq!(
            outcome_of(&json!({"status": "expired"})),
            Some(Outcome::Expired)
        );
    }

    /// An empty listing says so, naming the workspace (finding F1: it
    /// printed nothing).
    #[test]
    fn an_empty_listing_says_there_is_nothing_in_the_workspace() {
        let empty = json!({"store": "workspace", "path": "", "entries": [], "fields": []});
        assert!(listing_lines(&empty).is_empty());
        assert_eq!(
            empty_listing(
                "",
                SecretStore::Workspace,
                "the team workspace 100monkeys.ai"
            ),
            "No secrets in the team workspace 100monkeys.ai."
        );
        assert_eq!(
            empty_listing("github/", SecretStore::HostState, "your personal workspace"),
            "No host-state secrets under github in your personal workspace."
        );
        let some = json!({"entries": ["github/"], "fields": ["token"]});
        assert_eq!(
            listing_lines(&some),
            vec!["github/".to_string(), "#token".to_string()]
        );
    }

    #[derive(Default)]
    struct Fake {
        /// (path, x-tenant-id) of every request.
        seen: Vec<(String, Option<String>)>,
        /// The invoke payloads' arguments.
        arguments: Vec<Value>,
        /// How many approval reads answered "pending" before the decision.
        reads: usize,
    }

    type Shared = Arc<Mutex<Fake>>;

    fn tenant_of(headers: &axum::http::HeaderMap) -> Option<String> {
        headers
            .get("x-tenant-id")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    }

    async fn attest(
        axum::extract::State(fake): axum::extract::State<Shared>,
        headers: axum::http::HeaderMap,
    ) -> axum::Json<Value> {
        fake.lock()
            .unwrap()
            .seen
            .push(("/v1/seal/attest".into(), tenant_of(&headers)));
        axum::Json(json!({"status": "ok", "security_token": "Mk7-fake-session-token"}))
    }

    async fn invoke(
        axum::extract::State(fake): axum::extract::State<Shared>,
        headers: axum::http::HeaderMap,
        axum::Json(envelope): axum::Json<Value>,
    ) -> axum::Json<Value> {
        let mut f = fake.lock().unwrap();
        f.seen.push(("/v1/seal/invoke".into(), tenant_of(&headers)));
        f.arguments
            .push(envelope["payload"]["params"]["arguments"].clone());
        axum::Json(json!({
            "status": "approval_pending",
            "approval_id": "ap-1",
            "summary": "aegis.secret.write",
            "message": "This waits for your answer in Zaru Web, under Approvals.",
        }))
    }

    /// As the orchestrator's `GET /v1/tool-approvals` answers
    /// (`list_tool_approvals_handler`): no `status`, or an empty one, lists
    /// every request; a status `ToolApprovalStatus::parse` does not know is
    /// refused 400 "Unknown status '…'".
    async fn approvals(
        axum::extract::State(fake): axum::extract::State<Shared>,
        headers: axum::http::HeaderMap,
        axum::extract::Query(query): axum::extract::Query<
            std::collections::HashMap<String, String>,
        >,
    ) -> Result<axum::Json<Value>, (axum::http::StatusCode, axum::Json<Value>)> {
        if let Some(text) = query.get("status").filter(|t| !t.is_empty()) {
            if aegis_orchestrator_core::domain::tool_approval::ToolApprovalStatus::parse(text)
                .is_none()
            {
                return Err((
                    axum::http::StatusCode::BAD_REQUEST,
                    axum::Json(json!({"error": format!("Unknown status '{text}'")})),
                ));
            }
        }
        let view = read_now(&fake, "/v1/tool-approvals", &headers);
        Ok(axum::Json(json!({"requests": [as_listed(view)]})))
    }

    /// As the orchestrator's `GET /v1/tool-approvals/{id}` answers
    /// (`read_tool_approval_handler`): the request whole, settled or not.
    async fn approval(
        axum::extract::State(fake): axum::extract::State<Shared>,
        headers: axum::http::HeaderMap,
        axum::extract::Path(id): axum::extract::Path<String>,
    ) -> Result<axum::Json<Value>, axum::http::StatusCode> {
        if id != "ap-1" {
            return Err(axum::http::StatusCode::NOT_FOUND);
        }
        let view = read_now(&fake, "/v1/tool-approvals/{id}", &headers);
        Ok(axum::Json(json!({"request": view})))
    }

    /// The request's whole view at this read: pending at the first, then
    /// approved with the write's result.
    fn read_now(fake: &Shared, route: &str, headers: &axum::http::HeaderMap) -> Value {
        let mut f = fake.lock().unwrap();
        f.seen.push((route.into(), tenant_of(headers)));
        f.reads += 1;
        if f.reads < 2 {
            json!({"id": "ap-1", "status": "pending", "arguments": {"path": "github/deploy"}})
        } else {
            json!({"id": "ap-1", "status": "approved_once",
                   "arguments": {"path": "github/deploy"},
                   "result": {"written": true, "store": "workspace", "path": "secrets/github/deploy", "field": "token"}})
        }
    }

    /// A write in a team workspace is attested, called and waited for in
    /// the team's tenant; the value goes in the signed call and nowhere
    /// else; the answer is what the decision came to (decisions D5, D6).
    #[tokio::test]
    async fn a_write_in_a_team_workspace_waits_for_the_decision_and_reports_it() {
        let fake: Shared = Default::default();
        let app = axum::Router::new()
            .route("/v1/seal/attest", axum::routing::post(attest))
            .route("/v1/seal/invoke", axum::routing::post(invoke))
            .route("/v1/tool-approvals", axum::routing::get(approvals))
            .route("/v1/tool-approvals/{id}", axum::routing::get(approval))
            .with_state(fake.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let team = "t-465fa94f-36a6-464b-b82d-88f2bc07b03e";
        let client = crate::daemon::DaemonClient::new("127.0.0.1", addr.port())
            .unwrap()
            .with_auth("person-access-token".to_string())
            .with_tenant(Some(team.to_string()));
        let session = SealSession::attest(client, "zaru-pro")
            .await
            .expect("attested");

        let outcome = call_and_wait(
            &session,
            "aegis.secret.write",
            json!({"store": "workspace", "path": "github/deploy", "field": "token", "value": "Mk7-secret-value"}),
            Duration::from_secs(5),
            Duration::from_millis(10),
        )
        .await
        .expect("answered");

        assert_eq!(
            outcome,
            Outcome::Done(
                json!({"written": true, "store": "workspace", "path": "secrets/github/deploy", "field": "token"})
            )
        );
        let f = fake.lock().unwrap();
        assert!(
            f.seen
                .iter()
                .all(|(_, tenant)| tenant.as_deref() == Some(team)),
            "a call was made outside the team workspace: {:?}",
            f.seen
        );
        assert_eq!(f.arguments.len(), 1, "the write was sent more than once");
        assert_eq!(f.arguments[0]["value"], "Mk7-secret-value");
        assert!(f.reads >= 2, "the answer was not waited for");
    }

    /// The approval reads answer `first` (a status code) the first time,
    /// then pending, then the decision.
    async fn session_whose_first_read_answers(first: u16) -> (SealSession, Shared) {
        let fake: Shared = Default::default();
        // Both reads answer as the orchestrator does: the list through
        // `as_listed`, the request by its id whole.
        fn view_at(fake: &Shared, first: u16) -> Result<Value, axum::http::StatusCode> {
            let mut f = fake.lock().unwrap();
            f.reads += 1;
            match f.reads {
                1 => Err(axum::http::StatusCode::from_u16(first).unwrap()),
                2 => Ok(json!({"id": "ap-1", "status": "pending"})),
                _ => Ok(json!({"id": "ap-1", "status": "approved_once",
                    "result": {"written": true, "path": "secrets/a", "field": "f"}})),
            }
        }
        let listed = move |axum::extract::State(fake): axum::extract::State<Shared>| async move {
            view_at(&fake, first).map(|v| axum::Json(json!({"requests": [as_listed(v)]})))
        };
        let by_id = move |axum::extract::State(fake): axum::extract::State<Shared>| async move {
            view_at(&fake, first).map(|v| axum::Json(json!({"request": v})))
        };
        let app = axum::Router::new()
            .route("/v1/seal/attest", axum::routing::post(attest))
            .route("/v1/tool-approvals", axum::routing::get(listed))
            .route("/v1/tool-approvals/{id}", axum::routing::get(by_id))
            .with_state(fake.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let client = crate::daemon::DaemonClient::new("127.0.0.1", addr.port())
            .unwrap()
            .with_auth("person-access-token".to_string());
        let session = SealSession::attest(client, "zaru-pro")
            .await
            .expect("attested");
        (session, fake)
    }

    /// A read the gateway or the server fails (a 524 timeout, a 502, a 503)
    /// says nothing about the request, which still waits: the wait goes on
    /// and reports the decision, rather than abandoning an approved write.
    #[tokio::test]
    async fn a_failed_read_of_the_approvals_does_not_end_the_wait() {
        for status in [524, 502, 503, 500] {
            let (session, fake) = session_whose_first_read_answers(status).await;
            let outcome = wait_for_answer(
                &session,
                "ap-1",
                Duration::from_secs(5),
                Duration::from_millis(10),
            )
            .await
            .unwrap_or_else(|e| panic!("a {status} ended the wait: {e}"));
            assert_eq!(
                outcome,
                Outcome::Done(json!({"written": true, "path": "secrets/a", "field": "f"}))
            );
            assert!(fake.lock().unwrap().reads >= 3);
        }
    }

    /// A refusal is an answer about the person, not a passing failure: it
    /// ends the wait at once.
    #[tokio::test]
    async fn a_refused_read_of_the_approvals_ends_the_wait() {
        for status in [401, 403, 404] {
            let (session, fake) = session_whose_first_read_answers(status).await;
            let error = wait_for_answer(
                &session,
                "ap-1",
                Duration::from_secs(5),
                Duration::from_millis(10),
            )
            .await
            .expect_err("a refusal was waited through");
            assert!(error.to_string().contains(&status.to_string()), "{error}");
            assert_eq!(fake.lock().unwrap().reads, 1);
        }
    }
}

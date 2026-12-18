// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `aegis seal invoke` and `aegis seal send`: one tool call over a SEAL
//! session, by name, at the orchestrator or at another SEAL endpoint (a SEAL
//! gateway).
//!
//! `invoke` attests a session at the orchestrator as the signed-in person,
//! signs the call's envelope and sends it; with `--envelope-out` it writes
//! the signed envelope to a file and sends nothing. `send` sends an envelope
//! from a file as the file gives it. Together they show what an endpoint
//! answers to an envelope: one it accepts, or one changed after signing.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use chrono::Utc;
use clap::Subcommand;
use serde_json::Value;

use crate::daemon::seal_client::{person_session, post_envelope, SealSession};
use crate::daemon::DaemonClient;
use crate::output::{render_serialized, OutputFormat};

#[derive(Debug, Subcommand)]
pub enum SealCommand {
    /// Call one tool over a SEAL session and print its answer. The session
    /// is attested at the orchestrator, as you, in the workspace you act in.
    Invoke {
        /// The tool's name, for example `aegis.agent.list`.
        tool: String,
        /// The tool's arguments, a JSON object.
        #[arg(long, default_value = "{}")]
        arguments: String,
        /// The base URL of another SEAL endpoint to send the call to (a SEAL
        /// gateway), instead of the orchestrator. It is sent the envelope
        /// and nothing else of your session.
        #[arg(long, value_name = "URL")]
        url: Option<String>,
        /// Write the signed envelope to this file and send nothing. The file
        /// holds the session's token: it is yours alone to read.
        #[arg(long, value_name = "FILE")]
        envelope_out: Option<PathBuf>,
    },
    /// Send the envelope in a file, as the file gives it, and print the
    /// answer.
    Send {
        /// A file `aegis seal invoke --envelope-out` wrote.
        file: PathBuf,
        /// The base URL of another SEAL endpoint to send it to (a SEAL
        /// gateway), instead of the orchestrator.
        #[arg(long, value_name = "URL")]
        url: Option<String>,
    },
}

/// A tool's arguments as `--arguments` gives them: a JSON object.
pub(crate) fn parse_arguments(text: &str) -> Result<Value> {
    let value: Value = serde_json::from_str(text).context("--arguments is not JSON")?;
    if !value.is_object() {
        bail!("--arguments is a JSON object, for example '{{\"name\": \"web\"}}'.");
    }
    Ok(value)
}

/// Sign a call of `tool` with `arguments` on `session`. With `envelope_out`
/// the envelope is written there and nothing is sent: `None`. Otherwise it
/// is sent to the orchestrator, or to the SEAL endpoint at `url`: the answer.
pub(crate) async fn invoke(
    session: &SealSession,
    tool: &str,
    arguments: Value,
    url: Option<&str>,
    envelope_out: Option<&Path>,
) -> Result<Option<Value>> {
    let envelope = session.tool_envelope(tool, arguments, Utc::now())?;
    if let Some(path) = envelope_out {
        write_envelope(path, &envelope)?;
        return Ok(None);
    }
    let (status, body) = post_envelope(session.client(), url, &envelope).await?;
    answer_of(status, body).map(Some)
}

/// Send the envelope `file` holds, as it gives it, to the orchestrator over
/// `client`, or to the SEAL endpoint at `url`: the answer.
pub(crate) async fn send(client: &DaemonClient, url: Option<&str>, file: &Path) -> Result<Value> {
    let text = std::fs::read_to_string(file)
        .with_context(|| format!("Failed to read {}", file.display()))?;
    let envelope: Value = serde_json::from_str(&text)
        .with_context(|| format!("{} does not hold a JSON envelope", file.display()))?;
    let (status, body) = post_envelope(client, url, &envelope).await?;
    answer_of(status, body)
}

/// The endpoint's answer, or its refusal as it gave it: the status and the
/// whole body, so a refusal's own code and message are read as sent.
fn answer_of(status: reqwest::StatusCode, body: Value) -> Result<Value> {
    if !status.is_success() {
        bail!("The envelope was refused ({status}): {body}");
    }
    Ok(body)
}

/// Write `envelope` to `path`, readable and writable by its owner alone: it
/// holds the session's token.
fn write_envelope(path: &Path, envelope: &Value) -> Result<()> {
    use std::io::Write;
    let text =
        serde_json::to_string_pretty(envelope).context("Failed to serialize the envelope")?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("Failed to open {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // A file that was already there keeps its mode unless it is set.
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("Failed to restrict {}", path.display()))?;
    }
    file.write_all(text.as_bytes())
        .with_context(|| format!("Failed to write {}", path.display()))
}

fn show(output: OutputFormat, answer: &Value) -> Result<()> {
    if output.is_structured() {
        return render_serialized(output, answer);
    }
    println!(
        "{}",
        serde_json::to_string_pretty(answer).context("Failed to serialize the answer")?
    );
    Ok(())
}

pub async fn run(cmd: SealCommand, host: &str, port: u16, output: OutputFormat) -> Result<()> {
    match cmd {
        SealCommand::Invoke {
            tool,
            arguments,
            url,
            envelope_out,
        } => {
            let arguments = parse_arguments(&arguments)?;
            let workspace = crate::auth::selected_workspace()?;
            let session = person_session(host, port, workspace).await?;
            let answer = invoke(
                &session,
                &tool,
                arguments,
                url.as_deref(),
                envelope_out.as_deref(),
            )
            .await?;
            match (answer, envelope_out) {
                (Some(answer), _) => show(output, &answer),
                (None, Some(path)) => {
                    println!(
                        "Wrote the signed envelope to {}. Nothing was sent. It holds the session's token, and an endpoint refuses it once it is no longer fresh: send it now with `aegis seal send`.",
                        path.display()
                    );
                    Ok(())
                }
                (None, None) => Ok(()),
            }
        }
        SealCommand::Send { file, url } => {
            let mut client = DaemonClient::new(host, port)?;
            if url.is_none() {
                // The orchestrator's route takes the session's bearer and
                // workspace beside the envelope; another endpoint is sent
                // the envelope alone.
                client = client
                    .with_auth(crate::auth::require_key().await?)
                    .with_tenant(crate::auth::selected_workspace()?);
            }
            let answer = send(&client, url.as_deref(), &file).await?;
            show(output, &answer)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aegis_orchestrator_core::domain::seal_session::EnvelopeVerifier;
    use aegis_orchestrator_core::infrastructure::seal::envelope::SealEnvelope;
    use base64::Engine;
    use clap::Parser;
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        command: SealCommand,
    }

    /// A fake SEAL endpoint: attest and invoke.
    #[derive(Default)]
    struct Fake {
        /// The key the last attest bound.
        public_key: Vec<u8>,
        attests: usize,
        /// Each envelope sent to invoke, and whether a bearer came with it.
        invokes: Vec<(Value, bool)>,
    }
    type Shared = Arc<Mutex<Fake>>;

    /// Whether `envelope`'s signature is `public_key`'s, by the
    /// orchestrator's own verifier.
    fn verifies(envelope: &Value, public_key: &[u8]) -> bool {
        let text = |k: &str| envelope[k].as_str().unwrap_or_default().to_string();
        SealEnvelope {
            protocol: text("protocol"),
            security_token: text("security_token").into(),
            signature: text("signature"),
            payload: envelope["payload"].clone(),
            timestamp: text("timestamp"),
        }
        .verify_signature(public_key)
        .is_ok()
    }

    /// Serve a fake endpoint: what it sees, a signed-in client for it, and
    /// its base URL. An envelope whose signature is not the attested key's
    /// is refused as a SEAL gateway refuses it.
    async fn serve() -> (Shared, DaemonClient, String) {
        use axum::extract::State;
        use axum::http::{header::AUTHORIZATION, HeaderMap, StatusCode};
        use axum::routing::post;
        let fake: Shared = Default::default();
        let app = axum::Router::new()
            .route(
                "/v1/seal/attest",
                post(
                    |State(f): State<Shared>, axum::Json(b): axum::Json<Value>| async move {
                        let mut f = f.lock().unwrap();
                        f.attests += 1;
                        f.public_key = base64::engine::general_purpose::STANDARD
                            .decode(b["public_key"].as_str().unwrap_or_default())
                            .unwrap_or_default();
                        axum::Json(json!({"status": "ok", "security_token": "t"}))
                    },
                ),
            )
            .route(
                "/v1/seal/invoke",
                post(
                    |State(f): State<Shared>,
                     headers: HeaderMap,
                     axum::Json(e): axum::Json<Value>| async move {
                        let mut f = f.lock().unwrap();
                        f.invokes
                            .push((e.clone(), headers.contains_key(AUTHORIZATION)));
                        if !verifies(&e, &f.public_key) {
                            return (
                                StatusCode::UNAUTHORIZED,
                                axum::Json(json!({"error": {
                                    "code": 1002,
                                    "message": "signature verification failed",
                                }})),
                            );
                        }
                        (
                            StatusCode::OK,
                            axum::Json(json!({"result": {
                                "called": e["payload"]["params"]["name"],
                            }})),
                        )
                    },
                ),
            )
            .with_state(fake.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = DaemonClient::new("127.0.0.1", port)
            .unwrap()
            .with_auth("person-access-token".to_string());
        (fake, client, format!("http://127.0.0.1:{port}"))
    }

    async fn attested(client: &DaemonClient) -> SealSession {
        SealSession::attest(client.clone(), "zaru-pro")
            .await
            .expect("attested")
    }

    fn read(path: &Path) -> Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    const TOOL: &str = "aegis.agent.list";

    /// `aegis seal invoke <tool>` calls the tool over the session and
    /// answers what the orchestrator answered.
    #[tokio::test]
    async fn invoke_calls_the_tool_over_seal_and_answers_what_the_endpoint_answered() {
        let (fake, client, _) = serve().await;
        let session = attested(&client).await;
        let answer = invoke(&session, TOOL, json!({"limit": 5}), None, None)
            .await
            .unwrap();
        assert_eq!(answer, Some(json!({"result": {"called": TOOL}})));
        let f = fake.lock().unwrap();
        assert_eq!(f.invokes.len(), 1);
        let (envelope, bearer) = &f.invokes[0];
        assert!(verifies(envelope, &f.public_key));
        assert_eq!(
            envelope["payload"]["params"],
            json!({"name": TOOL, "arguments": {"limit": 5}})
        );
        assert!(*bearer, "the orchestrator's route is sent the bearer");
    }

    /// `--envelope-out` writes the signed envelope, for its owner alone to
    /// read, and sends nothing.
    #[tokio::test]
    async fn invoke_with_envelope_out_writes_the_signed_envelope_and_sends_nothing() {
        let (fake, client, _) = serve().await;
        let session = attested(&client).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("envelope.json");
        let answer = invoke(&session, TOOL, json!({}), None, Some(&path))
            .await
            .unwrap();
        assert_eq!(answer, None);
        let written = read(&path);
        let f = fake.lock().unwrap();
        assert!(f.invokes.is_empty(), "nothing is sent");
        assert!(verifies(&written, &f.public_key));
        assert_eq!(
            written["payload"]["params"],
            json!({"name": TOOL, "arguments": {}})
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    /// `aegis seal send <file>` sends the envelope the file holds, as it
    /// holds it.
    #[tokio::test]
    async fn send_sends_a_written_envelope_as_the_file_gives_it() {
        let (fake, client, _) = serve().await;
        let session = attested(&client).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("envelope.json");
        invoke(&session, TOOL, json!({}), None, Some(&path))
            .await
            .unwrap();
        let answer = send(&client, None, &path).await.unwrap();
        assert_eq!(answer, json!({"result": {"called": TOOL}}));
        let f = fake.lock().unwrap();
        assert_eq!(f.invokes.len(), 1);
        assert_eq!(f.invokes[0].0, read(&path));
    }

    /// An envelope changed after it was signed is sent as it stands, and the
    /// endpoint's own refusal is the error: its status and its body.
    #[tokio::test]
    async fn an_envelope_changed_after_signing_is_refused_with_the_endpoints_own_answer() {
        let (fake, client, _) = serve().await;
        let session = attested(&client).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("envelope.json");
        invoke(&session, TOOL, json!({}), None, Some(&path))
            .await
            .unwrap();
        let mut changed = read(&path);
        let b64 = base64::engine::general_purpose::STANDARD;
        let mut signature = b64.decode(changed["signature"].as_str().unwrap()).unwrap();
        signature[0] ^= 1;
        changed["signature"] = json!(b64.encode(signature));
        std::fs::write(&path, changed.to_string()).unwrap();
        let refused = send(&client, None, &path).await.unwrap_err().to_string();
        assert!(refused.contains("401"), "{refused}");
        assert!(
            refused.contains("signature verification failed"),
            "{refused}"
        );
        let f = fake.lock().unwrap();
        assert_eq!(f.invokes.len(), 1);
        assert_eq!(f.invokes[0].0, changed, "sent as the file gives it");
    }

    /// With `--url` the session is attested at the orchestrator and the
    /// envelope goes to the other endpoint, which is never sent the bearer.
    #[tokio::test]
    async fn another_endpoint_is_sent_the_envelope_and_never_the_bearer() {
        let (orchestrator, client, _) = serve().await;
        let (gateway, _, gateway_url) = serve().await;
        let session = attested(&client).await;
        let attested_key = orchestrator.lock().unwrap().public_key.clone();
        gateway.lock().unwrap().public_key = attested_key;
        let answer = invoke(&session, TOOL, json!({}), Some(&gateway_url), None)
            .await
            .unwrap();
        assert_eq!(answer, Some(json!({"result": {"called": TOOL}})));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("envelope.json");
        invoke(&session, TOOL, json!({}), None, Some(&path))
            .await
            .unwrap();
        send(&client, Some(&gateway_url), &path).await.unwrap();
        let o = orchestrator.lock().unwrap();
        let g = gateway.lock().unwrap();
        assert_eq!(o.attests, 1);
        assert!(
            o.invokes.is_empty(),
            "nothing is invoked at the orchestrator"
        );
        assert_eq!(g.attests, 0);
        assert_eq!(g.invokes.len(), 2);
        assert!(
            g.invokes.iter().all(|(_, bearer)| !bearer),
            "the other endpoint was sent the bearer"
        );
    }

    /// The commands parse as documented, and `--arguments` is a JSON object.
    #[test]
    fn the_commands_parse_and_arguments_are_a_json_object() {
        let cli = Cli::try_parse_from([
            "aegis",
            "invoke",
            TOOL,
            "--arguments",
            "{\"limit\": 5}",
            "--url",
            "https://seal.example.com",
            "--envelope-out",
            "envelope.json",
        ])
        .unwrap();
        let SealCommand::Invoke {
            tool,
            arguments,
            url,
            envelope_out,
        } = cli.command
        else {
            panic!("invoke");
        };
        assert_eq!(tool, TOOL);
        assert_eq!(parse_arguments(&arguments).unwrap(), json!({"limit": 5}));
        assert_eq!(url.as_deref(), Some("https://seal.example.com"));
        assert_eq!(envelope_out, Some(PathBuf::from("envelope.json")));

        let cli = Cli::try_parse_from(["aegis", "invoke", TOOL]).unwrap();
        let SealCommand::Invoke { arguments, .. } = cli.command else {
            panic!("invoke");
        };
        assert_eq!(parse_arguments(&arguments).unwrap(), json!({}));

        let cli = Cli::try_parse_from(["aegis", "send", "envelope.json"]).unwrap();
        assert!(matches!(cli.command, SealCommand::Send { url: None, .. }));

        let refused = parse_arguments("[1]").unwrap_err().to_string();
        assert!(refused.contains("JSON object"), "{refused}");
        assert!(parse_arguments("{").is_err());
    }
}

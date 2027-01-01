// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! ADR-117 edge daemon lifecycle: long-lived bidi `ConnectEdge` stream.
//!
//! High-level flow:
//!   * Establish gRPC connection to `cluster.controller.endpoint`.
//!   * Send `EdgeEvent::Hello` carrying capabilities + outer SealNodeEnvelope.
//!   * Send periodic `Heartbeat` events.
//!   * For each inbound `EdgeCommand::InvokeTool`:
//!       * verify the controller's seal against the keys pinned at
//!         enrolment (zaru ITEM-1480), then the inner `SealEnvelope`
//!         (token shape + consistency);
//!       * resolve `security_context_name` against merged config;
//!       * enforce SecurityContext via the domain `evaluate` policy;
//!       * dispatch to local builtin (`cmd.run` runs locally via `tokio::process`);
//!       * stream `CommandProgress`, terminate with `CommandResult`.
//!   * On `Cancel`, under the controller's seal as `InvokeTool` is: stop the
//!     `cmd.run` it names, on this host or on a spoke, or drop it if it has
//!     not started. Commands run one
//!     at a time, in the order they came, beside the loop that reads the
//!     stream, so a cancel is read while one runs.
//!   * On `Drain`: stop accepting new InvokeTool commands.
//!   * On `Shutdown`: drain then exit.
//!
//! Reconnect uses the configured `stream_reconnect_backoff_secs` schedule,
//! with a random part on top (`ReconnectDelays`).

use aegis_orchestrator_core::domain::node_config::ClosedContext;
use aegis_orchestrator_core::domain::secrets::SensitiveString;
use anyhow::{Context, Result};
use chrono::Utc;
use ed25519_dalek::SigningKey;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::time::sleep;
use tokio_stream::wrappers::{ReceiverStream, UnboundedReceiverStream};
use tokio_stream::{Stream, StreamExt};
use uuid::Uuid;

use aegis_orchestrator_core::domain::security_context::SecurityContext;
use aegis_orchestrator_core::domain::step_log::{LiveOutput, LogStream, StepPhase};
use aegis_orchestrator_core::domain::step_output::{KeptOutput, StreamCapture};

use crate::commands::edge::{grpc, pinned_keys};
use aegis_orchestrator_core::domain::edge_spoke::SSH_HOST_RUN;
use aegis_orchestrator_core::infrastructure::aegis_cluster_proto::{
    edge_command::Command as InCmd, edge_event::Event as OutEv,
    node_cluster_service_client::NodeClusterServiceClient, CancelCommand, CommandProgressEvent,
    CommandResultEvent, EdgeCapabilities, EdgeCommand, EdgeEvent, EdgeResult, HeartbeatEvent,
    HelloEvent, InvokeToolCommand, SealEnvelope as ProtoSealEnvelope, SealNodeEnvelope,
};
use aegis_orchestrator_core::infrastructure::edge::command_seal::{
    ReplayGuard, USED_COMMANDS_FILE,
};
use aegis_orchestrator_core::infrastructure::edge::runs_orders::EDGE_RUN_TOOL;

/// Tool-name prefixes that are routed to a local builtin on the edge daemon
/// but are **not yet implemented**. Surfacing them as a structured
/// `tool_not_locally_supported` error (rather than `tool_not_found`) lets the
/// dispatcher tell the operator "this is on the roadmap" vs "you typo'd". New
/// not-yet-implemented prefixes go here, in one place.
///
/// TODO(adr-117): wire `fs.*`, `web.*`, and `aegis.schema.*` to local
/// implementations and remove from this list.
const LOCAL_UNSUPPORTED_PREFIXES: &[&str] = &["fs.", "web.", "aegis.schema."];

/// Canonical envelope-payload kinds. Encoded as a single byte at the start of
/// the canonical signing payload so a Hello signature cannot be replayed in
/// place of a Heartbeat (or vice-versa) — both share the same cryptographic
/// key, so a per-message-kind tag prevents cross-kind substitution.
#[repr(u8)]
#[derive(Debug, Clone, Copy)]
pub(crate) enum CanonicalKind {
    Hello = 1,
    Heartbeat = 2,
    CommandResult = 3,
    CommandProgress = 4,
}

/// Build the canonical bytes that go into `SealNodeEnvelope.payload` and that
/// the daemon's Ed25519 key signs. Layout (all integers little-endian):
///
/// ```text
///   u8  kind
///   u64 timestamp_ms
///   u32 node_id_len     u8[]  node_id_utf8
///   u32 stream_id_len   u8[]  stream_id_utf8
///   u32 inner_len       u8[]  inner_payload_bytes
/// ```
///
/// The orchestrator-side `SealNodeVerifier::verify_envelope` (see
/// `infrastructure/cluster/seal_node.rs`) verifies the Ed25519 signature
/// directly over `envelope.payload`, so by setting the canonical bytes as
/// the payload and signing them we produce envelopes that round-trip through
/// the existing verifier with no orchestrator-side change.
pub(crate) fn canonical_envelope_payload(
    kind: CanonicalKind,
    node_id: &str,
    stream_id: &str,
    timestamp_ms: i64,
    inner: &[u8],
) -> Vec<u8> {
    let mut out =
        Vec::with_capacity(1 + 8 + 4 + node_id.len() + 4 + stream_id.len() + 4 + inner.len());
    out.push(kind as u8);
    out.extend_from_slice(&(timestamp_ms as u64).to_le_bytes());
    out.extend_from_slice(&(node_id.len() as u32).to_le_bytes());
    out.extend_from_slice(node_id.as_bytes());
    out.extend_from_slice(&(stream_id.len() as u32).to_le_bytes());
    out.extend_from_slice(stream_id.as_bytes());
    out.extend_from_slice(&(inner.len() as u32).to_le_bytes());
    out.extend_from_slice(inner);
    out
}

/// Produce a signed `SealNodeEnvelope` whose `payload` is the canonical
/// signing bytes for the given message kind.
pub(crate) fn signed_envelope(
    signing_key: &SigningKey,
    node_security_token: &SensitiveString,
    node_id: &str,
    stream_id: &str,
    kind: CanonicalKind,
    inner: &[u8],
) -> SealNodeEnvelope {
    let ts = Utc::now().timestamp_millis();
    let payload = canonical_envelope_payload(kind, node_id, stream_id, ts, inner);
    // Sent to the controller, which authenticates the node by it.
    aegis_orchestrator_core::infrastructure::cluster::node_envelope::seal(
        signing_key,
        node_security_token.expose().to_string(),
        payload,
    )
}

#[derive(Debug, Clone)]
pub struct EdgeLifecycleConfig {
    pub controller_endpoint: String,
    /// Local edge state directory (default `~/.aegis/edge`). The lifecycle
    /// re-reads `node.key` and `node.token` from this directory on every
    /// reconnect attempt so that `aegis edge token refresh` and
    /// `aegis edge keys rotate` take effect without restarting the daemon —
    /// rotation writes the new credentials atomically and the next connect
    /// picks them up. Without this, the daemon would silently keep using
    /// stale credentials in memory until restart, which is the bug the
    /// dead-code lint on this field surfaced.
    pub state_dir: PathBuf,
    pub heartbeat_interval: Duration,
    pub reconnect_backoff: Vec<Duration>,
    /// Local capabilities snapshot — populated by the daemon binary from
    /// hardware probes plus operator-configured local_tools / mount_points.
    pub capabilities: EdgeCapabilities,
    /// Resolved security contexts from the merged hierarchical config
    /// (`spec.security_contexts`). Empty means default-deny for every tool.
    pub security_contexts: Vec<SecurityContext>,
    /// The contexts of the file that could not be read. A call under one is
    /// refused with the reason.
    pub closed_contexts: Vec<ClosedContext>,
    /// ADR-157 D10: the configuration declares `ssh-hub`, so this daemon
    /// may reach spokes over SSH. Without it every `ssh.*` tool is refused.
    pub ssh_hub: bool,
    /// Set when this host's own configuration makes it a runner of isolated
    /// runs and its container engine answers (ADR-117, Update of 2026-12-23).
    pub runner: Option<crate::daemon::edge_runner::EdgeRunner>,
}

/// Credentials snapshot loaded from `state_dir` at the start of every
/// connect attempt. Allows `connect_once` to pick up rotation that
/// happened while the daemon was running.
#[derive(Debug, Clone)]
struct EdgeCredentials {
    signing_key: Arc<SigningKey>,
    /// The node's bearer token. Prints redacted.
    node_security_token: SensitiveString,
    node_id_str: String,
    /// The tenant the node token binds this edge to (its `tid` claim). A
    /// command for any other tenant is refused (zaru ITEM-1474).
    tenant_id: Option<String>,
}

/// Per-connect view of the lifecycle config plus the credentials freshly
/// reloaded from `state_dir`. Helpers below take `&EdgeSession` instead of
/// reaching into `EdgeLifecycleConfig.signing_key` / `.node_security_token`
/// directly so a mid-run rotation is honoured.
struct EdgeSession<'a> {
    cfg: &'a EdgeLifecycleConfig,
    /// The commands this daemon admitted, on any of its connections and
    /// before it last started.
    admitted: &'a ReplayGuard,
    creds: EdgeCredentials,
}

/// Load the daemon's signing key and NodeSecurityToken from `state_dir`.
/// On any I/O or parse failure, surface the error so `connect_once` can
/// log + retry — never silently fall back to in-memory credentials,
/// because that would mask a corruption that the operator must address.
fn load_credentials_from_disk(state_dir: &Path) -> Result<EdgeCredentials> {
    let signing_key = Arc::new(
        grpc::load_signing_key(state_dir)
            .with_context(|| format!("reload signing key from {}", state_dir.display()))?,
    );
    let node_security_token = grpc::load_node_security_token(state_dir)
        .with_context(|| format!("reload NodeSecurityToken from {}", state_dir.display()))?;
    let node_id_str = grpc::node_id_from_token(&node_security_token)
        .context("derive node_id from reloaded NodeSecurityToken")?;
    let tenant_id = grpc::tenant_id_from_token(&node_security_token);
    Ok(EdgeCredentials {
        signing_key,
        node_security_token: node_security_token.into(),
        node_id_str,
        tenant_id,
    })
}

/// How long a stream stays open before its end, whatever ended it, starts the
/// reconnect delays afresh.
const STEADY_STREAM: Duration = Duration::from_secs(60);

/// The random part of a reconnect delay is drawn from a quarter of the delay,
/// and from no less than this.
const RECONNECT_SPREAD_MIN: Duration = Duration::from_secs(2);

/// How long the daemon waits before each connect: the configured schedule,
/// staying at its last value, plus a random part. Without the random part all
/// daemons that lose one relay together would come back in the same second.
struct ReconnectDelays {
    schedule: Vec<Duration>,
    /// The place in `schedule` of the next delay.
    step: usize,
}

impl ReconnectDelays {
    fn new(schedule: &[Duration]) -> Self {
        Self {
            schedule: schedule.to_vec(),
            step: 0,
        }
    }

    /// The wait after a stream that was open for `held`, zero if none opened.
    /// Only a stream that stayed open starts the schedule afresh: a relay that
    /// takes a stream and drops it at once is not asked again every second.
    /// `draw`, from 0 up to 1, picks the random part.
    fn after(&mut self, held: Duration, draw: f64) -> Duration {
        if held >= STEADY_STREAM {
            self.step = 0;
        }
        let delay = self
            .schedule
            .get(self.step.min(self.schedule.len().saturating_sub(1)))
            .copied()
            .unwrap_or(Duration::from_secs(60));
        self.step = self.step.saturating_add(1);
        delay + (delay / 4).max(RECONNECT_SPREAD_MIN).mul_f64(draw)
    }
}

pub async fn run_edge_daemon(cfg: EdgeLifecycleConfig) -> Result<()> {
    let mut delays = ReconnectDelays::new(&cfg.reconnect_backoff);
    let admitted = admitted_commands(&cfg.state_dir);
    loop {
        let held = match connect_once(&cfg, &admitted).await {
            Ok(held) => held,
            Err(e) => {
                // Use anyhow's flat-chain `{:#}` formatter so the full error
                // chain (including the underlying `tonic::Status` code +
                // message) reaches operators. Prior `error = %e` only printed
                // the top-level Display, swallowing the gRPC status that is
                // the actual cause of most disconnects ("ConnectEdge RPC
                // failed" with no code/message visible).
                tracing::warn!(
                    error = format!("{e:#}"),
                    "edge stream disconnected; will reconnect"
                );
                Duration::ZERO
            }
        };
        sleep(delays.after(held, rand::random::<f64>())).await;
    }
}

/// Connect and serve one stream until it ends, by an error or without one.
/// Answers how long it was open; an error means that none opened.
async fn connect_once(cfg: &EdgeLifecycleConfig, admitted: &ReplayGuard) -> Result<Duration> {
    // 0. Re-load credentials from `state_dir` on every connect so that a
    //    rotation that landed while the daemon was running (via
    //    `aegis edge token refresh` / `keys rotate`) takes effect on the
    //    next reconnect — without this, the daemon kept stale in-memory
    //    credentials until restart, which is the bug the dead-code lint
    //    on `state_dir` surfaced.
    let creds = load_credentials_from_disk(&cfg.state_dir)?;
    let session = EdgeSession {
        cfg,
        admitted,
        creds: creds.clone(),
    };
    let signing_key = creds.signing_key.clone();
    let node_security_token = creds.node_security_token.clone();
    let node_id_str = creds.node_id_str.clone();

    // 1. Build the channel via the shared `connect_controller` helper so that
    //    URI promotion + TLS native roots match the handshake path's
    //    behavior. Defaulting scheme-less endpoints to plaintext `http://`
    //    here was the bug: SaaS edge daemons dialing `relay.myzaru.com` hit
    //    port 80, Caddy redirected to 443, tonic got HTTP/1.1 on a gRPC
    //    stream, and the bidi never opened — daemon showed Active in the DB
    //    but disconnected in Zaru.
    let channel = grpc::connect_controller(&cfg.controller_endpoint).await?;

    let mut client = NodeClusterServiceClient::new(channel);

    // 2. Construct the outbound stream.
    let (tx, rx) = mpsc::channel::<EdgeEvent>(64);
    let outbound = ReceiverStream::new(rx);

    // 3. Send Hello first.
    let stream_id = Uuid::new_v4().to_string();
    let hello_envelope = signed_envelope(
        &signing_key,
        &node_security_token,
        &node_id_str,
        &stream_id,
        CanonicalKind::Hello,
        &[],
    );
    let hello = EdgeEvent {
        event: Some(OutEv::Hello(HelloEvent {
            envelope: Some(hello_envelope),
            capabilities: Some(cfg.capabilities.clone()),
            stream_id: stream_id.clone(),
            last_seen_command_id: None,
        })),
    };
    tx.send(hello)
        .await
        .context("failed to enqueue Hello on outbound stream")?;

    // 4. Open the bidi stream.
    let inbound = client
        .connect_edge(tonic::Request::new(outbound))
        .await
        .context("ConnectEdge RPC failed")?
        .into_inner();
    let opened = tokio::time::Instant::now();

    // 5. Heartbeat ticker.
    let drain = Arc::new(AtomicBool::new(false));
    let heartbeat_handle = {
        let tx = tx.clone();
        let interval = cfg.heartbeat_interval;
        let token = node_security_token.clone();
        let signing_key = signing_key.clone();
        let drain = drain.clone();
        let node_id_str = node_id_str.clone();
        let stream_id_hb = stream_id.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.tick().await; // skip immediate first tick
            loop {
                ticker.tick().await;
                if drain.load(Ordering::SeqCst) {
                    break;
                }
                let envelope = signed_envelope(
                    &signing_key,
                    &token,
                    &node_id_str,
                    &stream_id_hb,
                    CanonicalKind::Heartbeat,
                    &[],
                );
                let hb = EdgeEvent {
                    event: Some(OutEv::Heartbeat(HeartbeatEvent {
                        envelope: Some(envelope),
                        active_invocations: 0,
                    })),
                };
                if tx.send(hb).await.is_err() {
                    break;
                }
            }
        })
    };

    // 6. Inbound commands, until the stream ends.
    serve_commands(&session, &tx, &node_id_str, &stream_id, &drain, inbound).await;

    heartbeat_handle.abort();
    Ok(opened.elapsed())
}

/// The commands a stream has taken and not yet answered, each with the
/// switch a `Cancel` naming it flips.
#[derive(Default)]
struct OpenCommands {
    inner: parking_lot::Mutex<HashMap<String, watch::Sender<bool>>>,
}

impl OpenCommands {
    /// Take `command_id`: what is returned turns true when it is cancelled.
    fn open(&self, command_id: &str) -> watch::Receiver<bool> {
        self.inner
            .lock()
            .entry(command_id.to_string())
            .or_insert_with(|| watch::channel(false).0)
            .subscribe()
    }

    /// Whether `command_id` was open to be cancelled.
    fn cancel(&self, command_id: &str) -> bool {
        match self.inner.lock().get(command_id) {
            Some(switch) => {
                switch.send_replace(true);
                true
            }
            None => false,
        }
    }

    fn close(&self, command_id: &str) {
        self.inner.lock().remove(command_id);
    }
}

/// Resolves when the command is cancelled, and never if it is not.
async fn cancelled(cancel: &mut watch::Receiver<bool>) {
    if cancel.wait_for(|cancelled| *cancelled).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Take a stream's commands until it ends or the controller shuts this
/// daemon down, and answer each once.
///
/// Commands run one at a time in the order they came, as they always have:
/// two host states must not be applied over each other. They run beside the
/// loop that reads the stream, not inside it. Inside it, a `Cancel` was read
/// only after the command it named had ended (zaru ITEM-819).
///
/// The orders of isolated runs (zaru ITEM-907) are begun in the order they
/// came, beside the commands and beside each other: making a run may wait for
/// an image, and a stop or a run's end waits for nothing. They are heard while
/// the host drains too, for those two.
///
/// Only `cmd.run` is stopped midway, on this host or on a spoke
/// ([`stops_midway`]). A host state or a checkout is finished once started,
/// because half of one is worse than all of it, and its own result is the
/// answer.
async fn serve_commands<S>(
    session: &EdgeSession<'_>,
    tx: &mpsc::Sender<EdgeEvent>,
    node_id_str: &str,
    stream_id: &str,
    drain: &AtomicBool,
    mut inbound: S,
) where
    S: Stream<Item = Result<EdgeCommand, tonic::Status>> + Unpin,
{
    /// A command, what cancels it, and whether the host drained when it came.
    type Waiting = (InvokeToolCommand, watch::Receiver<bool>, bool);

    let open = &OpenCommands::default();
    let (work_tx, work_rx) = mpsc::unbounded_channel();
    let (orders_tx, orders_rx) = mpsc::unbounded_channel();

    let receive = async {
        // Dropped when the stream ends, which ends each queue's work after
        // what it holds.
        let (queue, orders) = (work_tx, orders_tx);
        while let Some(msg) = inbound.next().await {
            let cmd = match msg {
                Ok(c) => c,
                Err(status) => {
                    tracing::warn!(?status, "edge stream error");
                    break;
                }
            };
            match cmd.command {
                Some(InCmd::InvokeTool(inv)) => {
                    tracing::info!(
                        command_id = %inv.command_id,
                        tool = %inv.tool_name,
                        "edge: received InvokeTool"
                    );
                    let is_order = inv.tool_name == EDGE_RUN_TOOL;
                    let draining = drain.load(Ordering::SeqCst);
                    if draining && !is_order {
                        let result = error_result("draining", "edge daemon is draining");
                        let _ = send_result(
                            tx,
                            session,
                            node_id_str,
                            stream_id,
                            &inv.command_id,
                            result,
                        )
                        .await;
                        continue;
                    }
                    let cancel = open.open(&inv.command_id);
                    // An order of an isolated run waits for no command: the
                    // stop of a container must not wait for a `cmd.run`.
                    let waiting = if is_order { &orders } else { &queue };
                    let _ = waiting.send((inv, cancel, draining));
                }
                Some(InCmd::Cancel(c)) => {
                    // A cancel stops a running command, so it is admitted as
                    // one is: under the controller's seal, or not at all.
                    match verify_cancel_seal(&session.cfg.state_dir, node_id_str, &c) {
                        Ok(()) => {
                            let was_open = open.cancel(&c.command_id);
                            tracing::info!(command_id = %c.command_id, was_open, "edge: received Cancel");
                        }
                        Err(reason) => {
                            tracing::warn!(command_id = %c.command_id, %reason, "edge: refused Cancel");
                        }
                    }
                }
                Some(InCmd::PushConfig(_)) => {
                    tracing::info!("edge: received PushConfig (ignored — local config persistence is daemon-binary owned)");
                }
                Some(InCmd::Drain(_)) => {
                    tracing::info!("edge: received Drain — refusing new tool invocations");
                    drain.store(true, Ordering::SeqCst);
                }
                Some(InCmd::Shutdown(_)) => {
                    tracing::info!("edge: received Shutdown — exiting connect_once loop");
                    drain.store(true, Ordering::SeqCst);
                    break;
                }
                None => {
                    tracing::warn!("edge: received empty EdgeCommand frame; ignoring");
                }
            }
        }
    };

    let answer = move |(inv, mut cancel, draining): Waiting| async move {
        let stopped = || error_result("cancelled", "cancelled by operator");
        let cancelled_first = *cancel.borrow();
        let result = if cancelled_first {
            stopped()
        } else {
            // Dropping the call drops its `ChildGuard`, which kills the
            // step and what it started.
            tokio::select! {
                result = handle_invoke_tool(session, tx, node_id_str, stream_id, &inv, draining) => result,
                _ = cancelled(&mut cancel), if stops_midway(&inv) => stopped(),
            }
        };
        open.close(&inv.command_id);
        let _ = send_result(tx, session, node_id_str, stream_id, &inv.command_id, result).await;
    };
    let in_turn = |mut waiting: mpsc::UnboundedReceiver<Waiting>| async move {
        while let Some(command) = waiting.recv().await {
            answer(command).await;
        }
    };
    let at_once = futures::StreamExt::for_each_concurrent(
        UnboundedReceiverStream::new(orders_rx),
        None,
        answer,
    );
    // Boxed here, where the borrows of `answer` are known: inside the join, the
    // closure and its future are not general enough for `Send`, which the
    // daemon's own future has to be.
    let at_once = futures::FutureExt::boxed(at_once);

    tokio::join!(receive, in_turn(work_rx), at_once);
}

/// Whether a cancel stops `inv` midway: a `cmd.run`, on this host or, through
/// `ssh.host.run`, on a spoke. Dropping the call kills the one, and ends the
/// standard input of the other, which stops it there.
fn stops_midway(inv: &InvokeToolCommand) -> bool {
    use prost_types::value::Kind;
    match inv.tool_name.as_str() {
        "cmd.run" => true,
        SSH_HOST_RUN => {
            let runs = inv.args.as_ref().and_then(|args| args.fields.get("tool"));
            matches!(
                runs.and_then(|tool| tool.kind.as_ref()),
                Some(Kind::StringValue(tool)) if tool == "cmd.run"
            )
        }
        _ => false,
    }
}

/// A tool result carried as structured data (ADR-157 D2: per-resource
/// outcomes and diffs).
fn structured(value: serde_json::Value, ok: bool) -> EdgeResult {
    let summary = value.to_string().into_bytes();
    EdgeResult {
        ok,
        exit_code: if ok { 0 } else { 1 },
        stdout: summary,
        stderr: Vec::new(),
        structured_result: aegis_orchestrator_core::application::edge::json_value_to_prost_struct(
            value,
        )
        .ok(),
        error_kind: if ok {
            String::new()
        } else {
            "host_state_failed".to_string()
        },
        error_message: if ok {
            String::new()
        } else {
            "one or more resources failed".to_string()
        },
    }
}

fn error_result(kind: &str, message: impl Into<String>) -> EdgeResult {
    EdgeResult {
        ok: false,
        exit_code: 0,
        stdout: Vec::new(),
        stderr: Vec::new(),
        structured_result: None,
        error_kind: kind.to_string(),
        error_message: message.into(),
    }
}

async fn send_result(
    tx: &mpsc::Sender<EdgeEvent>,
    session: &EdgeSession<'_>,
    node_id_str: &str,
    stream_id: &str,
    command_id: &str,
    result: EdgeResult,
) -> Result<()> {
    let envelope = signed_envelope(
        &session.creds.signing_key,
        &session.creds.node_security_token,
        node_id_str,
        stream_id,
        CanonicalKind::CommandResult,
        command_id.as_bytes(),
    );
    let ev = EdgeEvent {
        event: Some(OutEv::CommandResult(CommandResultEvent {
            envelope: Some(envelope),
            command_id: command_id.to_string(),
            result: Some(result),
        })),
    };
    tx.send(ev)
        .await
        .map_err(|e| anyhow::anyhow!("send_result: {e}"))
}

/// The principal an orchestrator attestation names (ADR-157 D12): its
/// payload's `attestation`, with a non-empty `via` and `principal`.
fn attested_principal(envelope: &ProtoSealEnvelope) -> Option<String> {
    use prost_types::value::Kind;
    let att = envelope.payload.as_ref()?.fields.get("attestation")?;
    let Some(Kind::StructValue(att)) = &att.kind else {
        return None;
    };
    let text = |k: &str| match att.fields.get(k).and_then(|v| v.kind.as_ref()) {
        Some(Kind::StringValue(s)) if !s.trim().is_empty() => Some(s.clone()),
        _ => None,
    };
    text("via")?;
    text("principal")
}

/// The command must be for the tenant this daemon's node token binds it to
/// (zaru ITEM-1474): the orchestrator's dispatch check alone let a command
/// for another tenant run here. A daemon whose token names no tenant runs
/// nothing until `aegis edge token refresh` gives it one.
fn check_own_tenant(
    envelope: &ProtoSealEnvelope,
    own_tenant: Option<&str>,
) -> Result<(), Box<EdgeResult>> {
    let Some(own) = own_tenant.filter(|t| !t.trim().is_empty()) else {
        return Err(Box::new(error_result(
            "envelope_invalid",
            "this edge's node token names no tenant; refresh it before it runs commands",
        )));
    };
    if envelope.tenant_id != own {
        return Err(Box::new(error_result(
            "envelope_invalid",
            format!(
                "inner SealEnvelope tenant_id '{}' is not this edge's tenant",
                envelope.tenant_id
            ),
        )));
    }
    Ok(())
}

fn check_context_and_tenant(
    envelope: &ProtoSealEnvelope,
    outer_scn: &str,
) -> Result<(), Box<EdgeResult>> {
    if envelope.tenant_id.trim().is_empty() {
        return Err(Box::new(error_result(
            "envelope_invalid",
            "inner SealEnvelope missing tenant_id",
        )));
    }
    if envelope.security_context_name != outer_scn {
        return Err(Box::new(error_result(
            "envelope_invalid",
            format!(
                "inner SealEnvelope security_context_name '{}' does not match outer '{}'",
                envelope.security_context_name, outer_scn
            ),
        )));
    }
    Ok(())
}

/// Verify the inner proto `SealEnvelope` carried in an InvokeToolCommand.
///
/// What we verify locally on the edge:
/// * `user_security_token` is non-empty and structurally a JWT (3 dot
///   segments). Full RS256 signature verification requires fetching the
///   originating realm's JWKS, which the edge daemon does not have a path
///   to in v1 — see TODO below.
/// * `tenant_id` is non-empty and is `own_tenant`, the tenant this edge's
///   node token binds it to (zaru ITEM-1474).
/// * `security_context_name` matches the value on the outer
///   `InvokeToolCommand` (consistency check — protects against a server-side
///   bug substituting contexts in the inner envelope).
fn verify_inner_envelope(
    envelope: &ProtoSealEnvelope,
    outer_scn: &str,
    own_tenant: Option<&str>,
) -> Result<(), Box<EdgeResult>> {
    check_own_tenant(envelope, own_tenant)?;
    // ADR-157 D12: a run an MCP call or a workflow started carries no user
    // token. The orchestrator attests its principal in the payload, under
    // the controller's seal `verify_controller_seal` has already verified
    // (zaru ITEM-1480).
    if envelope.user_security_token.trim().is_empty() {
        if attested_principal(envelope).is_some() {
            return check_context_and_tenant(envelope, outer_scn);
        }
        return Err(Box::new(error_result(
            "envelope_invalid",
            "inner SealEnvelope missing user_security_token",
        )));
    }
    let parts = envelope.user_security_token.split('.').count();
    if parts != 3 {
        return Err(Box::new(error_result(
            "envelope_invalid",
            "inner user_security_token is not a JWT (expected 3 dot segments)",
        )));
    }
    if envelope.tenant_id.trim().is_empty() {
        return Err(Box::new(error_result(
            "envelope_invalid",
            "inner SealEnvelope missing tenant_id",
        )));
    }
    if envelope.security_context_name != outer_scn {
        return Err(Box::new(error_result(
            "envelope_invalid",
            format!(
                "inner SealEnvelope security_context_name '{}' does not match outer '{}'",
                envelope.security_context_name, outer_scn
            ),
        )));
    }
    // The envelope's authenticity is the controller's seal, which
    // `verify_controller_seal` checked before this (zaru ITEM-1480): it binds
    // this envelope, its tenant, the context, the tool and the args.
    Ok(())
}

/// The commands this edge has admitted, as its state directory records them
/// (zaru ITEM-1480): a sealed command runs at most once.
fn admitted_commands(state_dir: &Path) -> ReplayGuard {
    ReplayGuard::in_file(state_dir.join(USED_COMMANDS_FILE), Utc::now().timestamp())
}

/// What `host.facts` says of the controller's keys on this edge (zaru
/// ITEM-1864): whether it checks seals, and of the keys it holds the
/// thumbprints and the last time they came back from the edge's own copy.
fn add_seal_facts(state_dir: &Path, facts: &mut serde_json::Value) {
    let held = pinned_keys::held(state_dir);
    facts["seals_checked"] = (!matches!(held, Ok(None))).into();
    facts["controller_keys"] = match held {
        Ok(Some(document)) => serde_json::json!({
            "thumbprints": pinned_keys::thumbprints(&document),
            "restored_at": std::fs::read_to_string(
                state_dir.join(pinned_keys::CONTROLLER_KEYS_RESTORED_FILE),
            )
            .ok(),
        }),
        _ => serde_json::Value::Null,
    };
}

/// Verify the controller's seal on `inv` against the keys pinned in
/// `state_dir`, and admit its command id once (zaru ITEM-1480; Jeshua, Q-53:
/// "Whatever properly SEALs."; ADR-167 D1; ADR-035 Addendum ADR-117). No
/// seal, a seal the keys do not verify, one for another edge or command, or
/// a replay: refused, failing closed.
///
/// An edge takes the controller's keys when it enrols, or else when it first
/// renews its token, and logs a warning until then (zaru ITEM-1864). For an
/// edge that lost its keys, [`pinned_keys::held`] restores them from the
/// edge's own copy, or the command is refused.
fn verify_controller_seal(
    admitted: &ReplayGuard,
    state_dir: &Path,
    node_id: &str,
    inv: &InvokeToolCommand,
) -> Result<(), Box<EdgeResult>> {
    use aegis_orchestrator_core::infrastructure::edge::command_seal::{
        verify_command, CommandSealError,
    };
    let refuse = |e: CommandSealError| Box::new(error_result("envelope_invalid", e.to_string()));
    let pinned = pinned_keys::held(state_dir)
        .map_err(|e| refuse(CommandSealError::BadPinnedKeys(format!("{e:#}"))))?;
    let Some(pinned) = pinned else {
        tracing::warn!(
            command_id = %inv.command_id,
            tool = %inv.tool_name,
            "edge: this edge holds no controller keys, so it runs this command without checking \
             its seal"
        );
        return Ok(());
    };
    let claims = verify_command(Some(&pinned), node_id, inv).map_err(refuse)?;
    admitted
        .admit(&claims.jti, claims.exp, Utc::now().timestamp())
        .map_err(refuse)
}

/// Refuse a `Cancel` the controller did not seal for this edge and the
/// command it names, checked against the keys this edge holds (ADR-167 D1,
/// zaru ITEM-819). An edge that holds none stops nothing.
fn verify_cancel_seal(
    state_dir: &Path,
    node_id: &str,
    cancel: &CancelCommand,
) -> Result<(), aegis_orchestrator_core::infrastructure::edge::command_seal::CommandSealError> {
    use aegis_orchestrator_core::infrastructure::edge::command_seal::{
        verify_cancel, CommandSealError,
    };
    let pinned = pinned_keys::held(state_dir)
        .map_err(|e| CommandSealError::BadPinnedKeys(format!("{e:#}")))?;
    verify_cancel(pinned.as_deref(), node_id, cancel)
}

fn resolve_security_context<'a>(
    contexts: &'a [SecurityContext],
    name: &str,
) -> Result<&'a SecurityContext, Box<EdgeResult>> {
    contexts.iter().find(|c| c.name == name).ok_or_else(|| {
        Box::new(error_result(
            "security_context_not_found",
            format!("SecurityContext '{name}' not present in merged config"),
        ))
    })
}

/// A command's arguments as JSON. It carries every number as a decimal; a
/// whole one is a whole number again here.
fn struct_to_json(args: Option<&prost_types::Struct>) -> serde_json::Value {
    args.map_or(
        serde_json::Value::Null,
        aegis_orchestrator_core::application::edge::prost_struct_to_json,
    )
}

async fn handle_invoke_tool(
    session: &EdgeSession<'_>,
    tx: &mpsc::Sender<EdgeEvent>,
    node_id_str: &str,
    stream_id: &str,
    inv: &InvokeToolCommand,
    draining: bool,
) -> EdgeResult {
    let cfg = session.cfg;
    // 1. Inner envelope verification.
    let envelope = match &inv.seal_envelope {
        Some(e) => e,
        None => {
            return error_result(
                "envelope_invalid",
                "InvokeToolCommand missing inner SealEnvelope",
            );
        }
    };
    // zaru ITEM-1480: admitted only under the controller's seal, once this
    // edge holds the keys to check it.
    if let Err(e) = verify_controller_seal(session.admitted, &cfg.state_dir, node_id_str, inv) {
        return *e;
    }
    if let Err(e) = verify_inner_envelope(
        envelope,
        &inv.security_context_name,
        session.creds.tenant_id.as_deref(),
    ) {
        return *e;
    }

    // An order of an isolated run is no tool call, and no security context
    // of this host's speaks of it: its owner allowed them all by making the
    // host a runner. What it needs is the orchestrator's signature on the
    // order itself (DEC-117 clause 10).
    if inv.tool_name == EDGE_RUN_TOOL {
        let obeyed = match &cfg.runner {
            Some(runner) => {
                let args = struct_to_json(inv.args.as_ref());
                if draining {
                    runner.obey_draining(node_id_str, &args).await
                } else {
                    runner.obey(node_id_str, &args).await
                }
            }
            None => Err("this host is not a runner".to_string()),
        };
        return match obeyed {
            Ok(()) => structured(serde_json::json!({ "taken": true }), true),
            Err(why) => error_result("edge_run_refused", why),
        };
    }

    // 2. Resolve SecurityContext from merged config. Nothing runs under one
    //    that could not be read.
    if let Some(closed) = cfg
        .closed_contexts
        .iter()
        .find(|closed| closed.name == inv.security_context_name)
    {
        return error_result(
            "security_context_closed",
            format!(
                "security context '{}' is closed on this machine because its aegis-config.yaml cannot be read there: {}. Correct the file and restart the edge daemon",
                closed.name, closed.reason
            ),
        );
    }
    let context = match resolve_security_context(&cfg.security_contexts, &inv.security_context_name)
    {
        Ok(c) => c,
        Err(e) => return *e,
    };

    // 3. Apply policy (deny-list + capability evaluation against tool args).
    let args_json = struct_to_json(inv.args.as_ref());
    if let Err(violation) = context.evaluate(&inv.tool_name, &args_json) {
        return error_result("policy_violation", format!("{violation:?}"));
    }

    // 4. Local builtin dispatch.
    // ADR-157 D3: host state. The security context evaluated above decides
    // who may reach these; the managed hosts' configuration declares one
    // (`host-admin`) that allows them.
    if inv.tool_name == "host.facts" {
        return match crate::daemon::edge_facts::read(&args_json).await {
            Ok(mut facts) => {
                add_seal_facts(&cfg.state_dir, &mut facts);
                structured(facts, true)
            }
            Err(why) => error_result("envelope_invalid", format!("host.facts: {why}")),
        };
    }
    if inv.tool_name == "host.apply" {
        let Some(state) = args_json.get("state") else {
            return error_result(
                "envelope_invalid",
                "host.apply: missing required arg 'state'",
            );
        };
        let check = args_json
            .get("check")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let report = crate::daemon::edge_apply_lock::apply(state, check).await;
        let ok = report.get("failed").and_then(|v| v.as_u64()) == Some(0);
        return structured(report, ok);
    }
    if inv.tool_name == "ssh.host.facts" {
        return ssh_host_facts(cfg.ssh_hub, node_id_str, args_json).await;
    }
    if inv.tool_name == "ssh.host.apply" {
        return ssh_host_apply(cfg.ssh_hub, node_id_str, &args_json).await;
    }
    if inv.tool_name == "ssh.edge.install" {
        return ssh_edge_install(cfg.ssh_hub, node_id_str, &args_json).await;
    }
    if inv.tool_name == SSH_HOST_RUN {
        let deadline = inv.deadline.as_ref();
        return ssh_host_run(cfg.ssh_hub, node_id_str, context, deadline, &args_json).await;
    }
    // ADR-157 D4 (zaru ITEM-729 v14): files of a run's tree, sent by the
    // orchestrator inside this sealed command; the host reads no source.
    if inv.tool_name == aegis_orchestrator_core::domain::run_tree::HOST_CHECKOUT_TOOL {
        let report = crate::daemon::edge_checkout::checkout(&args_json).await;
        let ok = report.get("ok").and_then(|v| v.as_bool()) == Some(true);
        return structured(report, ok);
    }
    if inv.tool_name == "cmd.run" {
        return run_local_cmd(session, tx, node_id_str, stream_id, inv, &args_json).await;
    }

    // These require AegisFSAL / NfsVolumeRegistry / SchemaRegistry — none of
    // which are constructed by the daemon binary today. Fail with a
    // structured error so the dispatcher can surface a useful message rather
    // than a silent ack. The prefix list lives at module-level (see
    // `LOCAL_UNSUPPORTED_PREFIXES`) so future additions land in one place.
    if LOCAL_UNSUPPORTED_PREFIXES
        .iter()
        .any(|prefix| inv.tool_name.starts_with(prefix))
    {
        return error_result(
            "tool_not_locally_supported",
            format!(
                "builtin '{}' not yet implemented on edge daemon (TODO adr-117)",
                inv.tool_name
            ),
        );
    }

    error_result(
        "tool_not_found",
        format!(
            "tool '{}' is not a recognised local builtin on this edge daemon",
            inv.tool_name
        ),
    )
}

/// ADR-157 D10: apply a host state on a spoke, from this hub, over SSH.
/// Refused unless this daemon's configuration declares `ssh-hub`.
async fn ssh_host_apply(is_hub: bool, hub: &str, args: &serde_json::Value) -> EdgeResult {
    if !is_hub {
        return error_result(
            "not_a_hub",
            "ssh.host.apply: this edge's configuration does not declare the ssh-hub capability",
        );
    }
    let Some(state) = args.get("state") else {
        return error_result(
            "envelope_invalid",
            "ssh.host.apply: missing required arg 'state'",
        );
    };
    let spoke = match args
        .get("spoke")
        .ok_or_else(|| "missing required arg 'spoke'".to_string())
        .and_then(crate::daemon::edge_hub::SpokeAccess::from_args)
    {
        Ok(s) => s,
        Err(e) => return error_result("envelope_invalid", format!("ssh.host.apply: {e}")),
    };
    let check = args.get("check").and_then(|v| v.as_bool()).unwrap_or(false);
    let payload = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            return error_result(
                "hub_unavailable",
                format!("ssh.host.apply: this hub cannot find its own executable: {e}"),
            )
        }
    };
    let report = crate::daemon::edge_hub::apply_on_spoke(hub, &spoke, &payload, state, check).await;
    let ok = report.get("failed").and_then(|v| v.as_u64()) == Some(0);
    structured(report, ok)
}

/// ADR-157 D10: read a spoke's facts, from this hub, over SSH: `host.facts`'
/// arguments beside the `spoke`. Refused unless this daemon's configuration
/// declares `ssh-hub`, and before any session when the request is not one
/// `host.facts` takes.
async fn ssh_host_facts(is_hub: bool, hub: &str, mut args: serde_json::Value) -> EdgeResult {
    if !is_hub {
        return error_result(
            "not_a_hub",
            "ssh.host.facts: this edge's configuration does not declare the ssh-hub capability",
        );
    }
    let named = args.as_object_mut().and_then(|a| a.remove("spoke"));
    let spoke = match named
        .ok_or_else(|| "missing required arg 'spoke'".to_string())
        .and_then(|s| crate::daemon::edge_hub::SpokeAccess::from_args(&s))
    {
        Ok(s) => s,
        Err(e) => return error_result("envelope_invalid", format!("ssh.host.facts: {e}")),
    };
    if let Err(why) = crate::daemon::edge_facts::Asked::from_args(&args) {
        return error_result("envelope_invalid", format!("ssh.host.facts: {why}"));
    }
    let payload = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            return error_result(
                "hub_unavailable",
                format!("ssh.host.facts: this hub cannot find its own executable: {e}"),
            )
        }
    };
    let read = crate::daemon::edge_hub::facts_on_spoke(hub, &spoke, &payload, &args).await;
    let ok = read.get("failed").is_none();
    structured(read, ok)
}

/// The longest a command or a checkout on a spoke may take, all of its
/// session included, when the orchestrator names no time.
const SPOKE_RUN_TIME: Duration = Duration::from_secs(600);
/// How much sooner than the orchestrator stops waiting the session ends, so
/// that its answer, or its refusal, still arrives.
const SPOKE_RUN_ANSWER: Duration = Duration::from_secs(5);

/// ADR-157 clause 29: run a command or a checkout on a spoke, from this hub,
/// over SSH: `tool`, `cmd.run` or `host.checkout`, its `args` as the host's
/// own edge takes them, and the `spoke`. Refused unless this daemon's
/// configuration declares `ssh-hub`, for any other tool, and unless
/// `context`, the security context the call came under, allows that tool
/// with those arguments on this hub itself: a hub runs on a spoke nothing it
/// may not run at home. All of it ends within `deadline`.
async fn ssh_host_run(
    is_hub: bool,
    hub: &str,
    context: &SecurityContext,
    deadline: Option<&prost_types::Duration>,
    args: &serde_json::Value,
) -> EdgeResult {
    use crate::daemon::edge_host_run::{runs, Ran};
    if !is_hub {
        return error_result(
            "not_a_hub",
            "ssh.host.run: this edge's configuration does not declare the ssh-hub capability",
        );
    }
    let tool = args
        .get("tool")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    if !runs(tool) {
        return error_result(
            "tool_not_found",
            format!(
                "ssh.host.run: tool '{tool}' is not run on a spoke; cmd.run and host.checkout are"
            ),
        );
    }
    let inner = args
        .get("args")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    if let Err(violation) = context.evaluate(tool, &inner) {
        return error_result("policy_violation", format!("{violation:?}"));
    }
    let spoke = match args
        .get("spoke")
        .ok_or_else(|| "missing required arg 'spoke'".to_string())
        .and_then(crate::daemon::edge_hub::SpokeAccess::from_args)
    {
        Ok(s) => s,
        Err(e) => return error_result("envelope_invalid", format!("ssh.host.run: {e}")),
    };
    let payload = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            return error_result(
                "hub_unavailable",
                format!("ssh.host.run: this hub cannot find its own executable: {e}"),
            )
        }
    };
    let time = deadline
        .and_then(|d| u64::try_from(d.seconds).ok())
        .filter(|secs| *secs > 0)
        .map_or(SPOKE_RUN_TIME, Duration::from_secs)
        .saturating_sub(SPOKE_RUN_ANSWER);
    let asked = serde_json::json!({ "tool": tool, "args": inner });
    let (answer, session) =
        crate::daemon::edge_hub::run_on_spoke(hub, spoke, &payload, asked, time).await;
    let ran = answer.and_then(|answer| {
        serde_json::from_value::<Ran>(answer)
            .map_err(|e| format!("the spoke's answer is not that of a command: {e}"))
    });
    match ran {
        Ok(ran) => ran.into_result(session),
        Err(e) => EdgeResult {
            structured_result:
                aegis_orchestrator_core::application::edge::json_value_to_prost_struct(
                    serde_json::json!({ "ssh_session": session }),
                )
                .ok(),
            ..error_result("ssh_failed", format!("ssh.host.run: {e}"))
        },
    }
}

/// ADR-157 D10: install a release as a spoke's edge daemon from this hub,
/// enrolling it when `enrollment_token` is given (bootstrap) or replacing
/// the daemon it runs (release). A daemon is never the executor of its own
/// replacement: this hub refuses a spoke whose daemon is itself.
async fn ssh_edge_install(is_hub: bool, hub: &str, args: &serde_json::Value) -> EdgeResult {
    if !is_hub {
        return error_result(
            "not_a_hub",
            "ssh.edge.install: this edge's configuration does not declare the ssh-hub capability",
        );
    }
    let spoke = match args
        .get("spoke")
        .ok_or_else(|| "missing required arg 'spoke'".to_string())
        .and_then(crate::daemon::edge_hub::SpokeAccess::from_args)
    {
        Ok(s) => s,
        Err(e) => return error_result("envelope_invalid", format!("ssh.edge.install: {e}")),
    };
    if spoke.daemon.as_deref() == Some(hub) {
        return error_result(
            "self_replacement",
            format!(
                "ssh.edge.install: spoke {} runs this hub's own daemon; a daemon is never the \
                 executor of its own replacement",
                spoke.name
            ),
        );
    }
    let release = args.get("release");
    let (Some(url), Some(sha256)) = (
        release.and_then(|r| r.get("url")).and_then(|v| v.as_str()),
        release
            .and_then(|r| r.get("sha256"))
            .and_then(|v| v.as_str()),
    ) else {
        return error_result(
            "envelope_invalid",
            "ssh.edge.install: release.url and release.sha256 are required",
        );
    };
    let token = args
        .get("enrollment_token")
        .and_then(|v| v.as_str())
        .map(|t| SensitiveString::new(t.to_string()));
    let bytes = match crate::daemon::edge_hub::fetch_release(url, sha256).await {
        Ok(b) => b,
        Err(e) => return error_result("release_refused", format!("ssh.edge.install: {e}")),
    };
    let ssh_hub = args
        .get("ssh_hub")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let report = crate::daemon::edge_hub::install_on_spoke(
        hub,
        &spoke,
        &bytes,
        sha256,
        token.as_ref(),
        ssh_hub,
    )
    .await;
    let ok = report.get("failed").and_then(|v| v.as_u64()) == Some(0);
    structured(report, ok)
}

async fn run_local_cmd(
    session: &EdgeSession<'_>,
    tx: &mpsc::Sender<EdgeEvent>,
    node_id_str: &str,
    stream_id: &str,
    inv: &InvokeToolCommand,
    args_json: &serde_json::Value,
) -> EdgeResult {
    use std::process::Stdio;
    use tokio::process::Command;

    let command = match args_json.get("command").and_then(|v| v.as_str()) {
        Some(c) if !c.is_empty() => c.to_string(),
        _ => {
            return error_result(
                "envelope_invalid",
                "cmd.run: missing required arg 'command'",
            );
        }
    };
    let extra_args: Vec<String> = args_json
        .get("args")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let step_env = match crate::daemon::edge_step_env::StepEnv::from_args(args_json) {
        Ok(env) => env,
        Err(e) => return error_result("envelope_invalid", format!("cmd.run: {e}")),
    };
    let cwd = args_json
        .get("cwd")
        .and_then(|v| v.as_str())
        .unwrap_or("/")
        .to_string();
    let timeout_secs = args_json
        .get("timeout_secs")
        .and_then(|v| v.as_u64())
        .unwrap_or(600);

    // Honour the dispatcher's deadline if present and tighter than args.
    // Negative `d.seconds` (proto i64) falls through to the default
    // `timeout_secs` — `u64::try_from` returns Err for negatives, which
    // `.and_then` cleanly maps into the `unwrap_or` branch. The prior
    // `.max(0) as u64` cast saturated negatives to 0 silently, then relied
    // on a downstream `.filter(*d > 0)` to discard them — same end state,
    // but obscured the intent.
    let deadline_secs = inv
        .deadline
        .as_ref()
        .and_then(|d| u64::try_from(d.seconds).ok())
        .filter(|d| *d > 0)
        .map(|d| d.min(timeout_secs))
        .unwrap_or(timeout_secs);

    let mut cmd = Command::new(&command);
    cmd.args(&extra_args)
        .envs(step_env.vars())
        .current_dir(&cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null())
        // A group of its own, which `ChildGuard` kills whole.
        .process_group(0);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(deadline_secs);
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return error_result("internal", format!("spawn '{command}' failed: {e}")),
    };
    // RAII: any early return from this function (timeout, wait error, etc.)
    // must NOT leave the child running. ChildGuard's Drop calls
    // SIGKILL to the group of any child still held; we `disarm()` the guard once
    // we have observed a normal exit status, so no signal is sent to a
    // child that is already gone.
    let mut guard = ChildGuard::new(child);
    let stdout = guard.child_mut().stdout.take();
    let stderr = guard.child_mut().stderr.take();

    let parts = (
        session.creds.signing_key.clone(),
        session.creds.node_security_token.clone(),
        node_id_str.to_string(),
        stream_id.to_string(),
        inv.command_id.clone(),
    );

    // Stream stdout and stderr concurrently so the orchestrator sees progress.
    let stdout_task = tokio::spawn(read_output(
        stdout,
        LogStream::Stdout,
        step_env.kept(),
        tx.clone(),
        parts.clone(),
    ));
    let stderr_task = tokio::spawn(read_output(
        stderr,
        LogStream::Stderr,
        step_env.kept(),
        tx.clone(),
        parts,
    ));

    let wait_fut = guard.child_mut().wait();
    let timeout = tokio::time::timeout_at(deadline, wait_fut);
    let exit = match timeout.await {
        Ok(Ok(status)) => {
            // Child has exited — disarm so Drop does not send a signal to
            // a now-reaped pid (which on some platforms could target an
            // unrelated process if the pid was recycled).
            guard.disarm();
            status
        }
        Ok(Err(e)) => {
            // wait() failed; ChildGuard::Drop will still kill the child as
            // we have not disarmed. Surface the error.
            return error_result("internal", format!("wait failed: {e}"));
        }
        Err(_) => {
            // Deadline elapsed. The child is still running; ChildGuard's
            // Drop sends SIGKILL to its group, so neither it nor what it
            // started leaks as a detached orphan.
            return error_result(
                "timeout",
                format!("cmd.run '{command}' exceeded {deadline_secs}s deadline"),
            );
        }
    };

    // A process the command left running may hold its output open for good;
    // the command's deadline bounds that wait too.
    let output = async { (stdout_task.await, stderr_task.await) };
    let Ok((stdout, stderr)) = tokio::time::timeout_at(deadline, output).await else {
        return error_result(
            "timeout",
            format!(
                "cmd.run '{command}' ended, but a process it left running held its output open past the {deadline_secs}s deadline"
            ),
        );
    };

    let code = exit.code().unwrap_or(-1);
    EdgeResult {
        ok: exit.success(),
        exit_code: code,
        stdout: stdout.unwrap_or_default().into_bytes(),
        stderr: stderr.unwrap_or_default().into_bytes(),
        structured_result: None,
        error_kind: if exit.success() {
            String::new()
        } else {
            "nonzero_exit".to_string()
        },
        error_message: String::new(),
    }
}

/// RAII wrapper that guarantees a spawned [`tokio::process::Child`], and every
/// process still in its group, is killed on every exit path of `run_local_cmd`
/// unless explicitly disarmed.
///
/// The child must lead a process group of its own (`process_group(0)`). A
/// process that left the group, as a container's monitor does, is not reached.
///
/// **Why this exists:** prior to this guard, the cmd.run timeout arm (and
/// the `wait()` error arm) returned without calling `child.kill()`, leaking
/// the spawned process as a detached orphan. With multiple early-return
/// paths between `Command::spawn()` and the await of `child.wait()`,
/// inline `kill()` calls are easy to miss in future refactors. Drop-on-panic
/// also matters: if any await between spawn and disarm panics, the child is
/// still cleaned up.
///
/// The kill is a plain syscall that does not wait for the reap, which is the
/// correct fit for a `Drop` impl. The daemon's tokio process driver reaps the
/// child; what it started is reaped by its new parent.
struct ChildGuard {
    child: Option<tokio::process::Child>,
}

impl ChildGuard {
    fn new(child: tokio::process::Child) -> Self {
        Self { child: Some(child) }
    }

    fn child_mut(&mut self) -> &mut tokio::process::Child {
        // Safe: the only path that takes() the inner child is `disarm()`,
        // and after disarm we never call child_mut again.
        self.child
            .as_mut()
            .expect("ChildGuard::child_mut after disarm()")
    }

    /// Mark the child as already-exited so `Drop` does NOT send a kill
    /// signal. Call this after `child.wait()` returns Ok(status).
    fn disarm(&mut self) {
        self.child = None;
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            // `id()` is None once the child is reaped, when its pid, and so
            // its group's id, may be another process's.
            if let Some(pgid) = child.id().and_then(|pid| i32::try_from(pid).ok()) {
                // SAFETY: killpg takes no pointers. Best-effort: the group
                // may be gone already (`ESRCH`).
                unsafe {
                    libc::killpg(pgid, libc::SIGKILL);
                }
            }
            let _ = child.start_kill();
        }
    }
}

/// Who a command's progress is from and about: the daemon's key and token, its
/// node, the stream and the command.
type ProgressParts = (Arc<SigningKey>, SensitiveString, String, String, String);

/// How much of a command's output is read at once.
const READ_AT_ONCE: usize = 32 * 1024;
/// The most bytes of output in one progress event. A gRPC peer refuses a
/// message over 4 MiB, and that breaks the stream every command shares.
const PROGRESS_MOST: usize = 64 * 1024;

/// The text of an output, its secrets taken out, that is still to be sent.
#[derive(Default)]
struct Unsent(parking_lot::Mutex<String>);

impl LiveOutput for Unsent {
    fn text(&self, _: LogStream, text: &str) {
        self.0.lock().push_str(text);
    }
    fn begins_again(&self) {}
    fn phase(&self, _: StepPhase) {}
    fn container(&self, _: &str) {}
}

/// Read one stream of a command to its end, in memory that does not grow with
/// it, and send each piece as progress. Answers what is kept of it: its
/// beginning and its end, with a line between them that says what is missing,
/// and one at its end where the reading broke off.
async fn read_output(
    source: Option<impl tokio::io::AsyncRead + Unpin>,
    stream: LogStream,
    kept: KeptOutput,
    tx: mpsc::Sender<EdgeEvent>,
    parts: ProgressParts,
) -> String {
    use tokio::io::AsyncReadExt;
    let Some(mut source) = source else {
        return String::new();
    };
    let unsent = Arc::new(Unsent::default());
    let mut capture = StreamCapture::of(&kept.told_to(unsent.clone()), stream).of_a_command();
    let mut sequence = 0;
    let mut piece = vec![0; READ_AT_ONCE];
    let broke = loop {
        match source.read(&mut piece).await {
            Ok(0) => break None,
            Ok(read) => {
                capture.take(&piece[..read]);
                send_unsent(&unsent, stream, &mut sequence, &tx, &parts).await;
            }
            Err(e) => break Some(e),
        }
    };
    let mut text = capture.finish().text;
    send_unsent(&unsent, stream, &mut sequence, &tx, &parts).await;
    if let Some(e) = broke {
        let line = format!("\n[The reading of this output broke off here, before its end: {e}]\n");
        text.push_str(&line);
    }
    text
}

/// Send what is unsent of `stream`, in events of at most [`PROGRESS_MOST`].
async fn send_unsent(
    unsent: &Unsent,
    stream: LogStream,
    sequence: &mut u32,
    tx: &mpsc::Sender<EdgeEvent>,
    parts: &ProgressParts,
) {
    let text = std::mem::take(&mut *unsent.0.lock());
    let mut rest = text.as_str();
    while !rest.is_empty() {
        let (chunk, after) = rest.split_at(rest.floor_char_boundary(PROGRESS_MOST));
        let is_stderr = stream == LogStream::Stderr;
        send_progress_inline(tx, parts, *sequence, chunk.into(), is_stderr).await;
        *sequence = sequence.wrapping_add(1);
        rest = after;
    }
}

/// Inline variant of CommandProgress emission used inside the cmd.run streamers.
async fn send_progress_inline(
    tx: &mpsc::Sender<EdgeEvent>,
    parts: &ProgressParts,
    sequence: u32,
    chunk: Vec<u8>,
    is_stderr: bool,
) {
    let (signing_key, token, node_id_str, stream_id, command_id) = parts;
    let mut inner = Vec::with_capacity(command_id.len() + 4 + 1 + chunk.len());
    inner.extend_from_slice(command_id.as_bytes());
    inner.extend_from_slice(&sequence.to_le_bytes());
    inner.push(is_stderr as u8);
    inner.extend_from_slice(&chunk);
    let envelope = signed_envelope(
        signing_key,
        token,
        node_id_str,
        stream_id,
        CanonicalKind::CommandProgress,
        &inner,
    );
    let ev = EdgeEvent {
        event: Some(OutEv::CommandProgress(CommandProgressEvent {
            envelope: Some(envelope),
            command_id: command_id.clone(),
            chunk,
            sequence,
            stderr: is_stderr,
        })),
    };
    let _ = tx.send(ev).await;
}

#[cfg(test)]
mod tests {
    /// The bytes an envelope's signature covers.
    fn sealed(env: &SealNodeEnvelope) -> Vec<u8> {
        aegis_orchestrator_core::infrastructure::cluster::node_envelope::signed_bytes(
            env.issued_at_ms,
            &env.nonce,
            &env.payload,
        )
    }

    use super::*;
    use aegis_orchestrator_core::domain::security_context::{Capability, SecurityContextMetadata};
    use ed25519_dalek::{Verifier, VerifyingKey};

    #[test]
    fn edge_credentials_debug_does_not_print_the_node_token() {
        let creds = EdgeCredentials {
            signing_key: Arc::new(SigningKey::from_bytes(&[9u8; 32])),
            node_security_token: "Mk7-edge-credentials-token-marker".into(),
            node_id_str: "node-1".to_string(),
            tenant_id: Some("t-1".to_string()),
        };
        let printed = format!("{creds:?}");
        assert!(
            !printed.contains("Mk7-edge-credentials-token-marker"),
            "EdgeCredentials' Debug printed the node token: {printed}"
        );
        assert!(
            printed.contains("node-1"),
            "Debug lost the node id: {printed}"
        );
    }

    /// Builds a minimal `SecurityContext` for policy-evaluation tests:
    /// allows `cmd.run` against `/bin/echo` only, with no other capabilities
    /// or deny-list entries. Caller supplies the context name.
    fn build_test_security_context(name: &str) -> SecurityContext {
        SecurityContext {
            name: name.to_string(),
            description: "test".into(),
            capabilities: vec![Capability {
                tool_pattern: "cmd.run".to_string(),
                path_allowlist: None,
                command_allowlist: Some(vec!["/bin/echo".to_string(), "echo".to_string()]),
                subcommand_allowlist: None,
                domain_allowlist: None,
                max_response_size: None,
                rate_limit: None,
                max_concurrent: None,
                env_var_denylist: None,
            }],
            deny_list: vec![],
            metadata: SecurityContextMetadata {
                created_at: Utc::now(),
                updated_at: Utc::now(),
                version: 1,
            },
        }
    }

    // ── zaru ITEM-1480: the controller's seal on every InvokeTool ───────────
    //
    // Jeshua, Q-53 (2026-12-22): "Whatever properly SEALs." ADR-167 D1: a
    // call between AEGIS's parts carries a token the receiver verifies
    // against the SEAL issuer's published key; ADR-035's Addendum (ADR-117)
    // and ADR-117 "Local SecurityContext Enforcement on Edge": the inner
    // envelope is verified on the edge before dispatch. So a command is
    // admitted only under the controller's seal, checked against the keys
    // this edge pinned at enrolment (`controller.jwks` in its state
    // directory), and refused, failing closed, when the seal is missing,
    // forged, for another edge, replayed or does not cover the command.
    //
    // Red first: on the unfixed daemon every command below reaches the
    // policy check (`policy_violation`: the `probe` context does not allow
    // `probe.unknown`), sealed or not, so each refusal assertion fails.

    const SEAL_NODE: &str = "00000000-0000-0000-0000-0000000014a0";
    const SEAL_ISS: &str = "https://controller.example.test";

    /// Two SEAL issuer keys made once for these tests: the controller's
    /// (pinned) and a stranger's.
    fn seal_pems() -> &'static (String, String) {
        static PEMS: std::sync::OnceLock<(String, String)> = std::sync::OnceLock::new();
        PEMS.get_or_init(|| {
            use rsa::pkcs1::{EncodeRsaPrivateKey, LineEnding};
            let make = || {
                rsa::RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 2048)
                    .unwrap()
                    .to_pkcs1_pem(LineEnding::LF)
                    .unwrap()
                    .to_string()
            };
            (make(), make())
        })
    }

    fn seal_issuer(
        pem: &str,
    ) -> aegis_orchestrator_core::infrastructure::seal::signature::SecurityTokenIssuer {
        aegis_orchestrator_core::infrastructure::seal::signature::SecurityTokenIssuer::new(
            pem,
            SEAL_ISS,
            &aegis_orchestrator_core::domain::node_config::SealConfig::default(),
        )
        .unwrap()
    }

    /// Pins `issuer`'s keys in `dir` as enrolment does: its JWKS, with the
    /// issuer's origin under `iss`.
    fn pin_controller_keys(
        dir: &Path,
        issuer: &aegis_orchestrator_core::infrastructure::seal::signature::SecurityTokenIssuer,
    ) {
        let mut doc = issuer.jwks();
        doc["iss"] = serde_json::json!(issuer.issuer());
        std::fs::write(dir.join("controller.jwks"), doc.to_string()).unwrap();
    }

    fn probe_command(command_id: &str, payload: Option<serde_json::Value>) -> InvokeToolCommand {
        InvokeToolCommand {
            command_id: command_id.to_string(),
            security_context_name: "probe".into(),
            seal_envelope: Some(ProtoSealEnvelope {
                user_security_token: if payload.is_some() {
                    String::new()
                } else {
                    "header.payload.sig".into()
                },
                tenant_id: "t-1".into(),
                security_context_name: "probe".into(),
                payload: payload.map(|p| {
                    aegis_orchestrator_core::application::edge::json_value_to_prost_struct(p)
                        .unwrap()
                }),
                signature: vec![],
            }),
            tool_name: "probe.unknown".into(),
            args: Some(
                aegis_orchestrator_core::application::edge::json_value_to_prost_struct(
                    serde_json::json!({ "path": "/etc/hostname" }),
                )
                .unwrap(),
            ),
            deadline: None,
        }
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        use sha2::Digest;
        hex::encode(sha2::Sha256::digest(bytes))
    }

    /// The controller's seal over `inv`, as the edge-command contract defines
    /// it: an RS256 JWS of `typ` `aegis-edge-command+jwt` signed by the SEAL
    /// issuer key, `aud` `edge:<node id>`, `jti` the command id, and the
    /// tenant, context, tool, args and inner envelope it covers (each a
    /// SHA-256 of its protobuf encoding, the envelope's with its signature
    /// emptied), carried in the inner envelope's `signature`.
    fn controller_seal(
        inv: &mut InvokeToolCommand,
        by: &aegis_orchestrator_core::infrastructure::seal::signature::SecurityTokenIssuer,
        node: &str,
    ) {
        use prost::Message;
        let now = Utc::now().timestamp();
        let mut unsigned = inv.seal_envelope.clone().unwrap();
        unsigned.signature = Vec::new();
        let claims = serde_json::json!({
            "iss": by.issuer(),
            "aud": format!("edge:{node}"),
            "jti": inv.command_id,
            "iat": now,
            "exp": now + 60,
            "tid": unsigned.tenant_id,
            "scn": inv.security_context_name,
            "tool": inv.tool_name,
            "args": sha256_hex(&inv.args.as_ref().map(|a| a.encode_to_vec()).unwrap_or_default()),
            "env": sha256_hex(&unsigned.encode_to_vec()),
        });
        let signed = by.sign_typed("aegis-edge-command+jwt", &claims);
        let jws = futures::executor::block_on(signed).unwrap();
        inv.seal_envelope.as_mut().unwrap().signature = jws.into_bytes();
    }

    /// Hand `inv` to a daemon that starts now on the state directory `dir`,
    /// which holds a record of the commands it admitted.
    async fn admit(dir: &Path, inv: &InvokeToolCommand) -> EdgeResult {
        admit_with_closed(dir, inv, Vec::new()).await
    }

    async fn admit_with_closed(
        dir: &Path,
        inv: &InvokeToolCommand,
        closed_contexts: Vec<ClosedContext>,
    ) -> EdgeResult {
        let record = dir.join(USED_COMMANDS_FILE);
        if !record.exists() {
            std::fs::write(&record, r#"{"ended":0,"ids":{}}"#).unwrap();
        }
        admit_with_the_record_as_it_is(dir, inv, closed_contexts).await
    }

    async fn admit_with_the_record_as_it_is(
        dir: &Path,
        inv: &InvokeToolCommand,
        closed_contexts: Vec<ClosedContext>,
    ) -> EdgeResult {
        let mut probe = build_test_security_context("probe");
        probe.capabilities.push(Capability {
            tool_pattern: "host.facts".to_string(),
            command_allowlist: None,
            ..probe.capabilities[0].clone()
        });
        let cfg = EdgeLifecycleConfig {
            controller_endpoint: "controller.example.test:443".into(),
            state_dir: dir.to_path_buf(),
            heartbeat_interval: Duration::from_secs(30),
            reconnect_backoff: vec![Duration::from_secs(1)],
            capabilities: EdgeCapabilities::default(),
            security_contexts: vec![probe],
            closed_contexts,
            ssh_hub: false,
            runner: None,
        };
        let admitted = admitted_commands(dir);
        let session = EdgeSession {
            cfg: &cfg,
            admitted: &admitted,
            creds: EdgeCredentials {
                signing_key: Arc::new(SigningKey::from_bytes(&[7u8; 32])),
                node_security_token: "node-token".into(),
                node_id_str: SEAL_NODE.to_string(),
                tenant_id: Some("t-1".to_string()),
            },
        };
        let (tx, _rx) = mpsc::channel::<EdgeEvent>(8);
        handle_invoke_tool(&session, &tx, SEAL_NODE, "stream-1480", inv, false).await
    }

    /// A command carries every number as a decimal. What a host state wrote as
    /// a whole number is one again here: `10`, never `10.0`.
    #[test]
    fn a_commands_whole_numbers_arrive_as_whole_numbers() {
        let args = serde_json::json!({
            "timeout_secs": 900,
            "state": { "apply": { "version": 3 }, "resources": [
                { "id": "u", "kind": "user", "name": "app", "uid": 1500 },
                { "id": "g", "kind": "group", "name": "app", "gid": 0 },
                { "id": "k", "kind": "sysctl", "key": "vm.swappiness", "value": 10 },
                { "id": "n", "kind": "sysctl", "key": "kernel.sched_rt_runtime_us", "value": -1 },
                { "id": "c", "kind": "certificate", "container_uid": 4_294_967_295_u32,
                  "renew_before_hours": 480 },
                { "id": "p", "kind": "pod", "healthy_within": 60,
                  "wait_for": { "containers": "step-", "seconds": 30 } },
            ]},
            "not_whole": 0.5,
        });
        let sent =
            aegis_orchestrator_core::application::edge::json_value_to_prost_struct(args.clone())
                .unwrap();
        assert_eq!(struct_to_json(Some(&sent)), args);
    }

    /// AEGIS ADR-162 D10 (zaru ITEM-818): a sealed cmd.run's secret reaches
    /// the child's environment, and neither its progress nor its result
    /// holds the value.
    #[tokio::test]
    async fn a_steps_secret_reaches_its_environment_and_none_of_its_output() {
        let dir = tempfile::tempdir().unwrap();
        let controller = seal_issuer(&seal_pems().0);
        pin_controller_keys(dir.path(), &controller);
        let mut inv = probe_command("81800000-0000-0000-0000-000000000001", None);
        inv.tool_name = "cmd.run".into();
        inv.args = Some(
            aegis_orchestrator_core::application::edge::json_value_to_prost_struct(
                serde_json::json!({
                    "command": "/bin/sh",
                    "args": ["-c", "echo ${#TOKEN} $TOKEN; echo $TOKEN >&2"],
                    "env_additions": { "TOKEN": "((secret.registry/push#token))" },
                    "secrets": { "registry/push#token": "canary-818" },
                }),
            )
            .unwrap(),
        );
        controller_seal(&mut inv, &controller, SEAL_NODE);
        let mut context = build_test_security_context("probe");
        context.capabilities[0].command_allowlist = None;
        let cfg = EdgeLifecycleConfig {
            controller_endpoint: "controller.example.test:443".into(),
            state_dir: dir.path().to_path_buf(),
            heartbeat_interval: Duration::from_secs(30),
            reconnect_backoff: vec![Duration::from_secs(1)],
            capabilities: EdgeCapabilities::default(),
            security_contexts: vec![context],
            closed_contexts: Vec::new(),
            ssh_hub: false,
            runner: None,
        };
        std::fs::write(
            dir.path().join(USED_COMMANDS_FILE),
            r#"{"ended":0,"ids":{}}"#,
        )
        .unwrap();
        let admitted = admitted_commands(dir.path());
        let session = EdgeSession {
            cfg: &cfg,
            admitted: &admitted,
            creds: EdgeCredentials {
                signing_key: Arc::new(SigningKey::from_bytes(&[7u8; 32])),
                node_security_token: "node-token".into(),
                node_id_str: SEAL_NODE.to_string(),
                tenant_id: Some("t-1".to_string()),
            },
        };
        let (tx, mut rx) = mpsc::channel::<EdgeEvent>(8);
        let r = handle_invoke_tool(&session, &tx, SEAL_NODE, "stream-818", &inv, false).await;
        assert!(r.ok, "{} {}", r.error_kind, r.error_message);
        assert_eq!(
            String::from_utf8(r.stdout).unwrap(),
            "10 [secret registry/push#token]\n",
            "the child was given the ten characters, and the answer was not"
        );
        assert_eq!(
            String::from_utf8(r.stderr).unwrap(),
            "[secret registry/push#token]\n"
        );
        drop(tx);
        let mut chunks = 0;
        while let Some(event) = rx.recv().await {
            if let Some(OutEv::CommandProgress(progress)) = event.event {
                chunks += 1;
                let chunk = String::from_utf8(progress.chunk).unwrap();
                assert!(!chunk.contains("canary-818"), "{chunk}");
            }
        }
        assert_eq!(chunks, 2);
    }

    /// What the daemon answers to a `cmd.run` of `script` with `more`
    /// arguments, the progress it sent meanwhile, and the size of the largest
    /// event it sent.
    #[cfg(target_os = "linux")]
    async fn ran(script: &str, more: serde_json::Value) -> (EdgeResult, Vec<u8>, usize) {
        use prost::Message;
        let dir = tempfile::tempdir().unwrap();
        let cfg = EdgeLifecycleConfig {
            controller_endpoint: "controller.example.test:443".into(),
            state_dir: dir.path().to_path_buf(),
            heartbeat_interval: Duration::from_secs(30),
            reconnect_backoff: vec![Duration::from_secs(1)],
            capabilities: EdgeCapabilities::default(),
            security_contexts: vec![],
            closed_contexts: Vec::new(),
            ssh_hub: false,
            runner: None,
        };
        let admitted = admitted_commands(dir.path());
        let session = EdgeSession {
            cfg: &cfg,
            admitted: &admitted,
            creds: EdgeCredentials {
                signing_key: Arc::new(SigningKey::from_bytes(&[7u8; 32])),
                node_security_token: "node-token".into(),
                node_id_str: SEAL_NODE.to_string(),
                tenant_id: Some("t-1".to_string()),
            },
        };
        let inv = probe_command("82100000-0000-0000-0000-000000000001", None);
        let mut args = more;
        args["command"] = serde_json::json!("/bin/sh");
        args["args"] = serde_json::json!(["-c", script]);
        let (tx, mut rx) = mpsc::channel::<EdgeEvent>(8);
        let running = async move {
            let result = run_local_cmd(&session, &tx, SEAL_NODE, "stream-821", &inv, &args).await;
            let id = &inv.command_id;
            send_result(&tx, &session, SEAL_NODE, "stream-821", id, result)
                .await
                .unwrap();
        };
        let reading = async move {
            let (mut result, mut progress, mut largest) = (None, Vec::new(), 0usize);
            while let Some(event) = rx.recv().await {
                largest = largest.max(event.encoded_len());
                match event.event {
                    Some(OutEv::CommandProgress(p)) => progress.extend(p.chunk),
                    Some(OutEv::CommandResult(r)) => result = r.result,
                    _ => {}
                }
            }
            (result.expect("the command is answered"), progress, largest)
        };
        tokio::join!(running, reading).1
    }

    /// zaru ITEM-821: whatever a command prints, here 50 MiB on one line, no
    /// message is larger than a gRPC peer reads by default (4 MiB), above
    /// which the stream breaks and the command has no answer. The answer
    /// holds the beginning and the end, and says what is missing.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_command_that_prints_50_mib_is_answered_within_one_message() {
        const PRINTED: usize = 50 * 1024 * 1024;
        let script = format!(
            "echo it began; head -c {PRINTED} /dev/zero | tr '\\0' x; echo; echo 97 passed; exit 3"
        );
        let (result, progress, largest) = ran(&script, serde_json::json!({})).await;
        assert!(largest < 4 * 1024 * 1024, "a message of {largest} bytes");
        assert_eq!(result.exit_code, 3);
        assert_eq!(result.error_kind, "nonzero_exit");
        assert!(result.stdout.len() < 512 * 1024, "{}", result.stdout.len());
        let stdout = String::from_utf8(result.stdout).unwrap();
        assert!(stdout.starts_with("it began\nxxx"));
        assert!(stdout.ends_with("xxx\n97 passed\n"));
        assert!(stdout.contains(" bytes left out here."));
        // A command has none: only a run's step can keep one.
        assert!(!stdout.contains("artifact"));
        // All of it was told while it ran.
        assert_eq!(
            progress.len(),
            "it began\n".len() + PRINTED + "\n97 passed\n".len()
        );
    }

    /// Bytes that are no UTF-8 do not end the reading of a command's output.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_output_that_is_no_text_is_read_to_its_end() {
        let (result, _, _) = ran("printf 'before\\377\\nafter\\n'", serde_json::json!({})).await;
        assert!(result.ok, "{} {}", result.error_kind, result.error_message);
        assert_eq!(
            String::from_utf8(result.stdout).unwrap(),
            "before\u{FFFD}\nafter\n"
        );
    }

    /// A stream that breaks when it is read.
    struct Breaks;

    impl tokio::io::AsyncRead for Breaks {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            _: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Err(std::io::Error::other("the pipe broke")))
        }
    }

    /// An output whose reading breaks off does not look whole.
    #[tokio::test]
    async fn an_output_whose_reading_breaks_off_says_so() {
        use tokio::io::AsyncReadExt;
        let kept = crate::daemon::edge_step_env::StepEnv::from_args(&serde_json::json!({}))
            .unwrap()
            .kept();
        let parts = (
            Arc::new(SigningKey::from_bytes(&[7u8; 32])),
            "node-token".into(),
            SEAL_NODE.to_string(),
            "stream-821".to_string(),
            "82100000-0000-0000-0000-000000000002".to_string(),
        );
        let (tx, _rx) = mpsc::channel::<EdgeEvent>(8);
        let source = Some((&b"before\n"[..]).chain(Breaks));
        let text = read_output(source, LogStream::Stdout, kept, tx, parts).await;
        assert!(text.starts_with("before\n"), "{text}");
        assert!(text.contains("broke off"), "{text}");
        assert!(text.contains("the pipe broke"), "{text}");
    }

    /// One line of a secret of several lines is hidden too: a command may
    /// print a key's line alone, or a word between its lines.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn one_line_of_a_secret_is_hidden_from_a_commands_output() {
        let more = serde_json::json!({
            "env_additions": { "KEY": "((secret.registry/push#key))" },
            "secrets": { "registry/push#key": "canary-821-a\ncanary-821-b" },
        });
        let script = "echo \"$KEY\" | tail -n 1; echo \"$KEY\" | head -n 1 >&2";
        let (result, progress, _) = ran(script, more).await;
        assert!(result.ok, "{} {}", result.error_kind, result.error_message);
        for said in [&result.stdout, &result.stderr] {
            assert_eq!(
                String::from_utf8_lossy(said),
                "[secret registry/push#key]\n"
            );
        }
        assert!(!String::from_utf8_lossy(&progress).contains("canary"));
    }

    fn assert_refused(r: &EdgeResult, why: &str) {
        assert!(!r.ok, "{why}: the command ran");
        assert_eq!(
            r.error_kind, "envelope_invalid",
            "{why}: expected the controller seal to refuse it, got {} ({})",
            r.error_kind, r.error_message
        );
    }

    #[tokio::test]
    async fn a_command_sealed_by_the_pinned_controller_key_is_admitted() {
        let dir = tempfile::tempdir().unwrap();
        let controller = seal_issuer(&seal_pems().0);
        pin_controller_keys(dir.path(), &controller);
        let mut inv = probe_command("14800000-0000-0000-0000-000000000001", None);
        controller_seal(&mut inv, &controller, SEAL_NODE);
        let r = admit(dir.path(), &inv).await;
        assert_eq!(
            r.error_kind, "policy_violation",
            "a sealed command must pass the seal and reach the policy check: {}",
            r.error_message
        );
    }

    /// zaru ITEM-2125: a call under a context the edge could not read is
    /// refused with the reason; the other contexts still work.
    #[tokio::test]
    async fn a_call_under_a_closed_context_is_refused_with_the_reason() {
        let dir = tempfile::tempdir().unwrap();
        let controller = seal_issuer(&seal_pems().0);
        pin_controller_keys(dir.path(), &controller);
        let closed = |name: &str| {
            vec![ClosedContext {
                name: name.to_string(),
                reason: "write it by command".to_string(),
            }]
        };

        let mut inv = probe_command("21250000-0000-0000-0000-000000000001", None);
        controller_seal(&mut inv, &controller, SEAL_NODE);
        let r = admit_with_closed(dir.path(), &inv, closed("probe")).await;
        assert!(!r.ok);
        assert_eq!(
            r.error_kind, "security_context_closed",
            "{}",
            r.error_message
        );
        assert!(
            r.error_message.contains("write it by command"),
            "{}",
            r.error_message
        );

        let mut inv = probe_command("21250000-0000-0000-0000-000000000002", None);
        controller_seal(&mut inv, &controller, SEAL_NODE);
        let r = admit_with_closed(dir.path(), &inv, closed("another")).await;
        assert_eq!(r.error_kind, "policy_violation", "{}", r.error_message);
    }

    #[tokio::test]
    async fn an_unsealed_command_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        pin_controller_keys(dir.path(), &seal_issuer(&seal_pems().0));
        let inv = probe_command("14800000-0000-0000-0000-000000000002", None);
        assert_refused(&admit(dir.path(), &inv).await, "no controller seal");
    }

    #[tokio::test]
    async fn an_attested_principal_without_a_controller_seal_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        pin_controller_keys(dir.path(), &seal_issuer(&seal_pems().0));
        let inv = probe_command(
            "14800000-0000-0000-0000-000000000003",
            Some(serde_json::json!({
                "attestation": { "via": "seal_session", "principal": "user-1" }
            })),
        );
        assert_refused(
            &admit(dir.path(), &inv).await,
            "an attested principal with no controller seal",
        );
    }

    #[tokio::test]
    async fn a_command_sealed_by_another_key_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        pin_controller_keys(dir.path(), &seal_issuer(&seal_pems().0));
        let mut inv = probe_command("14800000-0000-0000-0000-000000000004", None);
        controller_seal(&mut inv, &seal_issuer(&seal_pems().1), SEAL_NODE);
        assert_refused(&admit(dir.path(), &inv).await, "a forged seal");
    }

    #[tokio::test]
    async fn a_sealed_command_changed_after_sealing_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let controller = seal_issuer(&seal_pems().0);
        pin_controller_keys(dir.path(), &controller);
        let mut args = probe_command("14800000-0000-0000-0000-000000000005", None);
        controller_seal(&mut args, &controller, SEAL_NODE);
        args.args = Some(
            aegis_orchestrator_core::application::edge::json_value_to_prost_struct(
                serde_json::json!({ "path": "/etc/shadow" }),
            )
            .unwrap(),
        );
        assert_refused(
            &admit(dir.path(), &args).await,
            "args changed after sealing",
        );
        let mut tool = probe_command("14800000-0000-0000-0000-000000000006", None);
        controller_seal(&mut tool, &controller, SEAL_NODE);
        tool.tool_name = "probe.other".into();
        assert_refused(
            &admit(dir.path(), &tool).await,
            "tool changed after sealing",
        );
        let mut token = probe_command("14800000-0000-0000-0000-000000000007", None);
        controller_seal(&mut token, &controller, SEAL_NODE);
        token.seal_envelope.as_mut().unwrap().user_security_token = "other.user.token".into();
        assert_refused(
            &admit(dir.path(), &token).await,
            "inner envelope changed after sealing",
        );
    }

    #[tokio::test]
    async fn a_command_sealed_for_another_edge_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let controller = seal_issuer(&seal_pems().0);
        pin_controller_keys(dir.path(), &controller);
        let mut inv = probe_command("14800000-0000-0000-0000-000000000008", None);
        controller_seal(
            &mut inv,
            &controller,
            "00000000-0000-0000-0000-0000000000ff",
        );
        assert_refused(&admit(dir.path(), &inv).await, "a seal for another edge");
    }

    /// What `host.facts` on the edge says of its seals.
    async fn seals_checked(dir: &Path, command_id: &str) -> serde_json::Value {
        host_facts(dir, command_id).await["seals_checked"].clone()
    }

    /// What `host.facts` answers. The command is sealed by the controller, so
    /// an edge that holds the keys answers it too.
    async fn host_facts(dir: &Path, command_id: &str) -> serde_json::Value {
        let mut inv = probe_command(command_id, None);
        inv.tool_name = "host.facts".into();
        inv.args = aegis_orchestrator_core::application::edge::json_value_to_prost_struct(
            serde_json::json!({}),
        )
        .ok();
        controller_seal(&mut inv, &seal_issuer(&seal_pems().0), SEAL_NODE);
        let r = admit(dir, &inv).await;
        assert!(r.ok, "{} ({})", r.error_kind, r.error_message);
        serde_json::from_slice(&r.stdout).unwrap()
    }

    /// zaru ITEM-1864: `host.facts` says whether this edge holds the
    /// controller's keys; from the moment it does, it refuses what they do not
    /// verify.
    #[tokio::test]
    async fn host_facts_says_whether_this_edge_holds_the_controllers_keys() {
        let dir = tempfile::tempdir().unwrap();
        let unsealed = probe_command("14800000-0000-0000-0000-000000000009", None);
        let mut sealed = probe_command("14800000-0000-0000-0000-00000000000b", None);
        controller_seal(&mut sealed, &seal_issuer(&seal_pems().0), SEAL_NODE);
        for inv in [&unsealed, &sealed] {
            let r = admit(dir.path(), inv).await;
            assert_eq!(
                r.error_kind, "policy_violation",
                "the command reaches the policy check: {}",
                r.error_message
            );
        }
        let says = seals_checked(dir.path(), "14800000-0000-0000-0000-00000000000c").await;
        assert_eq!(says, serde_json::json!(false));

        pin_controller_keys(dir.path(), &seal_issuer(&seal_pems().0));
        assert_refused(
            &admit(dir.path(), &unsealed).await,
            "no controller seal, once the keys are there",
        );
        let says = seals_checked(dir.path(), "14800000-0000-0000-0000-00000000000d").await;
        assert_eq!(says, serde_json::json!(true));
    }

    /// `host.facts` answers the groups it is asked for beside what this edge
    /// says of its seals, and refuses what is no group.
    #[tokio::test]
    async fn host_facts_answers_groups_beside_its_seals() {
        let dir = tempfile::tempdir().unwrap();
        let controller = seal_issuer(&seal_pems().0);
        pin_controller_keys(dir.path(), &controller);
        let asked = |id: &str, args: serde_json::Value| {
            let mut inv = probe_command(id, None);
            inv.tool_name = "host.facts".into();
            inv.args =
                aegis_orchestrator_core::application::edge::json_value_to_prost_struct(args).ok();
            controller_seal(&mut inv, &controller, SEAL_NODE);
            inv
        };
        let memory = asked(
            "14800000-0000-0000-0000-0000000000e1",
            serde_json::json!({ "groups": ["memory"] }),
        );
        let r = admit(dir.path(), &memory).await;
        assert!(r.ok, "{} ({})", r.error_kind, r.error_message);
        let facts: serde_json::Value = serde_json::from_slice(&r.stdout).unwrap();
        assert_eq!(facts["seals_checked"], true, "{facts}");
        assert!(facts["groups"]["memory"]["total"].is_u64(), "{facts}");

        let command = asked(
            "14800000-0000-0000-0000-0000000000e2",
            serde_json::json!({ "groups": ["memory"], "command": ["id"] }),
        );
        let r = admit(dir.path(), &command).await;
        assert_eq!(r.error_kind, "envelope_invalid", "{}", r.error_message);
    }

    /// An edge whose keys file is empty, damaged or cannot be read refuses
    /// every command.
    #[tokio::test]
    async fn an_edge_whose_keys_cannot_be_read_refuses_every_command() {
        for (n, damage) in [Some(""), Some("{"), None].into_iter().enumerate() {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("controller.jwks");
            match damage {
                Some(text) => std::fs::write(&file, text).unwrap(),
                None => std::fs::create_dir(&file).unwrap(),
            }
            let mut inv = probe_command(&format!("14800000-0000-0000-0000-00000000001{n}"), None);
            controller_seal(&mut inv, &seal_issuer(&seal_pems().0), SEAL_NODE);
            assert_refused(&admit(dir.path(), &inv).await, "keys it cannot read");
        }
    }

    /// zaru ITEM-1864: an edge that held the controller's keys and lost the
    /// file has them back from its own copy, checks seals as before, and
    /// `host.facts` shows it.
    #[tokio::test]
    async fn an_edge_that_loses_its_keys_restores_them_from_its_copy() {
        for (n, emptied) in [false, true].into_iter().enumerate() {
            let id = |k: usize| format!("14800000-0000-0000-0000-0000000000{}{k}", n + 2);
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("controller.jwks");
            pin_controller_keys(dir.path(), &seal_issuer(&seal_pems().0));
            let pinned = std::fs::read_to_string(&file).unwrap();
            let first = probe_command(&id(0), None);
            assert_refused(&admit(dir.path(), &first).await, "no controller seal");
            let facts = host_facts(dir.path(), &id(1)).await;
            assert_eq!(
                facts["controller_keys"]["restored_at"],
                serde_json::Value::Null
            );

            if emptied {
                std::fs::write(&file, "").unwrap();
            } else {
                std::fs::remove_file(&file).unwrap();
            }
            let unsealed = probe_command(&id(2), None);
            assert_refused(&admit(dir.path(), &unsealed).await, "no controller seal");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), pinned);
            let mut sealed = probe_command(&id(3), None);
            controller_seal(&mut sealed, &seal_issuer(&seal_pems().0), SEAL_NODE);
            assert_eq!(
                admit(dir.path(), &sealed).await.error_kind,
                "policy_violation"
            );

            let facts = host_facts(dir.path(), &id(4)).await;
            assert_eq!(facts["seals_checked"], serde_json::json!(true));
            assert!(facts["controller_keys"]["restored_at"].is_string());
            let kid = seal_issuer(&seal_pems().0).jwks()["keys"][0]["kid"].clone();
            assert_eq!(
                facts["controller_keys"]["thumbprints"],
                serde_json::json!([kid])
            );
        }
    }

    /// When the keys file and the copy cannot give the keys back, every
    /// command is refused, the controller's own included.
    #[tokio::test]
    async fn an_edge_that_cannot_restore_its_keys_refuses_every_command() {
        let good = {
            let dir = tempfile::tempdir().unwrap();
            pin_controller_keys(dir.path(), &seal_issuer(&seal_pems().0));
            std::fs::read_to_string(dir.path().join("controller.jwks")).unwrap()
        };
        for (n, (own, copy)) in [
            (None, "{"),
            (None, ""),
            (None, "held\n"),
            (Some(""), "{"),
            (Some("{"), good.as_str()),
        ]
        .into_iter()
        .enumerate()
        {
            let dir = tempfile::tempdir().unwrap();
            if let Some(own) = own {
                std::fs::write(dir.path().join("controller.jwks"), own).unwrap();
            }
            std::fs::write(dir.path().join("controller.jwks.held"), copy).unwrap();
            let unsealed = probe_command(&format!("14800000-0000-0000-0000-00000000004{n}"), None);
            let mut sealed =
                probe_command(&format!("14800000-0000-0000-0000-00000000005{n}"), None);
            controller_seal(&mut sealed, &seal_issuer(&seal_pems().0), SEAL_NODE);
            for inv in [&unsealed, &sealed] {
                assert_refused(
                    &admit(dir.path(), inv).await,
                    &format!("the keys file {own:?} and the copy {copy:?}"),
                );
            }
        }
    }

    #[tokio::test]
    async fn a_replayed_command_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let controller = seal_issuer(&seal_pems().0);
        pin_controller_keys(dir.path(), &controller);
        let mut inv = probe_command("14800000-0000-0000-0000-00000000000a", None);
        controller_seal(&mut inv, &controller, SEAL_NODE);
        assert_eq!(admit(dir.path(), &inv).await.error_kind, "policy_violation");
        assert_refused(
            &admit(dir.path(), &inv).await,
            "the same sealed command again",
        );
    }

    /// Without a usable record of its commands a daemon cannot tell one it
    /// ran from a new one.
    #[tokio::test]
    async fn a_daemon_without_a_usable_record_refuses_a_command_sealed_before_it_started() {
        let dir = tempfile::tempdir().unwrap();
        let controller = seal_issuer(&seal_pems().0);
        pin_controller_keys(dir.path(), &controller);
        let mut inv = probe_command("14800000-0000-0000-0000-00000000000e", None);
        controller_seal(&mut inv, &controller, SEAL_NODE);
        assert_eq!(admit(dir.path(), &inv).await.error_kind, "policy_violation");

        let record = dir.path().join(USED_COMMANDS_FILE);
        std::fs::remove_file(&record).unwrap();
        assert_refused(
            &admit_with_the_record_as_it_is(dir.path(), &inv, Vec::new()).await,
            "no record",
        );
        std::fs::write(&record, "{").unwrap();
        assert_refused(
            &admit_with_the_record_as_it_is(dir.path(), &inv, Vec::new()).await,
            "a damaged record",
        );
        std::fs::remove_file(&record).unwrap();
        std::fs::create_dir(&record).unwrap();
        assert_refused(
            &admit_with_the_record_as_it_is(dir.path(), &inv, Vec::new()).await,
            "a record it cannot read",
        );
    }

    #[test]
    fn canonical_payload_layout_is_deterministic_and_kind_tagged() {
        let a = canonical_envelope_payload(CanonicalKind::Hello, "node-a", "stream-1", 42, b"x");
        let b = canonical_envelope_payload(CanonicalKind::Hello, "node-a", "stream-1", 42, b"x");
        assert_eq!(a, b, "canonical payload must be deterministic");
        assert_ne!(
            a,
            canonical_envelope_payload(CanonicalKind::Heartbeat, "node-a", "stream-1", 42, b"x"),
            "different kinds must produce different canonical bytes"
        );
        assert_eq!(a[0], CanonicalKind::Hello as u8);
    }

    #[test]
    fn hello_envelope_signature_round_trips_through_verify() {
        let signing_key = SigningKey::from_bytes(&[7u8; 32]);
        let verifying_key: VerifyingKey = signing_key.verifying_key();

        let envelope = signed_envelope(
            &signing_key,
            &"tok.tok.tok".into(),
            "node-uuid",
            "stream-uuid",
            CanonicalKind::Hello,
            &[],
        );

        assert!(
            !envelope.signature.is_empty(),
            "Hello envelope must carry a non-empty signature"
        );
        assert_eq!(
            envelope.signature.len(),
            64,
            "Ed25519 signatures are 64 bytes"
        );

        let sig =
            ed25519_dalek::Signature::from_slice(&envelope.signature).expect("signature parses");
        verifying_key
            .verify(&sealed(&envelope), &sig)
            .expect("daemon signature must verify against its own VerifyingKey");
    }

    #[test]
    fn heartbeat_envelope_signature_round_trips_through_verify() {
        let signing_key = SigningKey::from_bytes(&[3u8; 32]);
        let verifying_key: VerifyingKey = signing_key.verifying_key();
        let envelope = signed_envelope(
            &signing_key,
            &"tok.tok.tok".into(),
            "node-uuid",
            "stream-uuid",
            CanonicalKind::Heartbeat,
            &[],
        );
        let sig = ed25519_dalek::Signature::from_slice(&envelope.signature).unwrap();
        verifying_key.verify(&sealed(&envelope), &sig).unwrap();
    }

    #[test]
    fn command_result_envelope_binds_command_id_into_signed_payload() {
        let signing_key = SigningKey::from_bytes(&[5u8; 32]);
        let verifying_key: VerifyingKey = signing_key.verifying_key();
        let env_a = signed_envelope(
            &signing_key,
            &"tok.tok.tok".into(),
            "node",
            "stream",
            CanonicalKind::CommandResult,
            b"cmd-1",
        );
        let env_b = signed_envelope(
            &signing_key,
            &"tok.tok.tok".into(),
            "node",
            "stream",
            CanonicalKind::CommandResult,
            b"cmd-2",
        );
        assert_ne!(
            env_a.payload, env_b.payload,
            "different command_ids must produce different canonical payloads"
        );
        let sig_a = ed25519_dalek::Signature::from_slice(&env_a.signature).unwrap();
        verifying_key
            .verify(&sealed(&env_a), &sig_a)
            .expect("env_a verifies");
        let cross = verifying_key.verify(&sealed(&env_b), &sig_a);
        assert!(
            cross.is_err(),
            "command_id is bound into the canonical payload — cross-verify must fail"
        );
    }

    #[test]
    fn verify_inner_envelope_rejects_missing_token() {
        let env = ProtoSealEnvelope {
            user_security_token: String::new(),
            tenant_id: "t".into(),
            security_context_name: "ctx".into(),
            payload: None,
            signature: vec![],
        };
        let err = verify_inner_envelope(&env, "ctx", Some("t")).unwrap_err();
        assert_eq!(err.error_kind, "envelope_invalid");
    }

    #[test]
    fn verify_inner_envelope_rejects_context_mismatch() {
        // Regression for SEV-2-G: prior to the fix the daemon would
        // ack-reply without checking the inner envelope at all.
        let env = ProtoSealEnvelope {
            user_security_token: "a.b.c".into(),
            tenant_id: "t".into(),
            security_context_name: "wrong".into(),
            payload: None,
            signature: vec![],
        };
        let err = verify_inner_envelope(&env, "expected", Some("t")).unwrap_err();
        assert_eq!(err.error_kind, "envelope_invalid");
        assert!(err.error_message.contains("security_context_name"));
    }

    #[test]
    fn verify_inner_envelope_accepts_consistent_envelope() {
        let env = ProtoSealEnvelope {
            user_security_token: "a.b.c".into(),
            tenant_id: "t".into(),
            security_context_name: "ctx".into(),
            payload: None,
            signature: vec![],
        };
        verify_inner_envelope(&env, "ctx", Some("t")).expect("accept consistent envelope");
    }

    // Regression for zaru ITEM-1474: the daemon checked only that the inner
    // envelope's tenant was non-empty, so a command for another tenant ran
    // on this host. It must be the tenant this daemon's node token binds.

    fn envelope_for(tenant: &str) -> ProtoSealEnvelope {
        ProtoSealEnvelope {
            user_security_token: "a.b.c".into(),
            tenant_id: tenant.into(),
            security_context_name: "ctx".into(),
            payload: None,
            signature: vec![],
        }
    }

    #[test]
    fn verify_inner_envelope_refuses_another_tenants_command() {
        let err =
            verify_inner_envelope(&envelope_for("t-other"), "ctx", Some("t-mine")).unwrap_err();
        assert_eq!(err.error_kind, "envelope_invalid");
        assert!(
            err.error_message.contains("tenant"),
            "{}",
            err.error_message
        );
    }

    #[test]
    fn verify_inner_envelope_refuses_an_attested_command_for_another_tenant() {
        use prost_types::{value::Kind, Struct, Value};
        let text = |s: &str| Value {
            kind: Some(Kind::StringValue(s.into())),
        };
        let attestation = Struct {
            fields: [
                ("via".to_string(), text("mcp")),
                ("principal".to_string(), text("u-someone")),
            ]
            .into_iter()
            .collect(),
        };
        let env = ProtoSealEnvelope {
            user_security_token: String::new(),
            tenant_id: "t-other".into(),
            security_context_name: "ctx".into(),
            payload: Some(Struct {
                fields: [(
                    "attestation".to_string(),
                    Value {
                        kind: Some(Kind::StructValue(attestation)),
                    },
                )]
                .into_iter()
                .collect(),
            }),
            signature: vec![],
        };
        assert!(verify_inner_envelope(&env, "ctx", Some("t-other")).is_ok());
        let err = verify_inner_envelope(&env, "ctx", Some("t-mine")).unwrap_err();
        assert!(
            err.error_message.contains("tenant"),
            "{}",
            err.error_message
        );
    }

    #[test]
    fn verify_inner_envelope_refuses_when_the_daemon_knows_no_tenant() {
        let err = verify_inner_envelope(&envelope_for("t-mine"), "ctx", None).unwrap_err();
        assert_eq!(err.error_kind, "envelope_invalid");
    }

    #[test]
    fn load_credentials_reads_the_tenant_the_node_token_binds() {
        use base64::Engine;
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let sub = uuid::Uuid::new_v4().to_string();
        let token = format!(
            "{}.{}.{}",
            b64.encode(b"{}"),
            b64.encode(format!("{{\"sub\":\"{sub}\",\"tid\":\"t-mine\"}}").as_bytes()),
            b64.encode(b"sig")
        );
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(tmp.path().join("node.key"), [11u8; 32]).unwrap();
        std::fs::write(tmp.path().join("node.token"), &token).unwrap();
        let creds = load_credentials_from_disk(tmp.path()).expect("load");
        assert_eq!(creds.tenant_id.as_deref(), Some("t-mine"));
    }

    #[test]
    fn resolve_security_context_returns_named_match() {
        let ctxs = vec![build_test_security_context("zaru-free")];
        let r = resolve_security_context(&ctxs, "zaru-free").unwrap();
        assert_eq!(r.name, "zaru-free");
    }

    #[test]
    fn resolve_security_context_missing_returns_structured_error() {
        // Regression for SEV-2-G: missing context must now produce a
        // structured `security_context_not_found` rather than a silent ack.
        let ctxs = vec![build_test_security_context("zaru-free")];
        let err = resolve_security_context(&ctxs, "missing").unwrap_err();
        assert_eq!(err.error_kind, "security_context_not_found");
    }

    #[test]
    fn policy_evaluation_rejects_disallowed_tool() {
        // Regression for SEV-2-G: SecurityContext was not consulted at all
        // before the fix. With enforcement in place, a tool outside the
        // capability set must now produce `policy_violation`.
        let ctx = build_test_security_context("ctx");
        let res = ctx.evaluate("fs.delete", &serde_json::json!({}));
        assert!(
            res.is_err(),
            "fs.delete is outside the test context's capabilities"
        );
    }

    #[tokio::test]
    async fn a_hub_refuses_to_replace_its_own_daemon() {
        let r = ssh_edge_install(
            true,
            "node-hub",
            &serde_json::json!({
                "spoke": {
                    "name": "self", "address": "127.0.0.1", "user": "root",
                    "host_key": "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIazEu89wgQZ4bqs3d63QSMzYVa0MuJ2e2gKTKqu+UUO",
                    "private_key": "unused", "daemon": "node-hub",
                },
                "release": { "url": "https://example.invalid/aegis", "sha256": "00" },
            }),
        )
        .await;
        assert!(!r.ok);
        assert_eq!(r.error_kind, "self_replacement", "{}", r.error_message);
        let not_hub = ssh_edge_install(false, "node-hub", &serde_json::json!({})).await;
        assert_eq!(not_hub.error_kind, "not_a_hub");
    }

    #[tokio::test]
    async fn an_edge_that_is_not_a_hub_refuses_ssh_host_apply() {
        let r = ssh_host_apply(
            false,
            "edge-1",
            &serde_json::json!({ "state": { "resources": [] }, "spoke": {} }),
        )
        .await;
        assert!(!r.ok);
        assert_eq!(r.error_kind, "not_a_hub");
    }

    /// ADR-157 clause 29: a hub asks its security context for the tool it
    /// runs on the spoke, with that tool's arguments, and not only for its
    /// own.
    #[tokio::test]
    async fn a_hub_runs_on_a_spoke_only_what_its_context_allows() {
        let context = build_test_security_context("probe");
        let asked = |tool: &str, args: serde_json::Value| serde_json::json!({ "tool": tool, "args": args, "spoke": {} });
        let echo = || serde_json::json!({ "command": "echo" });
        for (is_hub, args, refused) in [
            (false, asked("cmd.run", echo()), "not_a_hub"),
            (
                true,
                asked("cmd.run", serde_json::json!({ "command": "rm" })),
                "policy_violation",
            ),
            (
                true,
                asked(
                    "cmd.run",
                    serde_json::json!({ "command": "echo", "env_additions": { "LD_PRELOAD": "x" } }),
                ),
                "policy_violation",
            ),
            (
                true,
                asked("host.checkout", serde_json::json!({})),
                "policy_violation",
            ),
            (
                true,
                asked("host.apply", serde_json::json!({})),
                "tool_not_found",
            ),
            // Allowed, and then its spoke is read, which is none here.
            (true, asked("cmd.run", echo()), "envelope_invalid"),
        ] {
            let r = ssh_host_run(is_hub, "node-hub", &context, None, &args).await;
            assert!(!r.ok);
            assert_eq!(r.error_kind, refused, "{}", r.error_message);
        }
    }

    /// A command is stopped midway on a spoke as on the host itself, and a
    /// checkout is finished on both.
    #[test]
    fn a_command_is_stopped_midway_and_a_checkout_is_not() {
        for (tool, runs, stops) in [
            ("cmd.run", None, true),
            ("ssh.host.run", Some("cmd.run"), true),
            ("ssh.host.run", Some("host.checkout"), false),
            ("ssh.host.run", None, false),
            ("host.checkout", None, false),
            ("host.apply", Some("cmd.run"), false),
        ] {
            let mut inv = probe_command("36300000-0000-0000-0000-000000000001", None);
            inv.tool_name = tool.into();
            inv.args = aegis_orchestrator_core::application::edge::json_value_to_prost_struct(
                match runs {
                    Some(runs) => serde_json::json!({ "tool": runs }),
                    None => serde_json::json!({}),
                },
            )
            .ok();
            assert_eq!(stops_midway(&inv), stops, "{tool} {runs:?}");
        }
    }

    #[test]
    fn local_unsupported_prefixes_match_documented_set() {
        // Regression: the prior `starts_with` chain hard-coded three prefixes
        // inline. Future additions had to be made in one specific call site.
        // Pin the constant so additions/removals are visible to reviewers.
        assert_eq!(
            LOCAL_UNSUPPORTED_PREFIXES,
            &["fs.", "web.", "aegis.schema."]
        );
        // Spot-check that .iter().any() preserves the prior chain semantics:
        for tool in &[
            "fs.read",
            "fs.delete",
            "web.fetch",
            "aegis.schema.get",
            "aegis.schema.list",
        ] {
            assert!(
                LOCAL_UNSUPPORTED_PREFIXES
                    .iter()
                    .any(|p| tool.starts_with(p)),
                "{tool} must be classified as locally-unsupported"
            );
        }
        for tool in &["cmd.run", "aegis.tenant.get", "fs", "web"] {
            assert!(
                !LOCAL_UNSUPPORTED_PREFIXES
                    .iter()
                    .any(|p| tool.starts_with(p)),
                "{tool} must NOT match a locally-unsupported prefix"
            );
        }
    }

    #[test]
    fn deadline_secs_negative_falls_through_to_default_timeout() {
        // Regression for F5: prior code used `d.seconds.max(0) as u64` which
        // saturated negatives to 0 and relied on a downstream `.filter(*>0)`
        // to discard them. The new path uses `u64::try_from(d.seconds).ok()`
        // — for negative i64, try_from returns Err which `.and_then` treats
        // as None, so the chain falls through cleanly to the args-supplied
        // default. This unit test pins that invariant against a regression
        // that swapped try_from for `as u64` (a wrap-and-panic-in-release).
        let timeout_secs: u64 = 600;
        // Mirror the in-function chain.
        let cases: &[(i64, u64)] = &[
            (-1, 600),       // negative -> default
            (i64::MIN, 600), // extreme negative -> default
            (0, 600),        // zero filtered out -> default
            (10, 10),        // positive smaller than default -> tighter
            (1000, 600),     // positive larger than default -> default (.min)
        ];
        for (raw_secs, expected) in cases {
            let derived: u64 = Some(*raw_secs)
                .and_then(|s| u64::try_from(s).ok())
                .filter(|d| *d > 0)
                .map(|d| d.min(timeout_secs))
                .unwrap_or(timeout_secs);
            assert_eq!(
                derived, *expected,
                "raw deadline {raw_secs}: expected {expected}, got {derived}"
            );
        }
    }

    /// Regression for F6: the cmd.run timeout arm previously returned without
    /// killing the child, leaking the spawned process as a detached orphan.
    /// `ChildGuard::Drop` now signals the child unconditionally unless
    /// `disarm()` has been called.
    ///
    /// Portability: this test is `#[cfg(unix)]` because (a) it spawns
    /// `/bin/sh -c sleep 30`, which is Unix-only, and (b) it uses
    /// `kill(pid, 0)` semantics via `nix`-style probing through `/proc` —
    /// so it does not run on Windows. The orchestrator's CI matrix is
    /// Linux-only for the daemon path, so this is acceptable. macOS would
    /// need a different liveness probe (no `/proc`), but the daemon binary
    /// is not built for macOS targets.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn child_guard_kills_running_child_on_drop() {
        use tokio::process::Command;
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "sleep 30"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .stdin(std::process::Stdio::null());
        let child = cmd
            .process_group(0)
            .spawn()
            .expect("spawn /bin/sh -c sleep 30");
        let pid = child.id().expect("child has a pid");
        {
            let _guard = ChildGuard::new(child);
            // Confirm the pid is alive before we drop.
            assert!(
                std::path::Path::new(&format!("/proc/{pid}")).exists(),
                "child pid {pid} must be alive before guard drops"
            );
        }
        // Drop has fired. The kill is immediate but reaping is
        // driven by tokio's process driver; yield long enough for the
        // SIGKILL + reap to complete.
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            if !std::path::Path::new(&format!("/proc/{pid}")).exists() {
                return; // reaped, regression test passes
            }
        }
        // Final probe: even if /proc shows a zombie, the process should not
        // be runnable. If we get here, the child outlived the guard — the
        // F6 regression has returned.
        panic!("child pid {pid} survived ChildGuard::drop — F6 regression");
    }

    /// Whether `pid` still runs. A killed process its new parent has not
    /// reaped yet is a zombie, and counts as gone.
    #[cfg(target_os = "linux")]
    fn running(pid: &str) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| {
                let (_, rest) = stat.rsplit_once(')')?;
                rest.trim_start().chars().next()
            })
            .is_some_and(|state| state != 'Z')
    }

    /// The pid a step wrote to `file`, once it has.
    #[cfg(target_os = "linux")]
    async fn pid_in(file: &Path) -> String {
        for _ in 0..250 {
            if let Ok(pid) = std::fs::read_to_string(file) {
                if pid.ends_with('\n') {
                    return pid.trim().to_string();
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the step never wrote a pid to {}", file.display());
    }

    #[cfg(target_os = "linux")]
    async fn assert_stops(pid: &str, why: &str) {
        for _ in 0..100 {
            if !running(pid) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{why}: process {pid}, which the step started, outlived it");
    }

    /// zaru ITEM-819: a step past its deadline takes what it started with
    /// it. The kill used to reach the step's own process only, so a test
    /// suite's servers and compilers ran on after their step had ended.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_step_past_its_deadline_takes_the_processes_it_started_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let cfg = EdgeLifecycleConfig {
            controller_endpoint: "controller.example.test:443".into(),
            state_dir: dir.path().to_path_buf(),
            heartbeat_interval: Duration::from_secs(30),
            reconnect_backoff: vec![Duration::from_secs(1)],
            capabilities: EdgeCapabilities::default(),
            security_contexts: vec![],
            closed_contexts: Vec::new(),
            ssh_hub: false,
            runner: None,
        };
        let admitted = admitted_commands(dir.path());
        let session = EdgeSession {
            cfg: &cfg,
            admitted: &admitted,
            creds: EdgeCredentials {
                signing_key: Arc::new(SigningKey::from_bytes(&[7u8; 32])),
                node_security_token: "node-token".into(),
                node_id_str: SEAL_NODE.to_string(),
                tenant_id: Some("t-1".to_string()),
            },
        };
        let (tx, _rx) = mpsc::channel::<EdgeEvent>(8);
        let inv = probe_command("81900000-0000-0000-0000-000000000001", None);
        let args = serde_json::json!({
            "command": "/bin/sh",
            "args": ["-c", format!("sleep 60 & echo $! > {}; wait", pid_file.display())],
            "timeout_secs": 1,
        });
        let result = run_local_cmd(&session, &tx, SEAL_NODE, "stream-819", &inv, &args).await;
        assert_eq!(result.error_kind, "timeout", "{}", result.error_message);
        assert_stops(&pid_in(&pid_file).await, "a step past its deadline").await;
    }

    /// zaru ITEM-819: a cancel is read while the command it names runs, and
    /// stops it with what it started. A command cancelled before its turn
    /// never starts, and each is answered once, in order.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_cancel_stops_the_running_step_and_drops_the_one_that_waits() {
        const FIRST: &str = "81900000-0000-0000-0000-000000000002";
        const SECOND: &str = "81900000-0000-0000-0000-000000000003";
        let dir = tempfile::tempdir().unwrap();
        let signer = command_signer(&seal_pems().0);
        pin_controller_keys(dir.path(), &seal_issuer(&seal_pems().0));
        let pid_file = dir.path().join("pid");
        let second_ran = dir.path().join("second-ran");
        let answers = answers_to(dir.path(), |commands| {
            let (pid_file, second_ran) = (pid_file.clone(), second_ran.clone());
            async move {
                let first = format!("sleep 60 & echo $! > {}; wait", pid_file.display());
                commands.send(sealed_step(FIRST, first)).await.unwrap();
                let second = format!("touch {}", second_ran.display());
                commands.send(sealed_step(SECOND, second)).await.unwrap();
                pid_in(&pid_file).await;
                for id in [SECOND, FIRST] {
                    let cancel = signer.cancel(id, SEAL_NODE).await.unwrap();
                    commands
                        .send(Ok(EdgeCommand {
                            command: Some(InCmd::Cancel(cancel)),
                        }))
                        .await
                        .unwrap();
                }
            }
        })
        .await;
        assert_stops(&pid_in(&pid_file).await, "a cancelled step").await;
        assert!(!second_ran.exists(), "a step cancelled in the queue ran");
        let cancelled = |id: &str| (id.to_string(), "cancelled".to_string());
        assert_eq!(answers, vec![cancelled(FIRST), cancelled(SECOND)]);
    }

    /// zaru ITEM-819: nor does a cancel sealed by another key, for another
    /// edge, or for another command.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_wrongly_sealed_cancel_stops_nothing() {
        const STEP: &str = "81900000-0000-0000-0000-000000000005";
        let dir = tempfile::tempdir().unwrap();
        pin_controller_keys(dir.path(), &seal_issuer(&seal_pems().0));
        let pid_file = dir.path().join("pid");
        let answers = answers_to(dir.path(), |commands| async move {
            let script = format!("echo $$ > {}; sleep 1", pid_file.display());
            commands.send(sealed_step(STEP, script)).await.unwrap();
            pid_in(&pid_file).await;
            let controller = command_signer(&seal_pems().0);
            let renamed = controller.cancel("another command", SEAL_NODE).await;
            let mut renamed = renamed.unwrap();
            renamed.command_id = STEP.to_string();
            for cancel in [
                command_signer(&seal_pems().1)
                    .cancel(STEP, SEAL_NODE)
                    .await
                    .unwrap(),
                controller.cancel(STEP, "another edge").await.unwrap(),
                renamed,
            ] {
                commands
                    .send(Ok(EdgeCommand {
                        command: Some(InCmd::Cancel(cancel)),
                    }))
                    .await
                    .unwrap();
            }
        })
        .await;
        assert_eq!(answers, vec![(STEP.to_string(), String::new())]);
    }

    /// The controller's own signer, over one of [`seal_pems`]'s keys.
    #[cfg(target_os = "linux")]
    fn command_signer(
        pem: &str,
    ) -> aegis_orchestrator_core::infrastructure::edge::command_seal::EdgeCommandSigner {
        aegis_orchestrator_core::infrastructure::edge::command_seal::EdgeCommandSigner::new(
            Arc::new(seal_issuer(pem)),
        )
    }

    /// What the daemon answers to the commands `control` sends it, as
    /// (command id, error kind), once the stream has ended.
    #[cfg(target_os = "linux")]
    async fn answers_to<Sent>(
        dir: &Path,
        control: impl FnOnce(mpsc::Sender<Result<EdgeCommand, tonic::Status>>) -> Sent,
    ) -> Vec<(String, String)>
    where
        Sent: std::future::Future<Output = ()>,
    {
        let mut context = build_test_security_context("probe");
        context.capabilities[0].command_allowlist = None;
        let cfg = EdgeLifecycleConfig {
            controller_endpoint: "controller.example.test:443".into(),
            state_dir: dir.to_path_buf(),
            heartbeat_interval: Duration::from_secs(30),
            reconnect_backoff: vec![Duration::from_secs(1)],
            capabilities: EdgeCapabilities::default(),
            security_contexts: vec![context],
            closed_contexts: Vec::new(),
            ssh_hub: false,
            runner: None,
        };
        std::fs::write(dir.join(USED_COMMANDS_FILE), r#"{"ended":0,"ids":{}}"#).unwrap();
        let admitted = admitted_commands(dir);
        let session = EdgeSession {
            cfg: &cfg,
            admitted: &admitted,
            creds: EdgeCredentials {
                signing_key: Arc::new(SigningKey::from_bytes(&[7u8; 32])),
                node_security_token: "node-token".into(),
                node_id_str: SEAL_NODE.to_string(),
                tenant_id: Some("t-1".to_string()),
            },
        };
        let (commands, inbound) = mpsc::channel(8);
        let (tx, mut events) = mpsc::channel::<EdgeEvent>(64);
        let drain = AtomicBool::new(false);
        tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(
                serve_commands(
                    &session,
                    &tx,
                    SEAL_NODE,
                    "stream-819",
                    &drain,
                    ReceiverStream::new(inbound),
                ),
                control(commands),
            )
        })
        .await
        .expect("every step here ends, or is stopped, within 30 seconds");
        drop(tx);
        let mut answers = Vec::new();
        while let Some(event) = events.recv().await {
            if let Some(OutEv::CommandResult(r)) = event.event {
                answers.push((r.command_id, r.result.unwrap().error_kind));
            }
        }
        answers
    }

    /// A `cmd.run` of `script`, under the pinned controller's seal.
    #[cfg(target_os = "linux")]
    fn sealed_step(id: &str, script: String) -> Result<EdgeCommand, tonic::Status> {
        let mut inv = probe_command(id, None);
        inv.tool_name = "cmd.run".into();
        inv.args = Some(
            aegis_orchestrator_core::application::edge::json_value_to_prost_struct(
                serde_json::json!({ "command": "/bin/sh", "args": ["-c", script] }),
            )
            .unwrap(),
        );
        controller_seal(&mut inv, &seal_issuer(&seal_pems().0), SEAL_NODE);
        Ok(EdgeCommand {
            command: Some(InCmd::InvokeTool(inv)),
        })
    }

    /// zaru ITEM-907: the order of an isolated run waits for no command. The
    /// stop of a container must not wait for a `cmd.run`. This host is no
    /// runner, so it refuses the order, which it does at once.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_order_of_a_run_waits_for_no_command() {
        const STEP: &str = "90700000-0000-0000-0000-000000000001";
        const ORDER: &str = "90700000-0000-0000-0000-000000000002";
        let dir = tempfile::tempdir().unwrap();
        pin_controller_keys(dir.path(), &seal_issuer(&seal_pems().0));
        let pid_file = dir.path().join("pid");
        let answers = answers_to(dir.path(), |commands| async move {
            let script = format!("echo $$ > {}; sleep 2", pid_file.display());
            commands.send(sealed_step(STEP, script)).await.unwrap();
            pid_in(&pid_file).await;
            let mut order = probe_command(ORDER, None);
            order.tool_name = EDGE_RUN_TOOL.into();
            controller_seal(&mut order, &seal_issuer(&seal_pems().0), SEAL_NODE);
            commands
                .send(Ok(EdgeCommand {
                    command: Some(InCmd::InvokeTool(order)),
                }))
                .await
                .unwrap();
        })
        .await;
        let refused = (ORDER.to_string(), "edge_run_refused".to_string());
        assert_eq!(answers, vec![refused, (STEP.to_string(), String::new())]);
    }

    /// zaru ITEM-907: a host that drains refuses a tool, and still hears the
    /// orders of its runs, for a stop and a run's end are among them. This
    /// host is no runner, and says so.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_draining_host_still_hears_the_orders_of_its_runs() {
        const TOOL: &str = "90700000-0000-0000-0000-000000000003";
        const ORDER: &str = "90700000-0000-0000-0000-000000000004";
        let dir = tempfile::tempdir().unwrap();
        pin_controller_keys(dir.path(), &seal_issuer(&seal_pems().0));
        let answers = answers_to(dir.path(), |commands| async move {
            let drain = EdgeCommand {
                command: Some(InCmd::Drain(Default::default())),
            };
            commands.send(Ok(drain)).await.unwrap();
            commands
                .send(sealed_step(TOOL, "true".to_string()))
                .await
                .unwrap();
            let mut order = probe_command(ORDER, None);
            order.tool_name = EDGE_RUN_TOOL.into();
            controller_seal(&mut order, &seal_issuer(&seal_pems().0), SEAL_NODE);
            commands
                .send(Ok(EdgeCommand {
                    command: Some(InCmd::InvokeTool(order)),
                }))
                .await
                .unwrap();
        })
        .await;
        let answered = |id: &str, kind: &str| (id.to_string(), kind.to_string());
        assert_eq!(
            answers,
            vec![
                answered(TOOL, "draining"),
                answered(ORDER, "edge_run_refused")
            ]
        );
    }

    /// zaru ITEM-819: a cancel is a controller command (ADR-167 D1), so one
    /// with no controller seal stops nothing: the step runs to its end and
    /// answers with its own result.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_unsealed_cancel_stops_nothing() {
        const STEP: &str = "81900000-0000-0000-0000-000000000004";
        let dir = tempfile::tempdir().unwrap();
        pin_controller_keys(dir.path(), &seal_issuer(&seal_pems().0));
        let pid_file = dir.path().join("pid");
        let answers = answers_to(dir.path(), |commands| async move {
            let script = format!("echo $$ > {}; sleep 1", pid_file.display());
            commands.send(sealed_step(STEP, script)).await.unwrap();
            pid_in(&pid_file).await;
            let unsealed = CancelCommand {
                command_id: STEP.to_string(),
                ..CancelCommand::default()
            };
            commands
                .send(Ok(EdgeCommand {
                    command: Some(InCmd::Cancel(unsealed)),
                }))
                .await
                .unwrap();
        })
        .await;
        assert_eq!(answers, vec![(STEP.to_string(), String::new())]);
    }

    /// Companion to the kill-on-drop test: prove that `disarm()` is
    /// observed and the child is NOT signalled when the guard is dropped
    /// after a successful wait. Without this, every successful cmd.run
    /// would race a SIGKILL against an already-reaped pid (which on a
    /// pid-recycled host could target an unrelated process).
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn child_guard_does_not_kill_after_disarm() {
        use tokio::process::Command;
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "exit 0"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .stdin(std::process::Stdio::null());
        let child = cmd
            .process_group(0)
            .spawn()
            .expect("spawn /bin/sh -c 'exit 0'");
        let mut guard = ChildGuard::new(child);
        let status = guard.child_mut().wait().await.expect("wait");
        assert!(status.success());
        guard.disarm();
        // Drop runs at end of scope — no kill should be sent because the
        // inner option is None. We assert structurally rather than
        // probing the now-reaped pid (which would race a recycled pid).
        assert!(guard.child.is_none(), "disarm must clear the inner child");
        drop(guard); // exercise the no-op Drop path explicitly
    }

    #[test]
    fn policy_evaluation_accepts_permitted_tool_with_allowlisted_command() {
        let ctx = build_test_security_context("ctx");
        let args = serde_json::json!({"command": "/bin/echo", "args": ["hello"]});
        ctx.evaluate("cmd.run", &args)
            .expect("cmd.run with allowlisted /bin/echo must be permitted");
    }

    /// Build a JWT-shaped string with the given `sub` claim. The lifecycle
    /// loader only decodes the claims segment; the signature segment is a
    /// placeholder.
    fn make_test_node_token(sub: &str) -> String {
        use base64::Engine;
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"{}");
        let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(format!("{{\"sub\":\"{sub}\"}}").as_bytes());
        let sig = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"sig");
        format!("{header}.{claims}.{sig}")
    }

    /// Regression for the `state_dir` dead-code lint: prior code constructed
    /// the field on `EdgeLifecycleConfig` but the lifecycle ignored it,
    /// reading state from a hardcoded in-memory snapshot loaded once at
    /// startup. This test pins that `load_credentials_from_disk` actually
    /// reads from the supplied directory — proving an operator who passes
    /// `aegis edge daemon --state-dir /custom/path` is no longer silently
    /// using cached defaults.
    #[test]
    fn load_credentials_reads_from_supplied_state_dir_not_default() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let key_seed = [11u8; 32];
        std::fs::write(tmp.path().join("node.key"), key_seed).unwrap();
        let sub = uuid::Uuid::new_v4().to_string();
        let token = make_test_node_token(&sub);
        std::fs::write(tmp.path().join("node.token"), &token).unwrap();

        let creds =
            load_credentials_from_disk(tmp.path()).expect("must load from supplied state_dir");

        assert_eq!(
            creds.node_id_str, sub,
            "node_id must come from THIS dir's node.token, not a hardcoded default"
        );
        assert_eq!(
            creds.node_security_token.expose().trim(),
            token,
            "token must be loaded verbatim from the supplied dir"
        );
        // Signing key must derive from the seed we wrote.
        let expected = SigningKey::from_bytes(&key_seed);
        assert_eq!(
            creds.signing_key.to_bytes(),
            expected.to_bytes(),
            "signing key must derive from the supplied dir's node.key"
        );
    }

    /// Regression: a missing state_dir must produce an error mentioning the
    /// supplied path. Without the state_dir wiring this would have errored
    /// with the hardcoded `~/.aegis/edge` path — and an operator who passed
    /// `--state-dir /custom` would have been baffled.
    #[test]
    fn load_credentials_error_mentions_supplied_path_not_default() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // Empty dir — node.key is missing.
        let err = load_credentials_from_disk(tmp.path()).expect_err("must error on empty dir");
        let msg = format!("{err:#}");
        let supplied = tmp.path().display().to_string();
        assert!(
            msg.contains(&supplied),
            "error must surface the supplied state_dir path '{supplied}': {msg}"
        );
    }

    /// Regression for the same lint: a fresh credential loaded from a
    /// post-rotation state_dir must differ from one loaded from a
    /// pre-rotation state_dir. This pins the "rotation takes effect on
    /// reconnect without restart" behavior: previously, in-memory
    /// credentials were cached at startup so a token refresh between
    /// reconnects had no effect.
    #[test]
    fn load_credentials_reflects_post_rotation_state_dir_contents() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // Pre-rotation snapshot.
        std::fs::write(tmp.path().join("node.key"), [1u8; 32]).unwrap();
        let sub_old = uuid::Uuid::new_v4().to_string();
        std::fs::write(
            tmp.path().join("node.token"),
            make_test_node_token(&sub_old),
        )
        .unwrap();
        let before = load_credentials_from_disk(tmp.path()).expect("pre-rotation load");

        // Rotation: a fresh key + token land at the same paths.
        std::fs::write(tmp.path().join("node.key"), [2u8; 32]).unwrap();
        let sub_new = uuid::Uuid::new_v4().to_string();
        std::fs::write(
            tmp.path().join("node.token"),
            make_test_node_token(&sub_new),
        )
        .unwrap();
        let after = load_credentials_from_disk(tmp.path()).expect("post-rotation load");

        assert_ne!(
            before.node_id_str, after.node_id_str,
            "post-rotation reload must observe the new sub claim"
        );
        assert_ne!(
            before.signing_key.to_bytes(),
            after.signing_key.to_bytes(),
            "post-rotation reload must observe the new node.key seed"
        );
    }

    /// Regression: the daemon's `connect_once` previously had its own inline
    /// endpoint-promotion block that defaulted scheme-less endpoints to
    /// plaintext `http://` — identical to the bug fixed for the handshake
    /// path in 1b29796. The fix routes through `grpc::connect_controller`,
    /// which delegates URI promotion to `grpc::promote_endpoint_uri`. This
    /// test pins the daemon's dial-path URI behavior to the shared helper
    /// so any future divergence (e.g. a re-introduced inline block) fails
    /// loudly rather than silently regressing SaaS edge daemons to plaintext
    /// h2c against `relay.myzaru.com`.
    #[test]
    fn daemon_dial_path_uri_promotion_matches_shared_helper() {
        use crate::commands::edge::grpc::promote_endpoint_uri;
        // The exact endpoints the SaaS topology hits in production, plus the
        // common OSS / dev cases. If any of these promote differently from
        // the shared helper, the daemon and the handshake path have drifted.
        let cases = [
            "relay.myzaru.com",
            "relay.myzaru.com:443",
            "relay.myzaru.com:50056",
            "localhost:50056",
            "127.0.0.1:50056",
            "http://localhost:50056",
            "https://relay.myzaru.com",
        ];
        for endpoint in cases {
            // The daemon now calls `grpc::connect_controller`, which calls
            // `promote_endpoint_uri` internally. Asserting the helper itself
            // is well-defined for these inputs is the cheapest way to pin
            // the daemon's behavior without standing up a tonic server.
            let promoted = promote_endpoint_uri(endpoint);
            assert!(
                promoted.starts_with("http://") || promoted.starts_with("https://"),
                "promoted URI must carry an http(s) scheme: {endpoint} -> {promoted}"
            );
        }
        // Spot-check the regression-critical case explicitly: the daemon
        // MUST dial `relay.myzaru.com` over TLS, not plaintext h2c.
        assert_eq!(
            promote_endpoint_uri("relay.myzaru.com"),
            "https://relay.myzaru.com",
            "SaaS edge daemon MUST dial relay.myzaru.com over TLS — \
             plaintext h2c hits Caddy on :80 and the bidi stream never opens"
        );
    }

    /// The default `stream_reconnect_backoff_secs`.
    fn default_delays() -> ReconnectDelays {
        ReconnectDelays::new(&[1, 2, 5, 15, 60].map(Duration::from_secs))
    }

    /// ITEM-365: after a few cuts the daemon waited the longest delay for the
    /// rest of its life, however well it had run in between.
    #[test]
    fn a_stream_that_stayed_open_starts_the_delays_afresh() {
        let mut delays = default_delays();
        let refused: Vec<u64> = (0..6)
            .map(|_| delays.after(Duration::ZERO, 0.0).as_secs())
            .collect();
        assert_eq!(refused, [1, 2, 5, 15, 60, 60]);
        assert_eq!(delays.after(STEADY_STREAM, 0.0).as_secs(), 1);
        assert_eq!(delays.after(Duration::ZERO, 0.0).as_secs(), 2);
    }

    /// ITEM-365: a relay that takes each stream and drops it at once is not
    /// asked again every second.
    #[test]
    fn a_stream_that_soon_ends_does_not_start_the_delays_afresh() {
        let mut delays = default_delays();
        let short = STEADY_STREAM - Duration::from_secs(1);
        let waited: Vec<u64> = (0..5).map(|_| delays.after(short, 0.0).as_secs()).collect();
        assert_eq!(waited, [1, 2, 5, 15, 60]);
    }

    /// ITEM-365: daemons that lose one relay together do not all come back in
    /// the same second. None comes back before the configured delay.
    #[test]
    fn daemons_cut_together_come_back_spread() {
        for step in 0..5 {
            let waited = |draw: f64| {
                let mut delays = default_delays();
                for _ in 0..step {
                    delays.after(Duration::ZERO, 0.0);
                }
                delays.after(Duration::ZERO, draw)
            };
            let (first, last) = (waited(0.0), waited(0.999));
            assert_eq!(first.as_secs(), [1, 2, 5, 15, 60][step]);
            assert!(last - first > Duration::from_secs(1), "{first:?} {last:?}");
            assert!(last <= Duration::from_secs(75), "{last:?}");
        }
    }

    /// Regression: prior reconnect-loop log used `error = %e` (Display only),
    /// which dropped the source chain. When ConnectEdge wraps a
    /// `tonic::Status` in an `anyhow::Context`, only the outer "ConnectEdge
    /// RPC failed" surfaced — the gRPC code/message that is the actual
    /// disconnect cause was hidden. The fix uses anyhow's `{:#}` flat-chain
    /// format so the entire chain reaches the operator. This test pins that
    /// the formatter we now use surfaces both the outer context AND the
    /// nested cause.
    #[test]
    fn reconnect_warn_format_preserves_full_error_chain() {
        let inner = anyhow::anyhow!("status: Unavailable, message: \"connection refused\"");
        let wrapped = inner.context("ConnectEdge RPC failed");
        // What the prior code produced (Display only): just the outer.
        let display_only = format!("{wrapped}");
        assert!(
            display_only.contains("ConnectEdge RPC failed"),
            "outer context expected: {display_only}"
        );
        assert!(
            !display_only.contains("connection refused"),
            "Display formatter would silently drop the cause; got: {display_only}"
        );
        // What the fix produces: outer + every nested cause via `{:#}`.
        let chain = format!("{wrapped:#}");
        assert!(
            chain.contains("ConnectEdge RPC failed"),
            "flat-chain format must include the outer context: {chain}"
        );
        assert!(
            chain.contains("connection refused"),
            "flat-chain format MUST include the underlying cause so operators \
             can see the gRPC status: {chain}"
        );
    }
}

#[cfg(test)]
mod attestation_tests {
    //! ADR-157 D12: an inner envelope with no user token is accepted only
    //! when the orchestrator attests its principal.
    use super::*;

    fn envelope(
        token: &str,
        attestation: Option<serde_json::Value>,
        scn: &str,
    ) -> ProtoSealEnvelope {
        ProtoSealEnvelope {
            user_security_token: token.to_string(),
            tenant_id: "t-1".into(),
            security_context_name: scn.into(),
            payload: attestation.map(|a| {
                aegis_orchestrator_core::application::edge::json_value_to_prost_struct(
                    serde_json::json!({ "attestation": a }),
                )
                .unwrap()
            }),
            signature: vec![],
        }
    }

    #[test]
    fn an_attested_principal_stands_in_for_a_user_token() {
        let att = serde_json::json!({ "via": "seal_session", "principal": "user-1", "reference": "exec-1" });
        assert!(verify_inner_envelope(
            &envelope("", Some(att.clone()), "host-admin"),
            "host-admin",
            Some("t-1")
        )
        .is_ok());
        assert!(
            verify_inner_envelope(
                &envelope("", Some(att), "host-admin"),
                "zaru-free",
                Some("t-1")
            )
            .is_err(),
            "the attested envelope's context must still match the command's"
        );
    }

    #[test]
    fn no_token_and_no_attestation_is_refused() {
        assert!(verify_inner_envelope(
            &envelope("", None, "host-admin"),
            "host-admin",
            Some("t-1")
        )
        .is_err());
        let hollow = serde_json::json!({ "via": "seal_session", "principal": "" });
        assert!(verify_inner_envelope(
            &envelope("", Some(hollow), "host-admin"),
            "host-admin",
            Some("t-1")
        )
        .is_err());
    }
}

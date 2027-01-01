// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `aegis edge daemon` — long-running ConnectEdge lifecycle.
//!
//! Reads local edge state previously written by `aegis edge enroll`:
//!
//! ```text
//! ~/.aegis/edge/
//!   node.key             32-byte Ed25519 secret (mode 0600)
//!   node.token           NodeSecurityToken (RS256 JWT)
//!   aegis-config.yaml    NodeConfig manifest (controller endpoint + edge block)
//! ```
//!
//! Resolves `controller.endpoint` from the YAML config (preferred) and falls
//! back to the `cep` claim of the persisted enrollment JWT. Builds an
//! [`EdgeLifecycleConfig`] and invokes
//! [`crate::daemon::edge_lifecycle::run_edge_daemon`], which owns the bidi
//! `ConnectEdge` stream, heartbeats, reconnect backoff, and inbound command
//! dispatch (see ADR-117).

use anyhow::{Context, Result};
use clap::{Args, Subcommand};
use std::path::PathBuf;
use std::time::Duration;
use tokio::signal;
use tracing::{info, warn};

use aegis_orchestrator_core::domain::edge::{
    security_contexts_label, EDGE_RUNNER_TOOL, EDGE_SERVICES_TOOL, SECURITY_CONTEXTS_LABEL,
};
use aegis_orchestrator_core::domain::node_config::NodeConfigManifest;
use aegis_orchestrator_core::domain::secrets::SensitiveUrl;
use aegis_orchestrator_core::domain::security_context::SecurityContext;
use aegis_orchestrator_core::infrastructure::aegis_cluster_proto::EdgeCapabilities;
use aegis_orchestrator_core::infrastructure::edge::run_host::engine_refusal;
use aegis_orchestrator_core::infrastructure::runtime::connect_container_runtime;

use super::grpc;
use crate::daemon::edge_lifecycle::{run_edge_daemon, EdgeLifecycleConfig};
use crate::daemon::edge_runner::EdgeRunner;

/// `aegis edge daemon` runs this host's edge daemon; `aegis edge daemon
/// release` installs a daemon release on the hosts a target names.
#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct DaemonArgs {
    #[command(subcommand)]
    pub command: Option<DaemonCommand>,

    /// Override the local edge state directory (default: `~/.aegis/edge`).
    /// `node.key`, `node.token`, and `aegis-config.yaml` are read from here.
    #[arg(long)]
    pub state_dir: Option<PathBuf>,

    /// Override the path to `aegis-config.yaml`. Defaults to
    /// `<state_dir>/aegis-config.yaml`.
    #[arg(long)]
    pub config: Option<PathBuf>,

    /// Run a single connect attempt and exit. Diagnostic only — the bidi
    /// stream is established, Hello is sent, and the daemon returns when the
    /// stream closes (or fails to connect). Skips the reconnect loop.
    #[arg(long)]
    pub once: bool,
}

#[derive(Debug, Subcommand)]
pub enum DaemonCommand {
    /// Install an edge daemon release (an https URL and its SHA-256) on the
    /// hosts a target names, one at a time; waits for your answer in Zaru,
    /// under Approvals. Names its workspace with --workspace.
    Release(super::daemon_release::ReleaseArgs),
}

pub async fn run(args: DaemonArgs) -> Result<()> {
    let state_dir = args.state_dir.unwrap_or_else(grpc::default_state_dir);
    let config_path = args
        .config
        .unwrap_or_else(|| state_dir.join("aegis-config.yaml"));

    // 0. Materialize the state directory before any other I/O. The systemd
    //    unit declares `ReadWritePaths=-%h/.aegis/edge` (note the `-`), which
    //    silently skips the namespace bind-mount when the path is missing
    //    rather than failing the unit with `status=226/NAMESPACE`. To make
    //    that behavior self-healing, the daemon must (re)create the dir as
    //    its first action so the *next* start finds the path and binds it.
    //    If the user has not yet run `aegis edge enroll` we still create the
    //    dir, then fall through to the load_or_default / fast-fail path
    //    below which surfaces a clear "missing config / node.key" error.
    std::fs::create_dir_all(&state_dir)
        .with_context(|| format!("create edge state dir {}", state_dir.display()))?;

    info!(
        state_dir = %state_dir.display(),
        config = %config_path.display(),
        "edge daemon: loading local state"
    );

    // 1. Load merged NodeConfigManifest. The yaml is the source of truth for
    //    `controller.endpoint`, `cluster.edge.*`, and `security_contexts`.
    //    We pass the explicit path so a missing file is a hard error rather
    //    than silently falling back to a default manifest.
    //    A security context it cannot read is closed and the daemon runs on.
    let (config, closed_contexts) = NodeConfigManifest::load_for_edge(&config_path)
        .with_context(|| format!("load node config from {}", config_path.display()))?;
    for closed in &closed_contexts {
        tracing::error!(
            security_context = %closed.name,
            reason = %closed.reason,
            "edge daemon: this security context cannot be read and is closed; every call under it is refused until aegis-config.yaml is corrected and the daemon restarted"
        );
    }
    config.validate().context("node config validation failed")?;

    // 2. Resolve controller endpoint from config first; fall back to the `cep`
    //    claim of `enrollment.jwt` if the config does not pin one.
    let controller_endpoint = config
        .spec
        .cluster
        .as_ref()
        .and_then(|c| c.controller.as_ref())
        .map(|c| c.endpoint.expose().to_string())
        .filter(|ep| !ep.is_empty() && !ep.contains("{{"))
        .map(Ok)
        .unwrap_or_else(|| grpc::load_controller_endpoint(&state_dir))
        .context("resolve controller endpoint")?;

    // 3. Validate that the daemon's persisted signing key + NodeSecurityToken
    //    are present and well-formed. The lifecycle re-reads these from
    //    `state_dir` on every reconnect (so rotation takes effect without
    //    restart), but we still want a fast-fail at startup if state is
    //    missing or corrupt — otherwise the operator would only learn about
    //    it from reconnect-loop log spam.
    let _signing_key = grpc::load_signing_key(&state_dir)?;
    let node_security_token = grpc::load_node_security_token(&state_dir)?;
    let node_id_str = grpc::node_id_from_token(&node_security_token)?;
    uuid::Uuid::parse_str(&node_id_str)
        .with_context(|| format!("NodeSecurityToken sub claim is not a UUID: {node_id_str}"))?;

    // 4. Resolve EdgeConfig knobs (heartbeat, reconnect backoff, capabilities).
    let cluster = config.spec.cluster.as_ref().ok_or_else(|| {
        anyhow::anyhow!(
            "aegis-config.yaml missing spec.cluster — run `aegis edge enroll` to bootstrap"
        )
    })?;
    let edge_cfg = cluster.edge.clone().unwrap_or_default();

    let heartbeat_interval = validate_heartbeat_interval(cluster.heartbeat_interval_secs)?;
    let reconnect_backoff: Vec<Duration> =
        validate_reconnect_backoff(&edge_cfg.stream_reconnect_backoff_secs)?;

    // 5. Capabilities snapshot. The os/arch/local_tools/mount_points block
    //    is populated at bootstrap time by host detection (see
    //    `commands::edge::host_detection`); we surface those persisted
    //    values verbatim on the wire here.
    let engine = if edge_cfg.runner {
        let sockets = engine_sockets(
            config.spec.runtime.container_socket_path.as_deref(),
            std::env::var("XDG_RUNTIME_DIR").ok().as_deref(),
        );
        match working_engine(sockets).await {
            Ok(socket) => {
                info!(%socket, "edge daemon: this host runs containers");
                Some(socket)
            }
            Err(refused) => {
                warn!(
                    asked = ?refused,
                    "edge daemon: `cluster.edge.runner` is set, but no rootless container engine \
                     answers on its socket, so this host is not declared a runner; for Podman, as \
                     this daemon's user: systemctl --user enable --now podman.socket"
                );
                None
            }
        }
    } else {
        None
    };
    let held = config.spec.security_contexts.iter().flatten();
    let custom_labels = declared_labels(
        &edge_cfg.capabilities.custom_labels,
        held.map(|context| context.name.as_str()),
        &closed_contexts,
    );
    let capabilities = EdgeCapabilities {
        os: edge_cfg.capabilities.os.clone(),
        arch: edge_cfg.capabilities.arch.clone(),
        local_tools: declare_runner(
            declared_tools(&edge_cfg.capabilities),
            edge_cfg.runner,
            engine.as_deref(),
        ),
        mount_points: edge_cfg.capabilities.mount_points.clone(),
        custom_labels,
        ..Default::default()
    };

    // 6. The contexts `run_edge_daemon` evaluates against, built as the
    //    worker's daemon builds them, so an edge holds a call to the same
    //    limits.
    let security_contexts: Vec<SecurityContext> = config
        .spec
        .security_contexts
        .iter()
        .flatten()
        .map(|definition| definition.to_security_context())
        .collect();

    if security_contexts.is_empty() && closed_contexts.is_empty() {
        warn!(
            "edge daemon: aegis-config.yaml declares no security_contexts — \
             every InvokeTool will be rejected with `security_context_not_found`"
        );
    }

    // A host whose runs cannot be started still takes tool calls. It then
    // refuses each run with a sentence.
    let runner = match &engine {
        Some(socket) => EdgeRunner::start(socket, &state_dir, &controller_endpoint, &node_id_str)
            .await
            .inspect_err(|e| {
                warn!(
                    error = %format!("{e:#}"),
                    "edge daemon: this host cannot run containers"
                )
            })
            .ok(),
        None => None,
    };
    let lifecycle_cfg = EdgeLifecycleConfig {
        controller_endpoint: controller_endpoint.clone(),
        state_dir: state_dir.clone(),
        heartbeat_interval,
        reconnect_backoff,
        capabilities,
        security_contexts,
        closed_contexts,
        ssh_hub: edge_cfg.capabilities.ssh_hub,
        runner,
    };

    info!(
        node_id = %node_id_str,
        controller = %SensitiveUrl::new(controller_endpoint.as_str()),
        once = args.once,
        "edge daemon: starting ConnectEdge lifecycle"
    );

    if args.once {
        // Diagnostic single-shot: spawn run_edge_daemon and trip a short
        // shutdown deadline so the reconnect loop never fires more than once.
        // run_edge_daemon's connect_once() returns on stream close; we cancel
        // the task before it would reconnect.
        let task = tokio::spawn(run_edge_daemon(lifecycle_cfg));
        tokio::select! {
            res = task => match res {
                Ok(Ok(())) => {
                    info!("edge daemon: --once run completed");
                    Ok(())
                }
                Ok(Err(e)) => Err(e),
                Err(e) => Err(anyhow::anyhow!("edge daemon task panicked: {e}")),
            },
            _ = shutdown_signal() => {
                info!("edge daemon: received shutdown signal during --once run");
                Ok(())
            }
        }
    } else {
        // ADR-157 D1: the daemon keeps its own node security token fresh. The
        // token lasts an hour; a refresh every 20 minutes keeps two in hand,
        // and a failed one is retried each minute. The reconnect loop reads
        // the token from disk, so a refresh takes effect on the next connect.
        let renew_dir = state_dir.clone();
        let (renewed, first_renewal) = tokio::sync::oneshot::channel::<()>();
        let renewal = tokio::spawn(async move {
            let mut renewed = Some(renewed);
            loop {
                let wait = match super::token::refresh_in(&renew_dir).await {
                    Ok(exp) => {
                        info!(expires_at = %exp, "edge daemon: node security token renewed");
                        TOKEN_RENEW_EVERY
                    }
                    Err(e) => {
                        warn!(error = %e, "edge daemon: node security token renewal failed; retrying");
                        TOKEN_RENEW_RETRY
                    }
                };
                if let Some(renewed) = renewed.take() {
                    let _ = renewed.send(());
                }
                tokio::time::sleep(wait).await;
            }
        });
        // zaru ITEM-1864: an edge takes the controller's keys at a renewal. One
        // that never had any connects after the first renewal, or after the
        // wait when that does not answer.
        let unpinned = matches!(super::pinned_keys::held(&state_dir), Ok(None));
        let connected = async move {
            if unpinned {
                let _ = tokio::time::timeout(FIRST_RENEWAL_WAIT, first_renewal).await;
            }
            run_edge_daemon(lifecycle_cfg).await
        };
        let res = tokio::select! {
            res = connected => {
                // run_edge_daemon's outer loop is unconditional — it only
                // returns if it fails before entering the loop. Surface the
                // error to the operator.
                res
            }
            _ = shutdown_signal() => {
                info!("edge daemon: received shutdown signal — exiting");
                Ok(())
            }
        };
        renewal.abort();
        res
    }
}

/// How often a long-running daemon renews its node security token, and how
/// soon it retries a failed renewal (ADR-157 D1).
const TOKEN_RENEW_EVERY: std::time::Duration = std::time::Duration::from_secs(20 * 60);
const TOKEN_RENEW_RETRY: std::time::Duration = std::time::Duration::from_secs(60);
/// How long an edge without the controller's keys waits for its first renewal
/// before it connects.
const FIRST_RENEWAL_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Lower bound (inclusive) for `spec.cluster.heartbeat_interval_secs`.
const MIN_HEARTBEAT_INTERVAL_SECS: u64 = 1;
/// Upper bound (inclusive) for `spec.cluster.heartbeat_interval_secs`. Guards
/// against an `u64::MAX` YAML value timing-overflowing the heartbeat ticker.
const MAX_HEARTBEAT_INTERVAL_SECS: u64 = 3600;
/// Inclusive range for each `spec.cluster.edge.stream_reconnect_backoff_secs[i]`.
const RECONNECT_BACKOFF_MIN_SECS: u64 = 1;
const RECONNECT_BACKOFF_MAX_SECS: u64 = 3600;

/// The label that names the security contexts an edge has closed.
const CLOSED_CONTEXTS_LABEL: &str = "closed-security-contexts";

/// Each closed context with its reason, or `None` when all were read.
fn closed_contexts_label(
    closed: &[aegis_orchestrator_core::domain::node_config::ClosedContext],
) -> Option<String> {
    (!closed.is_empty()).then(|| {
        closed
            .iter()
            .map(|context| format!("{}: {}", context.name, context.reason))
            .collect::<Vec<_>>()
            .join("; ")
    })
}

/// The labels a daemon declares: its `configured` ones, the names of the
/// security contexts it `held`, which the orchestrator reads before a person
/// is asked about a call that runs under one, and the `closed` ones. The
/// machine's owner sees them in Zaru.
fn declared_labels<'a>(
    configured: &std::collections::HashMap<String, String>,
    held: impl IntoIterator<Item = &'a str>,
    closed: &[aegis_orchestrator_core::domain::node_config::ClosedContext],
) -> std::collections::HashMap<String, String> {
    let mut labels = configured.clone();
    labels.insert(
        SECURITY_CONTEXTS_LABEL.to_string(),
        security_contexts_label(held),
    );
    if let Some(closed) = closed_contexts_label(closed) {
        labels.insert(CLOSED_CONTEXTS_LABEL.to_string(), closed);
    }
    labels
}

/// The local tools a daemon advertises: its configured ones, and `ssh-hub`
/// when its configuration declares it a hub (ADR-157 D10).
fn advertised_tools(
    caps: &aegis_orchestrator_core::domain::node_config::EdgeCapabilitiesConfig,
) -> Vec<String> {
    let mut tools = caps.local_tools.clone();
    tools.retain(|t| t != crate::daemon::edge_hub::SSH_HUB);
    if caps.ssh_hub {
        tools.push(crate::daemon::edge_hub::SSH_HUB.to_string());
    }
    tools
}

/// The tools a daemon declares when it connects: [`advertised_tools`], and
/// what this build supports, which the orchestrator reads before it sends a
/// step that needs it (zaru ITEM-818).
fn declared_tools(
    caps: &aegis_orchestrator_core::domain::node_config::EdgeCapabilitiesConfig,
) -> Vec<String> {
    use aegis_orchestrator_core::domain::edge::EdgeSupport;
    let supported = EdgeSupport::ALL.map(EdgeSupport::declared_as);
    let mut tools = advertised_tools(caps);
    tools.retain(|tool| !supported.contains(&tool.as_str()));
    tools.extend(supported.map(String::from));
    tools
}

/// `tools` with `runner`, and `runner.services` beside it, only when this
/// host's own configuration turns the role on and a container `engine` works
/// (ADR-117, Updates of 2026-12-23 and of 2026-12-30 on services).
fn declare_runner(mut tools: Vec<String>, runner: bool, engine: Option<&str>) -> Vec<String> {
    let role = [EDGE_RUNNER_TOOL, EDGE_SERVICES_TOOL];
    tools.retain(|tool| !role.contains(&tool.as_str()));
    if runner && engine.is_some() {
        tools.extend(role.map(String::from));
    }
    tools
}

/// Where this host's container engine may be asked: at the `configured`
/// socket alone, else at the user's own Podman, then their own Docker. The
/// system's engines run as root and are not asked.
fn engine_sockets(configured: Option<&str>, runtime_dir: Option<&str>) -> Vec<String> {
    if let Some(socket) = configured {
        return vec![socket.to_string()];
    }
    let Some(dir) = runtime_dir else {
        return Vec::new();
    };
    ["podman/podman.sock", "docker.sock"]
        .map(|socket| format!("{dir}/{socket}"))
        .to_vec()
}

/// The first of `sockets` an engine answers on that a run's containers may be
/// given to: a rootless one, and no Docker that is too old. Where there is
/// none, each socket with what keeps its engine from it.
async fn working_engine(sockets: Vec<String>) -> Result<String, Vec<String>> {
    let mut refused = Vec::new();
    for socket in sockets {
        let Some(why) = not_used(&socket).await else {
            return Ok(socket);
        };
        info!(%socket, %why, "edge daemon: this container engine is not used");
        refused.push(format!("{socket}: {why}"));
    }
    Err(refused)
}

/// Why the engine at `socket` is given no run's containers, or `None` when it
/// is.
async fn not_used(socket: &str) -> Option<String> {
    let path = socket.strip_prefix("unix://").unwrap_or(socket);
    if !std::path::Path::new(path).exists() {
        return Some("there is no socket".to_string());
    }
    let docker = match connect_container_runtime(Some(socket)) {
        Ok(docker) => docker,
        Err(e) => return Some(e.to_string()),
    };
    tokio::time::timeout(ENGINE_PROBE, engine_refusal(&docker))
        .await
        .unwrap_or_else(|_| Some("the engine does not answer".to_string()))
}

/// The rootless engine this host's daemon will find: at the `configured`
/// socket, else among the user's own. Where there is none, each socket asked
/// with the reason; nothing was asked where there is no runtime directory.
pub(super) async fn rootless_engine(configured: Option<&str>) -> Result<String, Vec<String>> {
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR").ok();
    working_engine(engine_sockets(configured, runtime_dir.as_deref())).await
}

/// How long an engine has to say what it is.
const ENGINE_PROBE: Duration = Duration::from_secs(20);

/// Validate the configured heartbeat interval and convert to a `Duration`.
/// Errors with a typed "exceeds maximum" message when over `MAX_HEARTBEAT_INTERVAL_SECS`;
/// silently clamps zero up to `MIN_HEARTBEAT_INTERVAL_SECS`.
fn validate_heartbeat_interval(raw: u64) -> Result<Duration> {
    if raw > MAX_HEARTBEAT_INTERVAL_SECS {
        return Err(anyhow::anyhow!(
            "aegis-config.yaml spec.cluster.heartbeat_interval_secs ({raw}) exceeds maximum allowed value ({MAX_HEARTBEAT_INTERVAL_SECS})"
        ));
    }
    Ok(Duration::from_secs(raw.max(MIN_HEARTBEAT_INTERVAL_SECS)))
}

/// Validate each entry of `stream_reconnect_backoff_secs` is in 1..=3600 and
/// convert to `Duration`. An empty input falls back to a single 60s backoff.
fn validate_reconnect_backoff(raw: &[u64]) -> Result<Vec<Duration>> {
    if raw.is_empty() {
        return Ok(vec![Duration::from_secs(60)]);
    }
    raw.iter()
        .enumerate()
        .map(|(idx, s)| {
            if !(RECONNECT_BACKOFF_MIN_SECS..=RECONNECT_BACKOFF_MAX_SECS).contains(s) {
                return Err(anyhow::anyhow!(
                    "invalid spec.cluster.edge.stream_reconnect_backoff_secs[{idx}]={s}; expected {RECONNECT_BACKOFF_MIN_SECS}..={RECONNECT_BACKOFF_MAX_SECS} seconds"
                ));
            }
            Ok(Duration::from_secs(*s))
        })
        .collect()
}

/// Wait for SIGINT or (on Unix) SIGTERM. Mirrors `daemon::server::shutdown_signal`.
async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(e) = signal::ctrl_c().await {
            warn!("Ctrl+C handler error: {}", e);
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match signal::unix::signal(signal::unix::SignalKind::terminate()) {
            Ok(mut sigterm) => {
                sigterm.recv().await;
            }
            Err(e) => {
                warn!("SIGTERM handler error: {}", e);
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {
            info!("edge daemon: received Ctrl+C");
        }
        _ = terminate => {
            info!("edge daemon: received SIGTERM");
        }
    }
}

#[cfg(test)]
mod tests {
    //! Regression coverage for SEV-2-A: the lifecycle was unreachable from the
    //! CLI because no caller ever constructed `EdgeLifecycleConfig`. These
    //! tests pin the wiring contract: the daemon command must (a) accept the
    //! `--state-dir` / `--config` / `--once` flags through clap, and (b)
    //! refuse to run when the local edge state is absent so we get a clear
    //! "run `aegis edge enroll` first" error rather than a silent no-op.
    use super::*;
    use clap::{Args as ClapArgs, FromArgMatches};

    #[test]
    fn daemon_args_parse_state_dir_config_and_once() {
        let cmd = clap::Command::new("test");
        let cmd = DaemonArgs::augment_args(cmd);
        let m = cmd
            .try_get_matches_from(vec![
                "test",
                "--state-dir",
                "/tmp/edge",
                "--config",
                "/tmp/edge/aegis-config.yaml",
                "--once",
            ])
            .expect("flags parse");
        let parsed = DaemonArgs::from_arg_matches(&m).expect("from_arg_matches");
        assert_eq!(
            parsed.state_dir.as_deref(),
            Some(std::path::Path::new("/tmp/edge"))
        );
        assert_eq!(
            parsed.config.as_deref(),
            Some(std::path::Path::new("/tmp/edge/aegis-config.yaml"))
        );
        assert!(parsed.once);
    }

    #[test]
    fn a_closed_context_is_named_with_its_reason_in_the_label() {
        use aegis_orchestrator_core::domain::node_config::ClosedContext;
        assert_eq!(closed_contexts_label(&[]), None);
        let closed = |name: &str, reason: &str| ClosedContext {
            name: name.to_string(),
            reason: reason.to_string(),
        };
        assert_eq!(
            closed_contexts_label(&[closed("a", "one"), closed("b", "two")]).as_deref(),
            Some("a: one; b: two")
        );
    }

    /// The contexts a daemon names are those it evaluates calls against,
    /// whatever its configured labels say; a closed one is not among them.
    #[test]
    fn a_daemon_names_the_contexts_it_holds_in_a_label() {
        use aegis_orchestrator_core::domain::node_config::ClosedContext;
        let configured = std::collections::HashMap::from([
            ("region".to_string(), "home".to_string()),
            (SECURITY_CONTEXTS_LABEL.to_string(), "mine".to_string()),
        ]);
        let closed = [ClosedContext {
            name: "broken".to_string(),
            reason: "unread".to_string(),
        }];
        let labels = declared_labels(&configured, ["host-admin"], &closed);
        assert_eq!(labels["region"], "home");
        assert_eq!(
            labels[SECURITY_CONTEXTS_LABEL],
            security_contexts_label(["host-admin"])
        );
        assert_eq!(labels[CLOSED_CONTEXTS_LABEL], "broken: unread");
        let none = declared_labels(&configured, [], &[]);
        assert_eq!(none[SECURITY_CONTEXTS_LABEL], security_contexts_label([]));
    }

    #[test]
    fn a_hub_advertises_ssh_hub_and_no_other_daemon_can_claim_it() {
        let caps: aegis_orchestrator_core::domain::node_config::EdgeCapabilitiesConfig =
            serde_yaml::from_str("local_tools: [shell, ssh-hub]\nssh_hub: false\n").unwrap();
        assert_eq!(advertised_tools(&caps), vec!["shell".to_string()]);
        let hub: aegis_orchestrator_core::domain::node_config::EdgeCapabilitiesConfig =
            serde_yaml::from_str("local_tools: [shell]\nssh_hub: true\n").unwrap();
        assert_eq!(
            advertised_tools(&hub),
            vec!["shell".to_string(), "ssh-hub".to_string()]
        );
    }

    /// zaru ITEM-818: what the orchestrator checks before it sends a step
    /// comes from this build, once each, whatever the configuration lists.
    #[test]
    fn a_daemon_declares_the_steps_its_build_supports() {
        let caps: aegis_orchestrator_core::domain::node_config::EdgeCapabilitiesConfig =
            serde_yaml::from_str("local_tools: [shell, cmd.run/env]\nssh_hub: false\n").unwrap();
        assert_eq!(
            declared_tools(&caps),
            [
                "shell",
                "cmd.run/env",
                "host.checkout/parts",
                "ssh.host.run"
            ]
            .map(String::from)
        );
    }

    /// ADR-117, Update of 2026-12-23, item 1: `cluster.edge.runner` and a
    /// working engine, both, make a runner; a tool list alone never does.
    #[test]
    fn a_runner_is_declared_only_by_its_setting_and_a_working_engine() {
        let listed = || {
            ["shell", "runner", "runner.services"]
                .map(String::from)
                .to_vec()
        };
        let shell = vec!["shell".to_string()];
        assert_eq!(declare_runner(listed(), false, Some("podman")), shell);
        assert_eq!(declare_runner(listed(), true, None), shell);
        assert_eq!(
            declare_runner(shell.clone(), true, Some("docker")),
            listed()
        );
    }

    /// The runs' containers are driven through the engine's socket, so an
    /// engine without one makes no runner: with rootless Podman `podman info`
    /// succeeds while `podman.socket` is off. One that runs as root on the
    /// host makes none either, nor does Docker older than 28.
    #[tokio::test]
    async fn a_working_engine_is_a_rootless_one_whose_socket_answers() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name).to_string_lossy().to_string();
        // A socket left by an engine that is gone.
        drop(tokio::net::UnixListener::bind(at("dead")).unwrap());
        for (name, option, version) in [
            ("root", "name=seccomp", "28.0.0"),
            ("old", "name=rootless", "27.5.1"),
            ("live", "name=rootless", "28.0.0"),
        ] {
            let listener = tokio::net::UnixListener::bind(at(name)).unwrap();
            // One body for each question it is asked.
            let body = format!(r#"{{"SecurityOptions":["{option}"],"Version":"{version}"}}"#);
            let answer = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            tokio::spawn(async move {
                while let Ok((mut conn, _)) = listener.accept().await {
                    let _ = conn.read(&mut [0u8; 1024]).await;
                    let _ = conn.write_all(answer.as_bytes()).await;
                }
            });
        }
        let mut sockets = vec![at("absent"), at("dead"), at("root"), at("old")];
        let refused = working_engine(sockets.clone()).await.unwrap_err();
        assert_eq!(refused.len(), sockets.len(), "{refused:?}");
        for (socket, why) in sockets.iter().zip(&refused) {
            assert!(why.starts_with(&format!("{socket}: ")), "{why}");
        }
        assert!(refused[0].contains("no socket"), "{refused:?}");
        assert!(refused[2].contains("root"), "{refused:?}");
        assert!(refused[3].contains("27.5.1"), "{refused:?}");
        sockets.push(at("live"));
        assert_eq!(working_engine(sockets).await, Ok(at("live")));
    }

    /// The configured socket is the only one asked; with none, the user's own
    /// engines are, and never the system's, which run as root.
    #[test]
    fn the_engine_sockets_asked_are_the_configured_one_or_the_usual_ones() {
        assert_eq!(
            engine_sockets(Some("/run/e.sock"), Some("/run/user/1")),
            ["/run/e.sock"]
        );
        assert_eq!(
            engine_sockets(None, Some("/run/user/1")),
            ["/run/user/1/podman/podman.sock", "/run/user/1/docker.sock"]
        );
        assert!(engine_sockets(None, None).is_empty());
    }

    #[test]
    fn heartbeat_interval_rejects_oversized_value() {
        // Regression: prior code only guarded the lower bound with `.max(1)`.
        // An `u64::MAX` from YAML compiled fine but timing-overflowed
        // downstream. The fix returns a typed "exceeds maximum" error.
        let err = validate_heartbeat_interval(u64::MAX).expect_err("u64::MAX must be rejected");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("exceeds maximum") && msg.contains("3600"),
            "error must mention the bound: {msg}"
        );
        // Boundary: MAX + 1 is rejected, MAX is accepted.
        validate_heartbeat_interval(MAX_HEARTBEAT_INTERVAL_SECS).expect("3600 accepted");
        validate_heartbeat_interval(MAX_HEARTBEAT_INTERVAL_SECS + 1).expect_err("3601 rejected");
        // Zero is silently clamped up to MIN.
        let dur = validate_heartbeat_interval(0).expect("0 clamps to MIN");
        assert_eq!(dur, Duration::from_secs(MIN_HEARTBEAT_INTERVAL_SECS));
    }

    #[test]
    fn reconnect_backoff_rejects_zero_with_index_zero() {
        let err = validate_reconnect_backoff(&[0]).expect_err("zero entry rejected");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("stream_reconnect_backoff_secs[0]=0"),
            "error must surface the zero-indexed bad entry: {msg}"
        );
    }

    #[test]
    fn reconnect_backoff_rejects_oversized_with_index_zero() {
        let err = validate_reconnect_backoff(&[3601]).expect_err("3601 rejected");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("stream_reconnect_backoff_secs[0]=3601"),
            "error must surface the bad entry: {msg}"
        );
    }

    #[test]
    fn reconnect_backoff_reports_correct_index_in_multi_element_list() {
        // Regression: the prior `.iter().map(...).collect()` accepted any u64
        // including 0. The new validator must surface the *index* of the bad
        // entry (idx=1 here) so operators can find it in long YAML lists.
        let err =
            validate_reconnect_backoff(&[1, 4000, 5]).expect_err("idx=1 out of range rejected");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("stream_reconnect_backoff_secs[1]=4000"),
            "error must surface the correct index (1): {msg}"
        );
    }

    #[test]
    fn reconnect_backoff_accepts_valid_list_and_falls_back_when_empty() {
        let v = validate_reconnect_backoff(&[1, 5, 60, 3600]).expect("valid list accepted");
        assert_eq!(v.len(), 4);
        assert_eq!(v[0], Duration::from_secs(1));
        assert_eq!(v[3], Duration::from_secs(3600));
        let fallback = validate_reconnect_backoff(&[]).expect("empty list falls back");
        assert_eq!(fallback, vec![Duration::from_secs(60)]);
    }

    #[tokio::test]
    async fn daemon_run_creates_state_dir_before_loading_config() {
        // Regression for systemd `status=226/NAMESPACE`: the unit declares
        // `ReadWritePaths=-%h/.aegis/edge` so namespace setup tolerates a
        // missing state dir, but the daemon must then create the dir on
        // startup so the *next* start finds the path and binds it. This
        // pins that the very first thing `run()` does (before it tries to
        // load `aegis-config.yaml`, `node.key`, or the NodeSecurityToken)
        // is `fs::create_dir_all(state_dir)`. We point `state_dir` at a
        // path inside a tempdir that does NOT yet exist, run the daemon,
        // and assert the path was materialized even though the run errors
        // out on the missing config below.
        let tmp = tempfile::tempdir().expect("tempdir");
        let nested = tmp.path().join("does-not-exist-yet").join("edge");
        assert!(
            !nested.exists(),
            "precondition: the nested state dir must not exist"
        );
        let args = DaemonArgs {
            command: None,
            state_dir: Some(nested.clone()),
            config: Some(nested.join("aegis-config.yaml")),
            once: true,
        };
        let _ = run(args).await; // must error on missing config below
        assert!(
            nested.is_dir(),
            "daemon::run must create {} as its first action so the \
             systemd `ReadWritePaths=-` bind picks up on the next start",
            nested.display()
        );
    }

    #[tokio::test]
    async fn daemon_run_errors_when_state_dir_missing() {
        // Regression for SEV-2-A: prior to wiring there was simply no command
        // here. With wiring in place, an empty state_dir must produce a clear
        // error mentioning the missing path, not a panic or a silent connect
        // attempt.
        let tmp = tempfile::tempdir().expect("tempdir");
        let args = DaemonArgs {
            command: None,
            state_dir: Some(tmp.path().to_path_buf()),
            config: Some(tmp.path().join("aegis-config.yaml")),
            once: true,
        };
        let err = run(args)
            .await
            .expect_err("must fail with no state on disk");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("aegis-config.yaml")
                || msg.contains("node.key")
                || msg.contains("node.token")
                || msg.contains("controller endpoint")
                || msg.contains("config"),
            "error must mention the missing state component: {msg}"
        );
    }
}

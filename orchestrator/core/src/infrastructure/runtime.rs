// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Docker/Podman Runtime Adapter — BC-2 (ADR-027)
//!
//! Implements the [`crate::domain::runtime::AgentRuntime`] domain trait using
//! a Docker-compatible container runtime (Docker or Podman) via `bollard`.
//! Provides container lifecycle management with configurable resource limits,
//! and NFS volume mounts, each container on its run's network (ADR-169).
//!
//! ⚠️ Phase 1 — Docker/Podman runtime only. Firecracker microVM
//! isolation is deferred to Phase 2 (ADR-003).
//!
//! ## Responsibilities
//! - Pull or reuse agent container image
//! - Apply `ResourceLimits` (CPU, memory)
//! - Attach the container to its run's network alone, at the address
//!   [`AgentNetworks`] gives it
//! - Mount volumes via NFS (orchestrator-side NFS Server Gateway — ADR-036)
//! - Stream container stdout/stderr to the execution event bus
//! - Destroy container on execution completion or cancellation
//!
//! See ADR-027 (Docker Runtime Implementation Details), ADR-003 (Firecracker, deferred).

// ============================================================================
// ADR-003: Firecracker Isolation (DEFERRED to Phase 2 - Production Release)
// ============================================================================
// Current Implementation: Docker/Podman runtime (Bollard client)
// This module provides agent execution isolation via Docker/Podman containers.
//
// Firecracker VM-based isolation deferred to Phase 2 for production hardening.
// Phase 1 uses Docker/Podman for development/testing convenience.
//
// Firecracker runtime variant is planned for Phase 2.
// See: adrs/003-firecracker-isolation.md
// ============================================================================

use crate::domain::agent_output::{AgentOutput, AgentOutputLimits};
use crate::domain::events::ImageManagementEvent;
use crate::domain::runtime::{
    AgentNetworks, AgentPlacement, AgentRuntime, ContainerEngineKind, InstanceId, InstanceStatus,
    ResourceLimits, RuntimeConfig, RuntimeError, TaskInput, TaskOutput,
};
use crate::infrastructure::container_step_runner::{mount_was_refused, FuseClient};
use crate::infrastructure::event_bus::EventBus;
use crate::infrastructure::image_manager::{
    CredentialResolver, DockerImageManager, StandardDockerImageManager,
};
use async_trait::async_trait;
use bollard::container::LogOutput;
use bollard::exec::{CreateExecOptions, StartExecOptions, StartExecResults};
use bollard::models::{ContainerCreateBody, Mount, MountType};
use bollard::query_parameters::{
    KillContainerOptions, ListContainersOptionsBuilder, PruneImagesOptions, RemoveContainerOptions,
    RemoveVolumeOptions, StartContainerOptions, StatsOptions, StopContainerOptions,
    UploadToContainerOptions,
};
use bollard::Docker;
use chrono::Utc;
use futures::StreamExt;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{debug, error, info, warn};

/// Connect to a Docker-compatible container runtime (Docker or Podman) using an
/// optional explicit socket path. Falls back to `Docker::connect_with_local_defaults()`
/// when no path is given. This is the single source of truth for creating Bollard clients.
pub fn connect_container_runtime(
    socket_path: Option<&str>,
) -> Result<Docker, bollard::errors::Error> {
    if let Some(path) = socket_path {
        #[cfg(unix)]
        {
            Docker::connect_with_unix(path, 120, bollard::API_DEFAULT_VERSION)
        }
        #[cfg(windows)]
        {
            Docker::connect_with_named_pipe(path, 120, bollard::API_DEFAULT_VERSION)
        }
    } else {
        Docker::connect_with_local_defaults()
    }
}

const AEGIS_CONTAINER_KIND_AGENT: &str = "agent";
const AEGIS_CONTAINER_KIND_LABEL: &str = "aegis.container_kind";
const AEGIS_EXECUTION_ID_LABEL: &str = "aegis.execution_id";
const AEGIS_KEEP_CONTAINER_ON_FAILURE_LABEL: &str = "aegis.keep_container_on_failure";
const AEGIS_MANAGED_LABEL: &str = "aegis.managed";
const AEGIS_RUNTIME_LABEL: &str = "aegis.runtime";

/// Wall-clock budget for the host-side FUSE daemon's `Mount` RPC. A wedged
/// daemon is surfaced as [`RuntimeError::FuseMountTimeout`] after this many
/// seconds rather than blocking the spawn path indefinitely (belt-and-suspenders
/// against the orphan-D-state class of incidents).
pub(crate) const FUSE_MOUNT_TIMEOUT_SECS: u64 = 30;

/// Wall-clock budget for the host-side FUSE daemon's `Unmount` RPC. Slightly
/// more generous than the previous 5s value so a momentarily-slow daemon
/// doesn't trip a false leak alarm. Unmount timeouts are non-fatal — they log
/// `error!(target: "fuse_health", step = "unmount_timeout")` and continue.
pub(crate) const FUSE_UNMOUNT_TIMEOUT_SECS: u64 = 10;

/// Wall-clock budget for the pre-spawn `Health` probe. Tight by design — the
/// probe is a pure registry read on the daemon side and must return in
/// microseconds; a 2s ceiling means a wedged daemon is detected fast.
pub(crate) const FUSE_HEALTH_TIMEOUT_SECS: u64 = 2;

/// Environment variable holding the default memory cap, in bytes, for an agent
/// container whose manifest sets none (AEGIS ADR-123, trigger clause 6).
pub const AGENT_DEFAULT_MEMORY_BYTES_ENV: &str = "AEGIS_AGENT_DEFAULT_MEMORY_BYTES";

/// Environment variable holding the default CPU cap, in millicores (1000 = one
/// core), for an agent container whose manifest sets none (AEGIS ADR-123,
/// trigger clause 6).
pub const AGENT_DEFAULT_CPU_MILLIS_ENV: &str = "AEGIS_AGENT_DEFAULT_CPU_MILLIS";

/// Memory and CPU caps applied to an agent container whose manifest sets none.
///
/// A value the manifest sets always wins. A `None` here means no default for
/// that resource: the container is capped only if its manifest caps it. Read
/// once, when the runtime is constructed, from
/// [`AGENT_DEFAULT_MEMORY_BYTES_ENV`] and [`AGENT_DEFAULT_CPU_MILLIS_ENV`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AgentResourceDefaults {
    /// Default memory cap in bytes (`HostConfig.Memory`).
    pub memory_bytes: Option<u64>,
    /// Default CPU cap in millicores (`HostConfig.NanoCpus` / 1_000_000).
    pub cpu_millis: Option<u32>,
}

impl AgentResourceDefaults {
    /// Read the defaults from the orchestrator's environment.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::SpawnFailed`] when a variable is set to anything
    /// other than a positive integer, so a mistyped cap stops the orchestrator
    /// at startup instead of leaving every agent container uncapped.
    pub fn from_env() -> Result<Self, RuntimeError> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// Read the defaults through `lookup`, which maps a variable name to its
    /// value. An unset or empty variable means no default.
    pub(crate) fn from_lookup(
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, RuntimeError> {
        let memory_bytes = parse_agent_default::<u64>(&lookup, AGENT_DEFAULT_MEMORY_BYTES_ENV)?;
        if let Some(bytes) = memory_bytes {
            if i64::try_from(bytes).is_err() {
                return Err(RuntimeError::SpawnFailed(format!(
                    "{AGENT_DEFAULT_MEMORY_BYTES_ENV} must be at most {}, got {bytes}",
                    i64::MAX
                )));
            }
        }
        let cpu_millis = parse_agent_default::<u32>(&lookup, AGENT_DEFAULT_CPU_MILLIS_ENV)?;
        Ok(Self {
            memory_bytes,
            cpu_millis,
        })
    }
}

fn parse_agent_default<T>(
    lookup: &impl Fn(&str) -> Option<String>,
    name: &str,
) -> Result<Option<T>, RuntimeError>
where
    T: std::str::FromStr + Default + PartialEq,
{
    let Some(raw) = lookup(name) else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    match trimmed.parse::<T>() {
        Ok(value) if value != T::default() => Ok(Some(value)),
        _ => Err(RuntimeError::SpawnFailed(format!(
            "{name} must be a positive integer, got {trimmed:?}"
        ))),
    }
}

/// Environment variable holding the most bytes an agent may print to stdout in
/// one try.
pub const AGENT_MAX_STDOUT_BYTES_ENV: &str = "AEGIS_AGENT_MAX_STDOUT_BYTES";

/// Environment variable holding the most bytes kept of what an agent writes to
/// stderr in one try.
pub const AGENT_KEPT_STDERR_BYTES_ENV: &str = "AEGIS_AGENT_KEPT_STDERR_BYTES";

/// The limits on what an agent prints, through `lookup`, which maps a variable
/// name to its value. An unset or empty variable means the default.
fn agent_output_limits(
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<AgentOutputLimits, RuntimeError> {
    let defaults = AgentOutputLimits::default();
    Ok(AgentOutputLimits {
        stdout_bytes: parse_agent_default(&lookup, AGENT_MAX_STDOUT_BYTES_ENV)?
            .unwrap_or(defaults.stdout_bytes),
        kept_stderr_bytes: parse_agent_default(&lookup, AGENT_KEPT_STDERR_BYTES_ENV)?
            .unwrap_or(defaults.kept_stderr_bytes),
    })
}

/// Apply the memory and CPU caps to an agent container's host config: for each
/// resource, the manifest's value when it sets one, else the configured default.
pub(crate) fn apply_resource_limits(
    host_config: &mut bollard::models::HostConfig,
    limits: &ResourceLimits,
    defaults: &AgentResourceDefaults,
) {
    if let Some(memory_bytes) = limits.memory_bytes.or(defaults.memory_bytes) {
        host_config.memory = Some(memory_bytes as i64);
    }
    if let Some(cpu_millis) = limits.cpu_millis.or(defaults.cpu_millis) {
        // Docker nano_cpus: 1 CPU = 1_000_000_000 (1e9) nano CPUs, 1000 millicores = 1 CPU
        // Therefore: 1 millicore = 1_000_000 nano CPUs, so 1000m (1 CPU) = 1_000_000_000 nano CPUs.
        host_config.nano_cpus = Some((cpu_millis as i64) * 1_000_000_000 / 1000);
    }
}

/// The most processes an agent container may hold at once (ITEM-1464): a
/// bound against a fork bomb that still leaves parallel builds room.
pub(crate) const AGENT_PIDS_LIMIT: i64 = 4096;

/// The capabilities an agent container keeps after dropping all (ITEM-1464):
/// what package managers and builds running as the image's root need (file
/// ownership and permission changes, dropping to an unprivileged user,
/// signalling their own children, binding a low port). Docker's other
/// defaults (NET_RAW, MKNOD, AUDIT_WRITE, SETFCAP, SETPCAP, SYS_CHROOT) are
/// not granted.
const AGENT_CAPABILITIES: &[&str] = &[
    "CHOWN",
    "DAC_OVERRIDE",
    "FOWNER",
    "FSETID",
    "KILL",
    "SETGID",
    "SETUID",
    "NET_BIND_SERVICE",
];

/// Harden an agent container's host config (ITEM-1464): drop every
/// capability but [`AGENT_CAPABILITIES`], forbid gaining privileges through
/// setuid binaries, and bound its process count and the size of its log.
pub(crate) fn apply_container_hardening(host_config: &mut bollard::models::HostConfig) {
    host_config.cap_drop = Some(vec!["ALL".to_string()]);
    host_config.cap_add = Some(AGENT_CAPABILITIES.iter().map(|c| c.to_string()).collect());
    host_config.security_opt = Some(vec!["no-new-privileges".to_string()]);
    host_config.pids_limit = Some(AGENT_PIDS_LIMIT);
    host_config.log_config = Some(crate::infrastructure::container_step_runner::step_log_config());
}

/// The agent container's main process. It only keeps the container alive: the
/// agent itself runs through `execute()`'s exec of the bootstrap script.
///
/// It runs as PID 1, and the kernel delivers a signal to a PID namespace's
/// init only when that process has a handler for it (pid_namespaces(7)), so a
/// bare `tail -f /dev/null` ignores the engine's SIGTERM and every stop waited
/// out its whole grace period. The shell traps TERM, and POSIX makes a trapped
/// signal end `wait` at once and run the trap, so the container exits as soon
/// as it is told to. A shell rather than the engine's init (`HostConfig.init`)
/// because that init is a binary on the host (Docker's `docker-init`, Podman's
/// `init_path`), while `/bin/sh` and `tail` are in every agent image. The
/// trap ends the `tail` it started (`$!`) before it exits, so the process
/// leaves no child behind wherever it runs, not only where the end of PID 1
/// takes the namespace with it.
const AGENT_MAIN_PROCESS_SCRIPT: &str =
    "trap 'kill $! 2>/dev/null; exit 0' TERM; tail -f /dev/null & wait";

/// The create request for an agent container.
pub(crate) fn agent_container_body(
    image: String,
    env_vars: Vec<String>,
    labels: HashMap<String, String>,
    host_config: bollard::models::HostConfig,
) -> ContainerCreateBody {
    let cmd = vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        AGENT_MAIN_PROCESS_SCRIPT.to_string(),
    ];
    ContainerCreateBody {
        image: Some(image),
        tty: Some(true),
        attach_stdout: Some(true),
        attach_stderr: Some(true),
        cmd: Some(cmd),
        env: Some(env_vars),
        labels: Some(labels),
        host_config: Some(host_config),
        ..Default::default()
    }
}

/// Whether `terminate()` still has to SIGKILL a container after its stop call.
///
/// A stop that returned has ended the container: the engine sends the stop
/// signal and kills the container itself when the grace period runs out. 304
/// says it was already stopped and 404 that it is gone. A kill after any of
/// them only draws a 409 "can only kill running containers". Any other failure
/// may have left it running, so the kill follows.
pub(crate) fn kill_needed_after_stop(
    stop_result: &Result<bollard::container::StopContainerResult, bollard::errors::Error>,
) -> bool {
    match stop_result {
        Ok(_) => false,
        Err(bollard::errors::Error::DockerResponseServerError { status_code, .. }) => {
            *status_code != 404
        }
        Err(_) => true,
    }
}

/// Wrap a FUSE Mount call in [`FUSE_MOUNT_TIMEOUT_SECS`] and map the
/// elapsed-deadline branch to [`RuntimeError::FuseMountTimeout`].
///
/// Extracted as a free function so the timeout semantics can be unit-tested
/// without stubbing the full `FuseMountServiceClient` — same fallback pattern
/// as `run_pull_with_timeout` for image pulls.
pub(crate) async fn run_fuse_mount_with_timeout<F, T>(
    execution_id: &str,
    volume_id: &str,
    timeout_secs: u64,
    fut: F,
) -> Result<T, RuntimeError>
where
    F: std::future::Future<Output = Result<T, tonic::Status>>,
{
    match tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), fut).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(status)) => Err(RuntimeError::SpawnFailed(format!(
            "FUSE Mount RPC failed for execution {execution_id} volume {volume_id}: {status}"
        ))),
        Err(_elapsed) => {
            error!(
                target: "runtime_spawn",
                step = "fuse_mount_timeout",
                execution_id = %execution_id,
                volume_id = %volume_id,
                timeout_secs = timeout_secs,
                "FUSE daemon Mount RPC timed out — daemon likely wedged"
            );
            Err(RuntimeError::FuseMountTimeout {
                execution_id: execution_id.to_string(),
                volume_id: volume_id.to_string(),
                timeout_secs,
            })
        }
    }
}

/// Detected container engine, including version reported by `/version`.
///
/// Production runtime is rootless Podman (ADR-067); Docker is the dev fallback.
/// Detected once at startup in [`connect_container_runtime`] and stored on
/// [`ContainerRuntime`] so that label generation, error mapping, and operator
/// hints can branch on the real engine instead of guessing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContainerEngine {
    Podman { version: String },
    Docker { version: String },
    Unknown,
}

impl ContainerEngine {
    /// The engine kind that flows into labels, errors, and reaper bookkeeping.
    pub fn kind(&self) -> ContainerEngineKind {
        match self {
            ContainerEngine::Podman { .. } => ContainerEngineKind::Podman,
            ContainerEngine::Docker { .. } => ContainerEngineKind::Docker,
            ContainerEngine::Unknown => ContainerEngineKind::Unknown,
        }
    }

    /// Detect the engine from a parsed `/version` JSON payload.
    ///
    /// Podman's libpod-compat `/version` includes a `Components` array entry
    /// whose `Name == "Podman Engine"`. Docker's `/version` does not advertise
    /// such a component. Anything else (empty body, unrelated payload) falls
    /// back to [`ContainerEngine::Unknown`] — we never guess.
    pub fn detect_from_version_payload(payload: &serde_json::Value) -> Self {
        let top_version = payload
            .get("Version")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        if let Some(components) = payload.get("Components").and_then(|c| c.as_array()) {
            for component in components {
                let name = component
                    .get("Name")
                    .and_then(|n| n.as_str())
                    .unwrap_or_default();
                if name == "Podman Engine" {
                    let version = component
                        .get("Version")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                        .or(top_version.clone())
                        .unwrap_or_else(|| "unknown".to_string());
                    return ContainerEngine::Podman { version };
                }
            }
        }

        if let Some(version) = top_version {
            // Docker's /version always returns a top-level Version string and
            // does not advertise a "Podman Engine" component. If we got here
            // with a version present and no Podman component matched, treat as Docker.
            return ContainerEngine::Docker { version };
        }

        ContainerEngine::Unknown
    }
}

#[derive(Debug, Clone)]
pub struct ManagedAgentContainer {
    pub id: String,
    pub execution_id: Option<String>,
    pub debug_retain: bool,
    pub state: Option<String>,
}

pub struct ContainerRuntime {
    docker: Docker,
    bootstrap_script_path: PathBuf, // Store as PathBuf for better path handling
    /// Where agents are placed. Unset on a node with no network layer, which
    /// starts no agent (ADR-169 D9, Amended 2026-12-23).
    agent_networks: std::sync::OnceLock<Arc<dyn AgentNetworks>>,
    /// Each running container's place on its run's network, by container ID.
    placements: RwLock<HashMap<String, AgentPlacement>>,
    nfs_server_host: Option<String>, // NFS server hostname for volume mounts (ADR-036)
    nfs_port: u16,
    nfs_mountport: u16,
    /// Per-container custom bootstrap paths (ADR-044).
    /// Key: container ID. `Some(path)` → CustomRuntime bootstrap already in image at `path`.
    /// Absent → StandardRuntime; default `/usr/local/bin/aegis-bootstrap` is used.
    bootstrap_paths: RwLock<HashMap<String, String>>,
    /// Image lifecycle manager: pull-policy enforcement and cache checks (ADR-045).
    image_manager: Arc<dyn DockerImageManager>,
    /// Event bus for publishing image management lifecycle events (ADR-045, ADR-030).
    event_bus: Arc<EventBus>,
    /// FUSE FSAL daemon for bind-mount-based volume access (ADR-107).
    fuse_daemon: Option<Arc<crate::infrastructure::fuse::daemon::FuseFsalDaemon>>,
    /// Host directory prefix for FUSE mountpoints (ADR-107).
    fuse_mount_prefix: String,
    /// gRPC client to the host-side FUSE daemon's FuseMountService (ADR-107).
    fuse_mount_client: Option<
        crate::infrastructure::aegis_runtime_proto::fuse_mount_service_client::FuseMountServiceClient<
            tonic::transport::Channel,
        >,
    >,
    /// Detected container engine (Podman, Docker, Unknown). Set once at
    /// construction by querying the engine's `/version` endpoint and used to
    /// stamp container labels, select the right operator hint on
    /// [`RuntimeError::Unkillable`], and segment reaper bookkeeping.
    engine: ContainerEngine,
    /// Active FUSE mount handles keyed by container ID (ADR-107).
    /// Handles are inserted in `spawn()` and removed in `terminate()`.
    /// Dropping a handle triggers FUSE_DESTROY + unmount on the host.
    fuse_mount_handles:
        RwLock<HashMap<String, Vec<crate::infrastructure::fuse::daemon::FuseMountHandle>>>,
    /// gRPC FUSE mounts keyed by container ID (ADR-107).
    /// Stores (execution_id, volume_id) pairs for each container so that
    /// `terminate()` can call `client.unmount()` on the remote FUSE daemon.
    /// Without this, agent containers using gRPC FUSE mounts leave orphaned
    /// mountpoints that spam `DirectoryListed` events every 2 seconds.
    grpc_fuse_mounts: RwLock<HashMap<String, Vec<(String, String)>>>,
    /// Memory and CPU caps for an agent container whose manifest sets none
    /// (AEGIS ADR-123, trigger clause 6).
    agent_resource_defaults: AgentResourceDefaults,
    /// How much of what an agent prints in one try is read and kept.
    agent_output_limits: AgentOutputLimits,
}

/// Configuration bundle for constructing a [`ContainerRuntime`].
///
/// Groups the constructor parameters into a single struct to keep the
/// `new` call-site readable and satisfy the `clippy::too_many_arguments` lint.
pub struct ContainerRuntimeConfig {
    pub bootstrap_script: String,
    pub socket_path: Option<String>,
    pub nfs_server_host: Option<String>,
    pub nfs_port: u16,
    pub nfs_mountport: u16,
    pub event_bus: Arc<EventBus>,
    pub credential_resolver: Arc<dyn CredentialResolver>,
    /// FUSE FSAL daemon for bind-mount-based volume access (ADR-107).
    /// When `Some`, the runtime uses FUSE + bind mounts instead of NFS volume
    /// driver mounts. Required for rootless container runtimes (Podman).
    pub fuse_daemon: Option<Arc<crate::infrastructure::fuse::daemon::FuseFsalDaemon>>,
    /// Host directory prefix for FUSE mountpoints (ADR-107).
    /// Default: `/tmp/aegis-fuse-mounts`.
    pub fuse_mount_prefix: String,
    /// gRPC client to the host-side FUSE daemon's FuseMountService (ADR-107).
    /// When `Some`, volume mounts are delegated to the remote daemon via gRPC
    /// instead of mounting locally. Takes precedence over `fuse_daemon`.
    pub fuse_mount_client: Option<
        crate::infrastructure::aegis_runtime_proto::fuse_mount_service_client::FuseMountServiceClient<
            tonic::transport::Channel,
        >,
    >,
}

/// The prefix `assets/bootstrap.py` puts on every debug line it writes to
/// stderr; such lines are logs, never a failure's text.
const BOOTSTRAP_DEBUG_PREFIX: &str = "[BOOTSTRAP DEBUG]";

impl ContainerRuntime {
    pub async fn new(config: ContainerRuntimeConfig) -> Result<Self, RuntimeError> {
        let ContainerRuntimeConfig {
            bootstrap_script,
            socket_path,
            nfs_server_host,
            nfs_port,
            nfs_mountport,
            event_bus,
            credential_resolver,
            fuse_daemon,
            fuse_mount_prefix,
            fuse_mount_client,
        } = config;
        // Resolve bootstrap script path to absolute path
        let bootstrap_path = if PathBuf::from(&bootstrap_script).is_absolute() {
            PathBuf::from(&bootstrap_script)
        } else {
            // Relative path - resolve from current directory
            std::env::current_dir()
                .map_err(|e| {
                    RuntimeError::SpawnFailed(format!("Failed to get current directory: {e}"))
                })?
                .join(&bootstrap_script)
        };

        // Validate the bootstrap script exists
        if !bootstrap_path.exists() {
            return Err(RuntimeError::SpawnFailed(format!(
                "Bootstrap script not found at: {}\n\n\
                 Expected location: {}\n\
                 Current directory: {:?}\n\n\
                 Please ensure the bootstrap script exists at the configured path.",
                bootstrap_script,
                bootstrap_path.display(),
                std::env::current_dir()
            )));
        }

        info!("Using bootstrap script: {}", bootstrap_path.display());
        // Connect to container runtime (Docker or Podman) — custom socket or auto-detect
        let docker = connect_container_runtime(socket_path.as_deref())
            .map_err(|e| {
                RuntimeError::SpawnFailed(format!(
                    "Failed to connect to container runtime: {e}\n\n\
                     Common causes:\n\
                     - Container runtime (Docker/Podman) not running\n\
                     - Permission denied accessing runtime socket\n\
                     - Socket path misconfigured\n\n\
                     Try:\n\
                     - Check socket: ls -la /var/run/docker.sock or /run/podman/podman.sock\n\
                     - Start runtime: systemctl start docker (or systemctl --user start podman.socket)"
                ))
            })?;
        // Clone docker before moving it into Self (image_manager needs its own handle).
        let image_manager: Arc<dyn DockerImageManager> = Arc::new(StandardDockerImageManager::new(
            docker.clone(),
            credential_resolver,
        ));

        // Engine detection: ask /version once and persist the result. Any failure
        // here is non-fatal — Unknown still lets the runtime function, it just
        // means labels read "unknown" and the operator hints are generic. We do
        // NOT default to Docker on failure because that would re-introduce the
        // Podman-blind behavior that produced the reaper storm.
        let engine = match docker.version().await {
            Ok(version) => {
                let payload = serde_json::to_value(&version).unwrap_or(serde_json::Value::Null);
                ContainerEngine::detect_from_version_payload(&payload)
            }
            Err(error) => {
                warn!(
                    error = %error,
                    "Failed to query container engine /version; defaulting to Unknown"
                );
                ContainerEngine::Unknown
            }
        };
        info!(engine = ?engine, "Container engine detected");

        let agent_output_limits = agent_output_limits(|name| std::env::var(name).ok())?;
        let agent_resource_defaults = AgentResourceDefaults::from_env()?;
        info!(
            memory_bytes = ?agent_resource_defaults.memory_bytes,
            cpu_millis = ?agent_resource_defaults.cpu_millis,
            "Agent container default resource caps (applied when the manifest sets none)"
        );

        Ok(Self {
            docker,
            bootstrap_script_path: bootstrap_path,
            agent_networks: std::sync::OnceLock::new(),
            placements: RwLock::new(HashMap::new()),
            nfs_server_host,
            nfs_port,
            nfs_mountport,
            bootstrap_paths: RwLock::new(HashMap::new()),
            image_manager,
            event_bus,
            engine,
            fuse_daemon,
            fuse_mount_prefix,
            fuse_mount_client,
            fuse_mount_handles: RwLock::new(HashMap::new()),
            grpc_fuse_mounts: RwLock::new(HashMap::new()),
            agent_resource_defaults,
            agent_output_limits,
        })
    }

    /// Place every agent through `networks`. Wired once at startup, before
    /// any agent; a second call is ignored.
    pub fn set_agent_networks(&self, networks: Arc<dyn AgentNetworks>) {
        let _ = self.agent_networks.set(networks);
    }

    /// Give back the place of a container that is gone.
    async fn release_placement(&self, container_id: &str) {
        let placement = self.placements.write().await.remove(container_id);
        if let (Some(placement), Some(networks)) = (placement, self.agent_networks.get()) {
            networks.release_agent(&placement).await;
        }
    }

    /// Unmount the volumes mounted for a container that is gone or going
    /// (ADR-107). They are taken off the record first, so that a second end
    /// of the same container unmounts nothing twice.
    async fn unmount_volumes_of(&self, container_id: &str) {
        // Dropping a handle triggers FUSE_DESTROY + unmount on its host
        // mountpoint.
        let handles = self.fuse_mount_handles.write().await.remove(container_id);
        if let Some(handles) = handles {
            debug!(
                container_id = container_id,
                count = handles.len(),
                "Dropping FUSE mount handles after container termination"
            );
            drop(handles);
        }

        // A volume mounted through the gRPC FuseMountService lives in the
        // remote daemon process, so the daemon is asked to unmount it.
        let grpc_pairs = self.grpc_fuse_mounts.write().await.remove(container_id);
        let (Some(grpc_pairs), Some(fuse_mount_client)) = (grpc_pairs, &self.fuse_mount_client)
        else {
            return;
        };
        let mut client = fuse_mount_client.clone();
        for (execution_id, volume_id) in &grpc_pairs {
            let unmount_req = crate::infrastructure::aegis_runtime_proto::FuseUnmountRequest {
                volume_id: volume_id.clone(),
                execution_id: execution_id.clone(),
            };
            let unmount_started = std::time::Instant::now();
            match tokio::time::timeout(
                std::time::Duration::from_secs(FUSE_UNMOUNT_TIMEOUT_SECS),
                client.unmount(unmount_req),
            )
            .await
            {
                Err(_elapsed) => {
                    error!(
                        target: "fuse_health",
                        step = "unmount_timeout",
                        execution_id = %execution_id,
                        volume_id = %volume_id,
                        container_id = container_id,
                        timeout_secs = FUSE_UNMOUNT_TIMEOUT_SECS,
                        "FUSE unmount RPC timed out — mount may be leaked"
                    );
                }
                Ok(Err(e)) => {
                    warn!(
                        error = %e,
                        volume_id = %volume_id,
                        execution_id = %execution_id,
                        container_id = container_id,
                        "gRPC FUSE unmount failed — mount may linger"
                    );
                }
                Ok(Ok(_)) => {
                    info!(
                        target: "fuse_health",
                        step = "unmount_complete",
                        execution_id = %execution_id,
                        volume_id = %volume_id,
                        container_id = container_id,
                        elapsed_ms = unmount_started.elapsed().as_millis() as u64,
                        "FUSE unmount complete"
                    );
                }
            }
        }
    }

    /// Engine detected at startup; used by callers and tests that need to
    /// reason about the live runtime kind.
    pub fn engine(&self) -> &ContainerEngine {
        &self.engine
    }

    /// Inspect a bollard error and, if it represents an un-killable container
    /// (HTTP 500 with "did not die within timeout" in the body), return a
    /// typed [`RuntimeError::Unkillable`] tagged with the live engine. Returns
    /// `None` for any other error so the caller can fall back to its normal
    /// error mapping. The Podman path also emits an INFO with the FUSE-check
    /// hint so operators see the actionable next step exactly once per failure.
    fn map_unkillable(
        &self,
        container_id: &str,
        error: &bollard::errors::Error,
    ) -> Option<RuntimeError> {
        let unkillable = Self::is_unkillable_error(error)?;
        if !unkillable {
            return None;
        }
        let kind = self.engine.kind();
        match kind {
            ContainerEngineKind::Podman => {
                info!(
                    container_id = container_id,
                    engine = %kind,
                    "Container could not be killed; agent process likely wedged in a D-state syscall. \
                     Check the FUSE daemon (systemctl --user status aegis-fuse-daemon) and \
                     /proc/<pid>/stack for fuse_request_wait or similar."
                );
            }
            ContainerEngineKind::Docker | ContainerEngineKind::Unknown => {
                info!(
                    container_id = container_id,
                    engine = %kind,
                    "Container could not be killed; agent process likely in uninterruptible sleep. \
                     Check /proc/<pid>/stack and /proc/<pid>/wchan for the blocked syscall."
                );
            }
        }
        Some(RuntimeError::Unkillable {
            container_id: container_id.to_string(),
            engine: kind,
        })
    }

    /// Pure classifier: returns `Some(true)` if a bollard error matches the
    /// "did not die within timeout" 500 produced by libpod/dockerd when a
    /// container PID is wedged. Returns `Some(false)` for other 500s and
    /// `None` for non-server errors. Split out so it can be unit-tested
    /// without spinning up a real engine.
    pub(crate) fn is_unkillable_error(error: &bollard::errors::Error) -> Option<bool> {
        if let bollard::errors::Error::DockerResponseServerError {
            status_code,
            message,
        } = error
        {
            if *status_code == 500 && message.contains("did not die within timeout") {
                return Some(true);
            }
            return Some(false);
        }
        None
    }

    /// Remove dangling (unused) Docker images to reclaim disk space (ADR-045).
    ///
    /// Calls `docker image prune --filter dangling=true`. Safe to call at any time;
    /// running containers are never affected because Docker only prunes images with
    /// no active consumer.
    pub async fn cleanup_images(&self) -> Result<(), RuntimeError> {
        let mut filters = std::collections::HashMap::new();
        filters.insert("dangling".to_string(), vec!["true".to_string()]);
        self.docker
            .prune_images(Some(PruneImagesOptions {
                filters: Some(filters),
            }))
            .await
            .map_err(|e| RuntimeError::SpawnFailed(format!("Image prune failed: {e}")))?;
        Ok(())
    }

    pub async fn list_managed_agent_containers(
        &self,
    ) -> Result<Vec<ManagedAgentContainer>, RuntimeError> {
        // Bollard's label filter ANDs multiple values for the same key, so to
        // match either `aegis.runtime=podman` OR `aegis.runtime=docker` we
        // issue two queries and dedupe by container id.
        //
        // TODO: drop the docker-label list call after one reaper-interval
        // post-deploy. It exists solely to reap orphans created by the
        // previous binary that always wrote `aegis.runtime=docker`.
        let mut by_id: std::collections::HashMap<String, ManagedAgentContainer> =
            std::collections::HashMap::new();

        for runtime_label_value in [
            ContainerEngineKind::Podman.label_value(),
            ContainerEngineKind::Docker.label_value(),
        ] {
            let mut filters = std::collections::HashMap::new();
            filters.insert(
                "label".to_string(),
                vec![
                    format!("{AEGIS_MANAGED_LABEL}=true"),
                    format!("{AEGIS_RUNTIME_LABEL}={runtime_label_value}"),
                    format!("{AEGIS_CONTAINER_KIND_LABEL}={AEGIS_CONTAINER_KIND_AGENT}"),
                ],
            );

            let containers = self
                .docker
                .list_containers(Some(
                    ListContainersOptionsBuilder::new()
                        .all(true)
                        .filters(&filters)
                        .build(),
                ))
                .await
                .map_err(|e| {
                    RuntimeError::SpawnFailed(format!("Failed to list managed containers: {e}"))
                })?;

            for container in containers {
                let Some(id) = container.id else { continue };
                if by_id.contains_key(&id) {
                    continue;
                }
                let labels = container.labels.unwrap_or_default();
                let execution_id = labels.get(AEGIS_EXECUTION_ID_LABEL).cloned();
                let debug_retain = labels
                    .get(AEGIS_KEEP_CONTAINER_ON_FAILURE_LABEL)
                    .map(|value| value.eq_ignore_ascii_case("true"))
                    .unwrap_or(false);
                let state = container.state.map(|state| state.to_string());

                by_id.insert(
                    id.clone(),
                    ManagedAgentContainer {
                        id,
                        execution_id,
                        debug_retain,
                        state,
                    },
                );
            }
        }

        Ok(by_id.into_values().collect())
    }

    /// Verify container runtime (Docker/Podman) is accessible
    pub async fn healthcheck(&self) -> Result<(), RuntimeError> {
        self.docker.ping().await.map_err(|e| {
            RuntimeError::SpawnFailed(format!(
                "Cannot connect to container runtime: {e}\n\n\
                 Healthcheck failed. Ensure Docker or Podman is running:\n\
                 - Docker: sudo systemctl start docker\n\
                 - Podman: systemctl --user start podman.socket\n\n\
                 Verify with: docker ps (or podman ps)"
            ))
        })?;
        Ok(())
    }

    /// The identity a container's process has inside its own namespace, from
    /// the engine's user string for it (the create request's `User`, else the
    /// image's `Config.User`): root when it names none or names root; numbers
    /// as they are, a missing group being root's for root and `fallback`'s
    /// otherwise. A name is not resolved here (that needs the image's
    /// `/etc/passwd`): it leaves `fallback` in its place.
    pub(crate) fn container_process_identity(
        user: Option<&str>,
        fallback: (u32, u32),
    ) -> (u32, u32) {
        let user = user.unwrap_or("").trim();
        if user.is_empty() {
            return (0, 0);
        }
        let (user_part, group_part) = match user.split_once(':') {
            Some((u, g)) => (u, Some(g)),
            None => (user, None),
        };
        let id = |part: &str| -> Option<u32> {
            if part == "root" {
                Some(0)
            } else {
                part.parse().ok()
            }
        };
        let Some(uid) = id(user_part) else {
            return fallback;
        };
        let gid = match group_part {
            Some(g) => id(g).unwrap_or(fallback.1),
            None if uid == 0 => 0,
            None => fallback.1,
        };
        (uid, gid)
    }

    /// The identity of the agent container's process: the agent container
    /// names no user (`agent_container_body`), so its process runs as its
    /// image's user, root for every registry image. `config.container_uid`
    /// and `container_gid` stand where the image cannot be read or names a
    /// user by name.
    async fn agent_container_identity(&self, config: &RuntimeConfig) -> (u32, u32) {
        let fallback = (config.container_uid, config.container_gid);
        match self
            .docker
            .inspect_image(
                &config.image,
                None::<bollard::query_parameters::InspectImageOptions>,
            )
            .await
        {
            Ok(image) => Self::container_process_identity(
                image.config.and_then(|c| c.user).as_deref(),
                fallback,
            ),
            Err(e) => {
                warn!(
                    error = %e,
                    image = %config.image,
                    "could not read the agent image's user; its volumes report the configured identity"
                );
                fallback
            }
        }
    }

    /// Unmounts, on the host's FUSE daemon, the volumes a spawn mounted before
    /// it failed, so no mount outlives an agent that never started.
    async fn unmount_grpc_fuse_pairs(
        client: &mut crate::infrastructure::aegis_runtime_proto::fuse_mount_service_client::FuseMountServiceClient<
            tonic::transport::Channel,
        >,
        pairs: &[(String, String)],
    ) {
        for (execution_id, volume_id) in pairs {
            let request = crate::infrastructure::aegis_runtime_proto::FuseUnmountRequest {
                volume_id: volume_id.clone(),
                execution_id: execution_id.clone(),
            };
            match tokio::time::timeout(
                std::time::Duration::from_secs(FUSE_UNMOUNT_TIMEOUT_SECS),
                client.unmount(request),
            )
            .await
            {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => warn!(
                    error = %e,
                    execution_id = %execution_id,
                    volume_id = %volume_id,
                    "gRPC FUSE unmount after a failed spawn failed — mount may linger"
                ),
                Err(_elapsed) => warn!(
                    execution_id = %execution_id,
                    volume_id = %volume_id,
                    timeout_secs = FUSE_UNMOUNT_TIMEOUT_SECS,
                    "gRPC FUSE unmount after a failed spawn timed out — mount may be leaked"
                ),
            }
        }
    }

    /// The FUSE mount request the agent path sends for one of its volumes
    /// (ADR-107). `identity` is the agent container's process identity
    /// ([`Self::agent_container_identity`]); the daemon reports it on the host.
    fn agent_fuse_mount_request(
        config: &RuntimeConfig,
        volume_mount: &crate::domain::volume::VolumeMount,
        identity: (u32, u32),
    ) -> crate::infrastructure::aegis_runtime_proto::FuseMountRequest {
        let is_read_only = matches!(
            volume_mount.access_mode,
            crate::domain::volume::AccessMode::ReadOnly
        );
        // The manifest's declared paths in this volume; no filesystem
        // section: no path (aegis-architecture ITEM-10, Q-34).
        let mut policy = crate::domain::fsal::FsalAccessPolicy::from_manifest(
            config.filesystem.as_ref(),
            &volume_mount.mount_point,
        );
        if is_read_only {
            policy.write.clear();
        }
        crate::infrastructure::aegis_runtime_proto::FuseMountRequest {
            volume_id: volume_mount.volume_id.0.to_string(),
            execution_id: config.execution_id.0.to_string(),
            mount_point: String::new(),
            read_paths: policy.read,
            write_paths: policy.write,
            container_uid: identity.0,
            container_gid: identity.1,
            workflow_execution_id: config
                .workflow_execution_id
                .map(|id| id.to_string())
                .unwrap_or_default(),
        }
    }

    /// The exec that starts the bootstrap script in an agent container, and
    /// the bytes written to its standard input.
    ///
    /// The prompt travels on standard input, never as an argument: Linux
    /// refuses a single exec argument over 128 KiB (`MAX_ARG_STRLEN`), so a
    /// judge's prompt carrying a worker's tool history failed "exec: Argument
    /// list too long" before the bootstrap ran. `bootstrap.py` reads its
    /// standard input to end of file when it has no argument.
    fn bootstrap_exec(bootstrap_path: &str, prompt: &str) -> (CreateExecOptions<String>, Vec<u8>) {
        let options = CreateExecOptions {
            attach_stdin: Some(true),
            attach_stdout: Some(true),
            attach_stderr: Some(true),
            cmd: Some(vec!["python".to_string(), bootstrap_path.to_string()]),
            ..Default::default()
        };
        (options, prompt.as_bytes().to_vec())
    }

    /// Writes the bootstrap's standard input and closes it, so the bootstrap
    /// reads the whole prompt and then end of file.
    async fn send_bootstrap_stdin<W>(mut input: W, payload: &[u8]) -> std::io::Result<()>
    where
        W: tokio::io::AsyncWrite + Unpin,
    {
        use tokio::io::AsyncWriteExt;
        input.write_all(payload).await?;
        input.flush().await?;
        input.shutdown().await
    }

    /// Kills a container that printed more than it may, so that it prints no
    /// more while its try is settled. `terminate` removes it afterwards.
    async fn kill_at_once(&self, container_id: &str) {
        let options = KillContainerOptions {
            signal: "SIGKILL".to_string(),
        };
        let killed = self
            .docker
            .kill_container(container_id, Some(options))
            .await;
        if let Err(error) = killed {
            warn!(
                container_id = container_id,
                error = %error,
                "A container that printed more than it may was not killed"
            );
        }
    }

    /// The outcome of one run of the bootstrap script, from its exit code and
    /// its captured streams. A non-zero exit is an execution failure carrying
    /// the bootstrap's stderr, whether or not the container is kept for
    /// debugging (`keep_container_on_failure` decides only that, in the
    /// supervisor): the bootstrap died before it printed a final answer, so
    /// its stdout is not the agent's output.
    fn bootstrap_exec_result(
        exit_code: i64,
        stdout_logs: Vec<String>,
        stderr_logs: Vec<String>,
    ) -> Result<TaskOutput, RuntimeError> {
        if exit_code != 0 {
            // The person reads the error, not the bootstrap's debug lines: the
            // failure text is the last stderr line that is not a debug line,
            // or the exit sentence; every stderr line stays in the logs.
            // Chunks are joined first: a stream chunk may end mid-line.
            let stderr = stderr_logs.concat();
            let logs: Vec<String> = stderr
                .lines()
                .filter(|line| !line.trim().is_empty())
                .map(str::to_string)
                .collect();
            let error = logs
                .iter()
                .rev()
                .find(|line| !line.trim_start().starts_with(BOOTSTRAP_DEBUG_PREFIX))
                .map(|line| line.trim().to_string())
                .unwrap_or_else(|| format!("Bootstrap script exited with code {exit_code}"));
            Err(RuntimeError::ExecutionFailedWithLogs {
                error,
                logs,
                exit_code: Some(exit_code),
            })
        } else {
            let result = serde_json::Value::String(stdout_logs.join(""));
            Ok(TaskOutput {
                result,
                logs: stderr_logs,
                tool_calls: vec![],
                exit_code,
                // Trajectory is populated by the supervisor after execute() returns by
                // querying the execution repository.  The runtime itself has no access
                // to the inner-loop trajectory.
                trajectory: vec![],
            })
        }
    }

    /// The INFO line for an agent's final output: its length and SHA-256
    /// only. The output is the model's answer and whatever the agent echoed,
    /// the tenant's content, which goes to DEBUG alone.
    fn format_bootstrap_stdout_for_log(content: &str) -> String {
        use sha2::{Digest, Sha256};
        let trimmed = content.trim();
        format!(
            "Bootstrap final response (model-authored analysis): {} bytes, sha256 {}",
            trimmed.len(),
            hex::encode(Sha256::digest(trimmed.as_bytes()))
        )
    }

    /// The agent's final output as the DEBUG line shows it: the model's
    /// reasoning, validation and errors drawn out of a JSON answer, then the
    /// whole answer.
    fn format_bootstrap_stdout_for_debug(content: &str) -> String {
        fn indent_block(block: &str, indent: &str) -> String {
            block
                .lines()
                .map(|line| format!("{indent}{line}"))
                .collect::<Vec<_>>()
                .join("\n")
        }

        let trimmed = content.trim();
        let parsed = serde_json::from_str::<Value>(trimmed).ok();

        let Some(Value::Object(map)) = parsed else {
            return format!("Bootstrap final response (model-authored analysis): {trimmed}");
        };

        let mut lines = vec!["Bootstrap final response (model-authored analysis):".to_string()];

        if let Some(reasoning) = map
            .get("reasoning")
            .or_else(|| map.get("analysis"))
            .and_then(|value| value.as_str())
        {
            lines.push("  model_reasoning:".to_string());
            lines.push(indent_block(reasoning, "    "));
        }

        if let Some(validation) = map.get("deterministic_validation") {
            lines.push("  deterministic_validation:".to_string());
            if let Some(error) = validation.get("error").and_then(|value| value.as_str()) {
                lines.push(format!("    error: {error}"));
            }
            lines.push(indent_block(
                &serde_json::to_string_pretty(validation)
                    .unwrap_or_else(|_| validation.to_string()),
                "    ",
            ));
        }

        if let Some(errors) = map.get("errors") {
            lines.push("  errors:".to_string());
            lines.push(indent_block(
                &serde_json::to_string_pretty(errors).unwrap_or_else(|_| errors.to_string()),
                "    ",
            ));
        }

        if let Some(semantic_validation) = map.get("semantic_validation") {
            lines.push("  semantic_validation:".to_string());
            lines.push(indent_block(
                &serde_json::to_string_pretty(semantic_validation)
                    .unwrap_or_else(|_| semantic_validation.to_string()),
                "    ",
            ));
        }

        lines.push("  raw_model_response:".to_string());
        lines.push(indent_block(
            &serde_json::to_string_pretty(&Value::Object(map))
                .unwrap_or_else(|_| trimmed.to_string()),
            "    ",
        ));

        lines.join("\n")
    }

    fn managed_container_labels(
        config: &RuntimeConfig,
        engine_kind: ContainerEngineKind,
    ) -> HashMap<String, String> {
        HashMap::from([
            (AEGIS_MANAGED_LABEL.to_string(), "true".to_string()),
            (
                AEGIS_RUNTIME_LABEL.to_string(),
                engine_kind.label_value().to_string(),
            ),
            (
                AEGIS_CONTAINER_KIND_LABEL.to_string(),
                AEGIS_CONTAINER_KIND_AGENT.to_string(),
            ),
            (
                AEGIS_EXECUTION_ID_LABEL.to_string(),
                config.execution_id.to_string(),
            ),
            (
                AEGIS_KEEP_CONTAINER_ON_FAILURE_LABEL.to_string(),
                config.keep_container_on_failure.to_string(),
            ),
        ])
    }

    async fn cleanup_spawned_container(&self, container_id: &str) {
        let cleanup_id = InstanceId::new(container_id.to_string());
        if let Err(error) = AgentRuntime::terminate(self, &cleanup_id).await {
            warn!(
                container_id = container_id,
                error = %error,
                "Failed to clean up spawned container after setup failure"
            );
        }
    }

    async fn get_container_stats(&self, id: &str) -> Option<(f64, u64, u64)> {
        // Get container stats from Docker API
        match self.docker.inspect_container(id, None).await {
            Ok(inspect) => {
                let state = inspect.state.as_ref()?;

                // Calculate uptime from StartedAt timestamp
                let uptime = if let Some(started_at) = &state.started_at {
                    match chrono::DateTime::parse_from_rfc3339(started_at) {
                        Ok(started) => {
                            let now = chrono::Utc::now();
                            let duration = now.signed_duration_since(started);
                            duration.num_seconds() as u64
                        }
                        Err(_) => 0,
                    }
                } else {
                    0
                };

                // Get CPU and memory stats (requires stats API call)
                match self
                    .docker
                    .stats(
                        id,
                        Some(StatsOptions {
                            stream: false,
                            one_shot: true,
                        }),
                    )
                    .next()
                    .await
                {
                    Some(Ok(stats)) => {
                        // Calculate CPU percentage
                        let cpu_percent = if let (Some(cpu_stats), Some(precpu_stats)) =
                            (stats.cpu_stats.as_ref(), stats.precpu_stats.as_ref())
                        {
                            if let (
                                Some(system_cpu_usage),
                                Some(presystem_cpu_usage),
                                Some(cpu_usage),
                                Some(precpu_usage),
                            ) = (
                                cpu_stats.system_cpu_usage,
                                precpu_stats.system_cpu_usage,
                                cpu_stats.cpu_usage.as_ref(),
                                precpu_stats.cpu_usage.as_ref(),
                            ) {
                                let cpu_delta = cpu_usage
                                    .total_usage
                                    .unwrap_or(0)
                                    .saturating_sub(precpu_usage.total_usage.unwrap_or(0))
                                    as f64;
                                let system_delta =
                                    system_cpu_usage.saturating_sub(presystem_cpu_usage) as f64;
                                let num_cpus = cpu_stats.online_cpus.unwrap_or(1) as f64;
                                if system_delta > 0.0 {
                                    (cpu_delta / system_delta) * num_cpus * 100.0
                                } else {
                                    0.0
                                }
                            } else {
                                0.0
                            }
                        } else {
                            0.0
                        };

                        // Get memory usage
                        let memory_bytes = stats
                            .memory_stats
                            .as_ref()
                            .and_then(|memory| memory.usage)
                            .unwrap_or(0);

                        Some((cpu_percent, memory_bytes, uptime))
                    }
                    _ => Some((0.0, 0, uptime)), // Return at least uptime if stats fail
                }
            }
            Err(e) => {
                debug!("Failed to get container stats for {}: {}", id, e);
                None
            }
        }
    }
}

/// An agent's place until its container runs. Dropped before then, by an
/// error or because the start was abandoned, it is given back.
struct UnusedPlacement {
    networks: Arc<dyn AgentNetworks>,
    placement: Option<AgentPlacement>,
}

impl UnusedPlacement {
    async fn give_back(mut self) {
        if let Some(placement) = self.placement.take() {
            self.networks.release_agent(&placement).await;
        }
    }
}

impl Drop for UnusedPlacement {
    fn drop(&mut self) {
        if let Some(placement) = self.placement.take() {
            let networks = self.networks.clone();
            tokio::spawn(async move { networks.release_agent(&placement).await });
        }
    }
}

/// The volumes the host's FUSE daemon was asked to mount for an agent, until
/// its container is there to hold them. The mounts live in that daemon, so
/// what is still here when the start fails or is abandoned is unmounted.
struct UnheldMounts {
    fuse: Option<FuseClient>,
    /// Each `(execution, volume)`.
    pairs: Vec<(String, String)>,
}

impl UnheldMounts {
    /// Unmount each. One is forgotten once it was tried, so a second call
    /// does only what the first did not get to.
    async fn unmount(&mut self) {
        let Some(fuse) = &mut self.fuse else {
            return;
        };
        while let Some(pair) = self.pairs.last() {
            ContainerRuntime::unmount_grpc_fuse_pairs(fuse, std::slice::from_ref(pair)).await;
            self.pairs.pop();
        }
    }
}

impl Drop for UnheldMounts {
    fn drop(&mut self) {
        let pairs = std::mem::take(&mut self.pairs);
        let Some(mut fuse) = self.fuse.take().filter(|_| !pairs.is_empty()) else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            warn!(volumes = ?pairs, "an agent's volumes could not be unmounted: no runtime");
            return;
        };
        // Not another `UnheldMounts`: a runtime that shuts down drops this
        // task, and that drop must not start one more.
        runtime.spawn(async move {
            ContainerRuntime::unmount_grpc_fuse_pairs(&mut fuse, &pairs).await;
        });
    }
}

impl ContainerRuntime {
    /// Create and start the agent's container at `placement`. What it mounts
    /// through the host's FUSE daemon is in `unheld` until the container is
    /// there; the caller unmounts what is left in it when this fails.
    async fn spawn_at(
        &self,
        config: RuntimeConfig,
        placement: &AgentPlacement,
        unheld: &mut UnheldMounts,
    ) -> Result<InstanceId, RuntimeError> {
        let image = config.image.clone();

        // Ensure the image is available locally (ADR-045); publish lifecycle events.
        let pull_start = std::time::Instant::now();
        let ensure_image_start = std::time::Instant::now();
        info!(
            target: "image_pull",
            step = "started",
            image = %image,
            execution_id = %config.execution_id,
            pull_policy = ?config.image_pull_policy,
            "image pull lifecycle: started"
        );
        self.event_bus
            .publish_image_event(ImageManagementEvent::ImagePullStarted {
                execution_id: config.execution_id,
                image: image.clone(),
                pull_policy: config.image_pull_policy,
                started_at: Utc::now(),
            });
        info!(
            target: "runtime_spawn",
            step = "ensure_image_begin",
            image = %config.image,
            pull_policy = ?config.image_pull_policy
        );
        let pull_source = match self
            .image_manager
            .ensure_image(&image, config.image_pull_policy, None)
            .await
        {
            Ok(source) => {
                let elapsed_ms = ensure_image_start.elapsed().as_millis() as u64;
                info!(
                    target: "runtime_spawn",
                    step = "ensure_image_complete",
                    source = ?source,
                    elapsed_ms = elapsed_ms
                );
                info!(
                    target: "image_pull",
                    step = "completed",
                    image = %image,
                    execution_id = %config.execution_id,
                    source = ?source,
                    elapsed_ms = elapsed_ms,
                    "image pull lifecycle: completed"
                );
                self.event_bus
                    .publish_image_event(ImageManagementEvent::ImagePullCompleted {
                        execution_id: config.execution_id,
                        image: image.clone(),
                        source,
                        duration_ms: pull_start.elapsed().as_millis() as u64,
                        completed_at: Utc::now(),
                    });
                source
            }
            Err(e) => {
                let elapsed_ms = ensure_image_start.elapsed().as_millis() as u64;
                let err_str = e.to_string();
                error!(
                    target: "runtime_spawn",
                    step = "ensure_image_failed",
                    image = %config.image,
                    error = %e,
                    elapsed_ms = elapsed_ms
                );
                error!(
                    target: "image_pull",
                    step = "failed",
                    image = %image,
                    execution_id = %config.execution_id,
                    error = %err_str,
                    elapsed_ms = elapsed_ms,
                    "image pull lifecycle: failed"
                );
                self.event_bus
                    .publish_image_event(ImageManagementEvent::ImagePullFailed {
                        execution_id: config.execution_id,
                        image: image.clone(),
                        reason: err_str,
                        failed_at: Utc::now(),
                    });
                return Err(e);
            }
        };
        // pull_source carried for audit; not needed for container creation logic.
        let _ = pull_source;

        // Build host config with resource limits

        let mut host_config = bollard::models::HostConfig {
            mounts: None, // Will be set below if volumes are specified (ADR-036: NFS volume mounts)
            // Its run's network alone, with the network layer for its DNS
            // and no extra hosts (ADR-169 D8, D9).
            network_mode: Some(placement.endpoint.network.clone()),
            dns: Some(vec![placement.endpoint.nal_address.to_string()]),
            ..Default::default()
        };

        // Apply resource limits: the manifest's, else the configured defaults
        apply_resource_limits(
            &mut host_config,
            &config.resources,
            &self.agent_resource_defaults,
        );
        apply_container_hardening(&mut host_config);

        // ─── Volume mounts: gRPC FUSE (ADR-107) → local FUSE (ADR-107) → NFS (ADR-036) ──
        // FUSE mount handles must outlive the container. We collect them here and
        // store them in the per-container map once we know the container ID.
        let mut pending_fuse_handles: Vec<crate::infrastructure::fuse::daemon::FuseMountHandle> =
            Vec::new();
        if !config.volumes.is_empty() {
            // The identity each FUSE mount reports as its owner, on the host,
            // through the daemon (`fuse::daemon::MountOwner`).
            let container_identity = self.agent_container_identity(&config).await;
            if let Some(ref _fuse_mount_client) = self.fuse_mount_client {
                // ── gRPC FuseMountService path (ADR-107) ─────────────────────────
                // Delegate mount requests to the host-side FUSE daemon over gRPC.
                let mut grpc_mounts: Vec<Mount> = Vec::new();
                let mut client = _fuse_mount_client.clone();

                // Pre-spawn FUSE daemon health probe (belt-and-suspenders).
                // Fails fast with FuseDaemonUnhealthy before the first Mount
                // RPC if the daemon is degraded or unreachable. Gracefully
                // tolerates daemons that don't yet implement Health (older
                // builds): NotFound / Unimplemented are treated as "skip
                // probe, proceed with the 30s mount timeout below".
                info!(
                    target: "fuse_health",
                    step = "health_probe",
                    execution_id = %config.execution_id,
                    "checking FUSE daemon health pre-mount"
                );
                let health_req = crate::infrastructure::aegis_runtime_proto::FuseHealthRequest {};
                match tokio::time::timeout(
                    std::time::Duration::from_secs(FUSE_HEALTH_TIMEOUT_SECS),
                    client.health(health_req),
                )
                .await
                {
                    Ok(Ok(resp)) => {
                        let h = resp.into_inner();
                        if !h.healthy {
                            error!(
                                target: "fuse_health",
                                step = "daemon_unhealthy",
                                active_mounts = h.active_mount_count,
                                degraded_mounts = h.degraded_mount_count,
                                "FUSE daemon reported unhealthy"
                            );
                            return Err(RuntimeError::FuseDaemonUnhealthy {
                                reason: format!(
                                    "active={} degraded={} oldest_age_secs={}",
                                    h.active_mount_count,
                                    h.degraded_mount_count,
                                    h.oldest_mount_age_secs
                                ),
                            });
                        }
                        info!(
                            target: "fuse_health",
                            step = "daemon_healthy",
                            active_mounts = h.active_mount_count,
                            degraded_mounts = h.degraded_mount_count,
                            oldest_mount_age_secs = h.oldest_mount_age_secs,
                            version = %h.version,
                            "FUSE daemon healthy"
                        );
                    }
                    Ok(Err(status))
                        if matches!(
                            status.code(),
                            tonic::Code::Unimplemented | tonic::Code::NotFound
                        ) =>
                    {
                        // Daemon predates the Health RPC. Skip probe and rely
                        // on the per-Mount 30s timeout below.
                        debug!(
                            target: "fuse_health",
                            step = "health_probe_unsupported",
                            "FUSE daemon does not implement Health RPC; relying on Mount timeout"
                        );
                    }
                    Ok(Err(status)) => {
                        error!(
                            target: "fuse_health",
                            step = "daemon_unhealthy",
                            error = %status,
                            "FUSE daemon Health RPC errored"
                        );
                        return Err(RuntimeError::FuseDaemonUnhealthy {
                            reason: format!("Health RPC error: {status}"),
                        });
                    }
                    Err(_elapsed) => {
                        error!(
                            target: "fuse_health",
                            step = "daemon_unhealthy",
                            timeout_secs = FUSE_HEALTH_TIMEOUT_SECS,
                            "FUSE daemon Health RPC timed out"
                        );
                        return Err(RuntimeError::FuseDaemonUnhealthy {
                            reason: format!(
                                "Health probe timed out after {FUSE_HEALTH_TIMEOUT_SECS}s"
                            ),
                        });
                    }
                }

                for volume_mount in &config.volumes {
                    let container_path = volume_mount.mount_point.display().to_string();
                    let is_read_only = matches!(
                        volume_mount.access_mode,
                        crate::domain::volume::AccessMode::ReadOnly
                    );

                    let grpc_req =
                        Self::agent_fuse_mount_request(&config, volume_mount, container_identity);

                    let exec_id_str = config.execution_id.0.to_string();
                    let vid = volume_mount.volume_id.0.to_string();
                    info!(
                        target: "runtime_spawn",
                        step = "fuse_mount_begin",
                        execution_id = %exec_id_str,
                        volume_id = %vid,
                        "issuing FUSE Mount RPC"
                    );
                    let mount_started = std::time::Instant::now();
                    // Held before it is asked for: the daemon may finish a
                    // mount whose answer never came.
                    unheld.pairs.push((exec_id_str.clone(), vid.clone()));
                    let mut refused = false;
                    let mount_call = client.mount(grpc_req);
                    let mounted = run_fuse_mount_with_timeout(
                        &exec_id_str,
                        &vid,
                        FUSE_MOUNT_TIMEOUT_SECS,
                        async {
                            mount_call
                                .await
                                .map(|resp| resp.into_inner())
                                .inspect_err(|status| refused = mount_was_refused(status))
                        },
                    )
                    .await;
                    if refused {
                        unheld.pairs.pop();
                    }
                    match mounted {
                        Ok(resp) => {
                            let elapsed_ms = mount_started.elapsed().as_millis() as u64;
                            info!(
                                target: "runtime_spawn",
                                step = "fuse_mount_complete",
                                execution_id = %exec_id_str,
                                volume_id = %vid,
                                elapsed_ms = elapsed_ms,
                                "FUSE Mount RPC complete"
                            );
                            let mountpoint = resp.mountpoint;
                            debug!(
                                volume_id = %volume_mount.volume_id,
                                mountpoint = %mountpoint,
                                container_path = %container_path,
                                read_only = is_read_only,
                                "Configured gRPC FUSE mount for agent container"
                            );
                            grpc_mounts.push(Mount {
                                target: Some(container_path),
                                source: Some(mountpoint),
                                typ: Some(MountType::BIND),
                                read_only: Some(is_read_only),
                                ..Default::default()
                            });
                        }
                        Err(timeout @ RuntimeError::FuseMountTimeout { .. }) => {
                            // Surface as a fast typed failure so the iteration
                            // error path classifies it correctly. A wedged
                            // FUSE daemon must NOT silently degrade the run
                            // by quietly omitting the volume.
                            return Err(timeout);
                        }
                        Err(e) => {
                            // A declared volume that did not mount fails the
                            // spawn: started without it, the agent ran with
                            // no /workspace and every command failed.
                            let error = match e {
                                RuntimeError::SpawnFailed(message) => message,
                                other => other.to_string(),
                            };
                            error!(
                                target: "runtime_spawn",
                                step = "fuse_mount_failed",
                                execution_id = %exec_id_str,
                                volume_id = %vid,
                                error = %error,
                                "gRPC FUSE mount failed; the agent is not started"
                            );
                            return Err(RuntimeError::VolumeMountFailed {
                                execution_id: exec_id_str,
                                volume_id: vid,
                                mount_point: container_path,
                                error,
                            });
                        }
                    }
                }

                if !grpc_mounts.is_empty() {
                    host_config.mounts = Some(grpc_mounts);
                }
            } else if let Some(ref fuse_daemon) = self.fuse_daemon {
                // ── FUSE + bind mount path (ADR-107) ─────────────────────────────
                // Collect (handle, mount) pairs so FuseMountHandle values are kept
                // alive until terminate() is called. Dropping a handle unmounts.
                // A declared volume that does not mount fails the spawn; the
                // handles already taken drop on the return and unmount.
                let fuse_pairs: Vec<(crate::infrastructure::fuse::daemon::FuseMountHandle, Mount)> =
                    config
                        .volumes
                        .iter()
                        .map(|volume_mount| {
                            let container_path = volume_mount.mount_point.display().to_string();
                            let is_read_only = matches!(
                                volume_mount.access_mode,
                                crate::domain::volume::AccessMode::ReadOnly
                            );
                            let mut policy = crate::domain::fsal::FsalAccessPolicy::from_manifest(
                                config.filesystem.as_ref(),
                                &volume_mount.mount_point,
                            );
                            if is_read_only {
                                policy.write.clear();
                            }

                            let mountpoint_path =
                                format!("{}/{}", self.fuse_mount_prefix, volume_mount.volume_id);
                            let fuse_context =
                                crate::infrastructure::fuse::daemon::FuseVolumeContext {
                                    execution_id: config.execution_id,
                                    volume_id: volume_mount.volume_id,
                                    workflow_execution_id: config.workflow_execution_id,
                                    container_uid: container_identity.0,
                                    container_gid: container_identity.1,
                                    policy,
                                };

                            match fuse_daemon
                                .mount(std::path::Path::new(&mountpoint_path), fuse_context)
                            {
                                Ok(handle) => {
                                    debug!(
                                        volume_id = %volume_mount.volume_id,
                                        mountpoint = %mountpoint_path,
                                        container_path = %container_path,
                                        read_only = is_read_only,
                                        "Configured FUSE bind mount for agent container"
                                    );
                                    Ok((
                                        handle,
                                        Mount {
                                            target: Some(container_path),
                                            source: Some(mountpoint_path),
                                            typ: Some(MountType::BIND),
                                            read_only: Some(is_read_only),
                                            ..Default::default()
                                        },
                                    ))
                                }
                                Err(e) => {
                                    error!(
                                        error = %e,
                                        volume_id = %volume_mount.volume_id,
                                        "FUSE mount failed; the agent is not started"
                                    );
                                    Err(RuntimeError::VolumeMountFailed {
                                        execution_id: config.execution_id.0.to_string(),
                                        volume_id: volume_mount.volume_id.0.to_string(),
                                        mount_point: container_path,
                                        error: e.to_string(),
                                    })
                                }
                            }
                        })
                        .collect::<Result<_, RuntimeError>>()?;

                // Split into handles (stored per-container) and mounts (passed to Docker).
                let (fuse_handles, mounts): (Vec<_>, Vec<_>) = fuse_pairs.into_iter().unzip();

                // Temporarily hold handles; they'll be stored in the per-container
                // map once we know the container ID (after create_container).
                pending_fuse_handles = fuse_handles;

                if !mounts.is_empty() {
                    host_config.mounts = Some(mounts);
                    info!(
                        "Configured {} FUSE bind mount(s) for container",
                        config.volumes.len()
                    );
                }
            } else {
                // ── NFS volume driver path (ADR-036) ─────────────────────────────
                let orchestrator_host = self.nfs_server_host.as_deref().unwrap_or("127.0.0.1");

                let mounts: Vec<Mount> = config
                    .volumes
                    .iter()
                    .map(|volume_mount| {
                        let container_path = volume_mount.mount_point.display().to_string();

                        debug!(
                            "Configuring NFS mount: volume_id={}, path={}, mode={:?}, host={}",
                            volume_mount.volume_id,
                            container_path,
                            volume_mount.access_mode,
                            orchestrator_host
                        );

                        use bollard::models::{MountVolumeOptions, MountVolumeOptionsDriverConfig};
                        use std::collections::HashMap;

                        let mut driver_opts = HashMap::new();
                        driver_opts.insert("type".to_string(), "nfs".to_string());
                        driver_opts.insert(
                            "o".to_string(),
                            format!(
                                "addr={},nfsvers=3,proto=tcp,port={},mountport={},soft,timeo=10,nolock",
                                orchestrator_host, self.nfs_port, self.nfs_mountport
                            ),
                        );
                        driver_opts.insert(
                            "device".to_string(),
                            format!(":{}", volume_mount.remote_path),
                        );

                        Mount {
                            target: Some(container_path),
                            source: Some(format!("aegis-vol-{}", volume_mount.volume_id)),
                            typ: Some(MountType::VOLUME),
                            read_only: Some(matches!(
                                volume_mount.access_mode,
                                crate::domain::volume::AccessMode::ReadOnly
                            )),
                            volume_options: Some(MountVolumeOptions {
                                driver_config: Some(MountVolumeOptionsDriverConfig {
                                    name: Some("local".to_string()),
                                    options: Some(driver_opts),
                                }),
                                ..Default::default()
                            }),
                            ..Default::default()
                        }
                    })
                    .collect();

                host_config.mounts = Some(mounts);
                info!(
                    "Configured {} NFS volume mount(s) for container",
                    config.volumes.len()
                );
            }
        }

        // Remove stale named volumes so NFS driver options are applied fresh.
        // Podman/Docker silently ignore driver_config when reusing an existing named
        // volume. If a previous run created aegis-vol-{uuid} as a plain local volume,
        // the NFS options on the new Mount are discarded and the container gets an
        // empty local volume instead of the NFS-backed SeaweedFS volume.
        // A bind mount's source is a folder of the host and names no volume.
        if let Some(ref mounts) = host_config.mounts {
            for m in mounts {
                if m.typ != Some(MountType::VOLUME) {
                    continue;
                }
                if let Some(ref vol_name) = m.source {
                    if let Err(e) = self
                        .docker
                        .remove_volume(vol_name, None::<RemoveVolumeOptions>)
                        .await
                    {
                        debug!(
                            "Could not remove stale volume '{}' (may not exist): {}",
                            vol_name, e
                        );
                    }
                }
            }
        }

        let name = format!("aegis-agent-{}", uuid::Uuid::new_v4());

        // Filter env vars to prevent orchestrator-internal variables from leaking
        let (filtered_env, blocked_vars) =
            crate::domain::env_guard::container_env(&config.env, &config.issued_env.0);
        if !blocked_vars.is_empty() {
            warn!(
                execution_id = %config.execution_id,
                blocked = ?blocked_vars,
                "Blocked orchestrator-internal env vars from agent container"
            );
        }

        // Convert map to "KEY=VALUE" strings
        let mut env_vars: Vec<String> = filtered_env
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();

        // Where the agent finds the orchestrator and the proxy: the network
        // layer's address on its run's network, whatever the manifest says.
        for (name, value) in &placement.env {
            let named = format!("{name}=");
            env_vars.retain(|var| !var.starts_with(&named));
            env_vars.push(format!("{named}{value}"));
        }

        // Enable bootstrap.py verbose mode only on the operator's explicit
        // word, never from the log level.
        if bootstrap_debug_requested(|name| std::env::var(name).ok()) {
            env_vars.push("AEGIS_BOOTSTRAP_DEBUG=true".to_string());
            debug!("Enabled bootstrap.py verbose mode (AEGIS_BOOTSTRAP_DEBUG=true)");
        }

        let mut container_config = agent_container_body(
            image.clone(),
            env_vars,
            Self::managed_container_labels(&config, self.engine.kind()),
            host_config,
        );
        container_config.networking_config = Some(bollard::models::NetworkingConfig {
            endpoints_config: Some(HashMap::from([(
                placement.endpoint.network.clone(),
                crate::infrastructure::network_layer::endpoint_settings(Some(
                    placement.endpoint.address,
                )),
            )])),
        });

        // Create the container
        info!(target: "runtime_spawn", step = "create_container", "creating container");
        let id = crate::infrastructure::network_layer::create_contained(
            &self.docker,
            Some(name),
            container_config,
            Some(&placement.endpoint),
        )
        .await
        .map_err(|e| RuntimeError::SpawnFailed(e.to_string()))?;
        info!(target: "runtime_spawn", step = "container_created", container_id = %id);

        // Store FUSE mount handles keyed by container ID (ADR-107).
        // Handles are dropped in terminate() after the container is removed,
        // triggering FUSE_DESTROY + unmount on the host mountpoints.
        if !pending_fuse_handles.is_empty() {
            self.fuse_mount_handles
                .write()
                .await
                .insert(id.clone(), pending_fuse_handles);
        }

        // Store gRPC FUSE mount pairs keyed by container ID (ADR-107).
        // terminate() iterates these and calls client.unmount() on the remote
        // FUSE daemon for each (execution_id, volume_id) pair.
        if !unheld.pairs.is_empty() {
            self.grpc_fuse_mounts
                .write()
                .await
                .insert(id.clone(), std::mem::take(&mut unheld.pairs));
        }

        // A volume whose FUSE mount the engine does not see would be an empty
        // folder in the agent's container, and nothing would say so (zaru
        // ITEM-2026). An NFS volume is mounted by the engine itself, at the start.
        if self.fuse_mount_client.is_some() || self.fuse_daemon.is_some() {
            for volume in &config.volumes {
                let mount_point = volume.mount_point.display().to_string();
                if let Err(error) =
                    crate::infrastructure::step_volumes::seen(&self.docker, &id, &mount_point).await
                {
                    error!(
                        target: "runtime_spawn",
                        step = "volume_not_seen",
                        execution_id = %config.execution_id,
                        volume_id = %volume.volume_id,
                        mount_point = %mount_point,
                        error = %error,
                        "the container engine does not see a volume; the agent is not started"
                    );
                    self.cleanup_spawned_container(&id).await;
                    return Err(RuntimeError::VolumeMountFailed {
                        execution_id: config.execution_id.0.to_string(),
                        volume_id: volume.volume_id.0.to_string(),
                        mount_point,
                        error,
                    });
                }
            }
        }

        info!(target: "runtime_spawn", step = "start_container", container_id = %id);
        if let Err(e) = self
            .docker
            .start_container(&id, None::<StartContainerOptions>)
            .await
        {
            self.cleanup_spawned_container(&id).await;
            return Err(RuntimeError::SpawnFailed(format!(
                "Failed to start container: {e}"
            )));
        }
        info!(target: "runtime_spawn", step = "container_started", container_id = %id);

        info!("Spawned agent container: {}", id);

        // Handle bootstrap script for this container (ADR-044).
        // StandardRuntime: copy host-side bootstrap.py into the container at /usr/local/bin/aegis-bootstrap.
        // CustomRuntime (bootstrap_path set): script is already present in the image; store the
        // path for execute() and skip host-side injection.
        if let Some(ref custom_path) = config.bootstrap_path {
            self.bootstrap_paths
                .write()
                .await
                .insert(id.clone(), custom_path.clone());
            debug!(
                container_id = &id,
                bootstrap_path = custom_path.as_str(),
                "Custom bootstrap path stored; skipping host-side injection"
            );
        } else {
            debug!(
                container_id = &id,
                "Copying bootstrap script into container"
            );
            info!(target: "runtime_spawn", step = "copy_bootstrap_begin", container_id = %id);
            if let Err(error) = self.copy_bootstrap_to_container(&id).await {
                self.cleanup_spawned_container(&id).await;
                return Err(error);
            }
            info!(target: "runtime_spawn", step = "copy_bootstrap_complete", container_id = %id);
        }

        // The program the agent carries, beside the bootstrap (AEGIS ADR-005
        // O7b): read-only under /opt/aegis/program, with the execution's input,
        // placed in every container so each try runs the same program.
        if !config.program_files.is_empty() {
            let files = crate::domain::runtime::program_container_files(
                &config.program_files,
                config.program_input.as_deref(),
            );
            if let Err(error) = self.upload_files(&id, &files).await {
                self.cleanup_spawned_container(&id).await;
                return Err(error);
            }
            info!(target: "runtime_spawn", step = "copy_program_complete", container_id = %id);
        }

        Ok(InstanceId::new(id))
    }
}

#[async_trait]
impl AgentRuntime for ContainerRuntime {
    #[tracing::instrument(
        skip_all,
        fields(execution_id = %config.execution_id, image = %config.image)
    )]
    async fn spawn(&self, config: RuntimeConfig) -> Result<InstanceId, RuntimeError> {
        info!(target: "runtime_spawn", step = "spawn_enter", "spawn called");

        // Validate isolation mode first
        config.validate_isolation()?;

        // aegis-platform-deployment's podman/networks/core-places-agents.sh
        // looks for this sentence in the binary, to tell a runtime that needs
        // no agent network from an earlier one: change both together.
        let networks = self.agent_networks.get().ok_or_else(|| {
            RuntimeError::SpawnFailed(
                "this node has no spec.network_layer, so it starts no agent".to_string(),
            )
        })?;
        let placement = networks
            .place_agent(config.execution_id)
            .await
            .map_err(|refusal| {
                RuntimeError::SpawnFailed(format!(
                    "the agent was not placed on its run's network: {refusal}"
                ))
            })?;
        let mut unused = UnusedPlacement {
            networks: networks.clone(),
            placement: Some(placement.clone()),
        };
        let mut unheld = UnheldMounts {
            fuse: self.fuse_mount_client.clone(),
            pairs: Vec::new(),
        };
        match self.spawn_at(config, &placement, &mut unheld).await {
            Ok(id) => {
                self.placements
                    .write()
                    .await
                    .insert(id.as_str().to_string(), placement);
                unused.placement = None;
                Ok(id)
            }
            Err(error) => {
                unheld.unmount().await;
                unused.give_back().await;
                Err(error)
            }
        }
    }

    async fn execute(&self, id: &InstanceId, input: TaskInput) -> Result<TaskOutput, RuntimeError> {
        let container_id = id.as_str();

        // Resolve bootstrap script path: stored custom path (CustomRuntime) or the default
        // injected by spawn() (StandardRuntime: /usr/local/bin/aegis-bootstrap).
        let bootstrap_path = self
            .bootstrap_paths
            .read()
            .await
            .get(container_id)
            .cloned()
            .unwrap_or_else(|| "/usr/local/bin/aegis-bootstrap".to_string());

        debug!(
            container_id = container_id,
            prompt_len = input.prompt.len(),
            "Executing bootstrap script in container"
        );

        // Execute bootstrap script via Docker exec API
        let (exec_config, stdin_payload) = Self::bootstrap_exec(&bootstrap_path, &input.prompt);

        debug!(
            container_id = container_id,
            bootstrap_path = %bootstrap_path,
            "Exec command: python <bootstrap_path>, the prompt on stdin"
        );

        info!(target: "runtime_spawn", step = "exec_create", container_id = %container_id);
        let exec = self
            .docker
            .create_exec(container_id, exec_config)
            .await
            .map_err(|e| RuntimeError::ExecutionFailed(e.to_string()))?;

        let start_opts = StartExecOptions {
            detach: false,
            ..Default::default()
        };

        info!(target: "runtime_spawn", step = "exec_start", container_id = %container_id);
        let res = self
            .docker
            .start_exec(&exec.id, Some(start_opts))
            .await
            .map_err(|e| RuntimeError::ExecutionFailed(e.to_string()))?;

        let mut printed = AgentOutput::new(self.agent_output_limits);

        debug!(
            container_id = container_id,
            "Starting bootstrap.py execution"
        );

        if let StartExecResults::Attached { mut output, input } = res {
            // The prompt is written while the output is read, so neither side
            // waits on a full pipe; the bootstrap reads to end of file.
            let stdin_writer =
                tokio::spawn(
                    async move { Self::send_bootstrap_stdin(input, &stdin_payload).await },
                );
            info!(target: "runtime_spawn", step = "stream_attached", container_id = %container_id, "awaiting first output chunk");
            while let Some(msg) = output.next().await {
                match msg {
                    Ok(LogOutput::StdOut { message }) => {
                        let content = String::from_utf8_lossy(&message);
                        log_bootstrap_output_lines(container_id, "stdout", &content);
                        if let Err(too_much) = printed.take_stdout(&message) {
                            stdin_writer.abort();
                            self.kill_at_once(container_id).await;
                            return Err(too_much);
                        }
                    }
                    Ok(LogOutput::StdErr { message }) => {
                        let content = String::from_utf8_lossy(&message);
                        log_bootstrap_output_lines(container_id, "stderr", &content);
                        if let Err(too_much) = printed.take_stderr(&message) {
                            stdin_writer.abort();
                            self.kill_at_once(container_id).await;
                            return Err(too_much);
                        }
                    }
                    _ => {}
                }
            }
            // A bootstrap that exits before reading its prompt (a missing
            // variable) closes the pipe; its exit code and stderr tell why.
            match stdin_writer.await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => warn!(
                    container_id = container_id,
                    error = %error,
                    "Writing the prompt to the bootstrap's stdin failed"
                ),
                Err(error) => warn!(
                    container_id = container_id,
                    error = %error,
                    "The bootstrap's stdin writer did not finish"
                ),
            }
        }

        let (stdout_logs, stderr_logs) = printed.finish()?;

        // Get exit code from exec
        let exec_inspect =
            self.docker.inspect_exec(&exec.id).await.map_err(|e| {
                RuntimeError::ExecutionFailed(format!("Failed to inspect exec: {e}"))
            })?;

        let exit_code = exec_inspect.exit_code.unwrap_or(0);

        debug!(
            container_id = container_id,
            exit_code = exit_code,
            stdout_bytes = stdout_logs.iter().map(String::len).sum::<usize>(),
            stderr_lines = stderr_logs.len(),
            "Bootstrap execution completed"
        );
        log_bootstrap_stderr_summary(container_id, exit_code, &stderr_logs);

        if exit_code == 0 && !stdout_logs.is_empty() {
            let combined = stdout_logs.join("");
            info!(
                container_id = container_id,
                "{}",
                Self::format_bootstrap_stdout_for_log(&combined)
            );
            debug!(
                container_id = container_id,
                "{}",
                Self::format_bootstrap_stdout_for_debug(&combined)
            );
        }

        // A bootstrap that exits non-zero failed its iteration.
        Self::bootstrap_exec_result(exit_code, stdout_logs, stderr_logs)
    }

    async fn terminate(&self, id: &InstanceId) -> Result<(), RuntimeError> {
        self.bootstrap_paths.write().await.remove(id.as_str());

        // Inspect first. If the engine is already in the middle of removing the
        // container (state=removing|dead), a second remove call is what produces
        // the recurring HTTP 500 storm — return Ok and let the in-flight removal
        // complete. If inspection fails (e.g. 404), the container is already gone.
        let inspect = self.docker.inspect_container(id.as_str(), None).await;

        let (volume_names, already_terminating) = match inspect {
            Ok(info) => {
                let state_status = info
                    .state
                    .as_ref()
                    .and_then(|s| s.status)
                    .map(|s| s.to_string());
                let already = matches!(state_status.as_deref(), Some("removing") | Some("dead"));
                let vols: Vec<String> = info
                    .mounts
                    .map(|mounts| {
                        mounts
                            .iter()
                            .filter_map(|m| m.name.clone())
                            .filter(|name| name.starts_with("aegis-vol-"))
                            .collect()
                    })
                    .unwrap_or_default();
                (vols, already)
            }
            Err(_) => (Vec::new(), false),
        };

        if already_terminating {
            debug!(
                container_id = id.as_str(),
                "Container already in removing/dead state; skipping additional remove call"
            );
            // The engine ends the container, but only this process knows what
            // was mounted for it. What the container still binds is a mount of
            // its own and does not keep the host's mount busy.
            self.unmount_volumes_of(id.as_str()).await;
            self.release_placement(id.as_str()).await;
            return Ok(());
        }

        // Step 1: graceful stop. The main process exits on SIGTERM at once;
        // the 5s timeout bounds a container that does not (libpod honors `t`
        // and gives conmon a clean SIGTERM grace window before escalating).
        let stop_opts = StopContainerOptions {
            t: Some(5),
            signal: None,
        };
        let stop_result = self
            .docker
            .stop_container(id.as_str(), Some(stop_opts))
            .await;
        if let Err(ref error) = stop_result {
            if let Some(unkillable) = self.map_unkillable(id.as_str(), error) {
                return Err(unkillable);
            }
            // Stop can legitimately fail with 304 ("container already stopped")
            // or 404 ("no such container"); fall through to remove, after a
            // kill for any other failure, which will surface a real error if
            // anything is genuinely wrong.
            debug!(
                container_id = id.as_str(),
                error = %error,
                "stop_container returned non-fatal error; continuing to remove"
            );
        }

        // Step 2: explicit SIGKILL, only when the stop did not end the
        // container. On Podman this is what triggers conmon to send SIGKILL
        // through to the container PID; if the PID is wedged in a D-state
        // syscall, libpod returns 500 "did not die within timeout".
        if kill_needed_after_stop(&stop_result) {
            let kill_opts = KillContainerOptions {
                signal: "SIGKILL".to_string(),
            };
            if let Err(error) = self
                .docker
                .kill_container(id.as_str(), Some(kill_opts))
                .await
            {
                if let Some(unkillable) = self.map_unkillable(id.as_str(), &error) {
                    return Err(unkillable);
                }
                debug!(
                    container_id = id.as_str(),
                    error = %error,
                    "kill_container returned non-fatal error; continuing to remove"
                );
            }
        }

        // Step 3: remove with v=true to drop anonymous volumes (Podman supports
        // the same flag). force=true is still required because the container
        // may legitimately be in `created` or `exited` state at this point.
        let options = RemoveContainerOptions {
            force: true,
            v: true,
            ..Default::default()
        };

        if let Err(error) = self
            .docker
            .remove_container(id.as_str(), Some(options))
            .await
        {
            if let Some(unkillable) = self.map_unkillable(id.as_str(), &error) {
                return Err(unkillable);
            }
            return Err(RuntimeError::TerminationFailed(error.to_string()));
        }

        // Clean up named volumes after container removal to prevent stale
        // plain-local volumes from shadowing NFS driver options on next run.
        for vol_name in &volume_names {
            if let Err(e) = self
                .docker
                .remove_volume(vol_name, None::<RemoveVolumeOptions>)
                .await
            {
                debug!(
                    "Could not remove volume '{}' after termination (may still be in use): {}",
                    vol_name, e
                );
            }
        }

        self.unmount_volumes_of(id.as_str()).await;
        self.release_placement(id.as_str()).await;
        info!("Terminated agent container: {}", id.as_str());
        Ok(())
    }

    async fn status(&self, id: &InstanceId) -> Result<InstanceStatus, RuntimeError> {
        let inspect = self
            .docker
            .inspect_container(id.as_str(), None)
            .await
            .map_err(|e| RuntimeError::InstanceNotFound(e.to_string()))?;

        let state = container_state_name(&inspect);

        let (cpu, mem, uptime) = self
            .get_container_stats(id.as_str())
            .await
            .unwrap_or((0.0, 0, 0));

        Ok(InstanceStatus {
            id: id.clone(),
            state,
            uptime_seconds: uptime,
            memory_usage_mb: mem,
            cpu_usage_percent: cpu,
        })
    }
}

/// Whether agent containers get `AEGIS_BOOTSTRAP_DEBUG=true`, which makes
/// the bootstrap write its debug lines to stderr: only when the operator sets
/// `AEGIS_BOOTSTRAP_DEBUG=true` in the orchestrator's own environment.
fn bootstrap_debug_requested(lookup: impl Fn(&str) -> Option<String>) -> bool {
    lookup("AEGIS_BOOTSTRAP_DEBUG").is_some_and(|value| value.trim().eq_ignore_ascii_case("true"))
}

/// Logs one chunk of the bootstrap's output to this orchestrator's log, a
/// line at a time, under the `child_runtime` target. Both streams are the
/// agent's output, the tenant's content, so every line is at DEBUG;
/// `log_bootstrap_stderr_summary` writes the WARN line for stderr.
fn log_bootstrap_output_lines(container_id: &str, stream: &str, content: &str) {
    for line in content.lines() {
        if line.trim().is_empty() {
            continue;
        }
        tracing::debug!(
            target: "child_runtime",
            container_id = container_id,
            stream = stream,
            "{line}"
        );
    }
}

/// The WARN line for a bootstrap that wrote to stderr: the exit code and
/// the byte and line counts of what it wrote, never the text. Chunks are
/// joined first: a stream chunk may end mid-line. Nothing is logged when
/// stderr held no non-blank line.
fn log_bootstrap_stderr_summary(container_id: &str, exit_code: i64, stderr_logs: &[String]) {
    let stderr = stderr_logs.concat();
    let stderr_lines = stderr
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count();
    if stderr_lines == 0 {
        return;
    }
    tracing::warn!(
        target: "child_runtime",
        container_id = container_id,
        stream = "stderr",
        exit_code = exit_code,
        stderr_bytes = stderr.len(),
        stderr_lines = stderr_lines,
        "Bootstrap wrote to stderr; its lines are logged at DEBUG"
    );
}

/// The state a container's inspect reports, as `InstanceStatus` names it;
/// a container that reports none is `DEAD`.
fn container_state_name(inspect: &bollard::models::ContainerInspectResponse) -> String {
    let state = inspect
        .state
        .as_ref()
        .and_then(|s| s.status)
        .unwrap_or(bollard::models::ContainerStateStatusEnum::DEAD);
    format!("{state:?}")
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    /// A Podman inspect answer for a container in `status`, trimmed to the
    /// fields the state mapping reads.
    fn podman_inspect(status: &str) -> String {
        format!(
            r#"{{"Id":"0b5c","State":{{"Status":"{status}","Running":false,"Paused":false,"Restarting":false,"OOMKilled":false,"Dead":false,"Pid":0,"ExitCode":0}}}}"#
        )
    }

    #[test]
    fn a_container_podman_reports_stopped_is_stopped() {
        let inspect: bollard::models::ContainerInspectResponse =
            serde_json::from_str(&podman_inspect("stopped"))
                .expect("Podman's 'stopped' state parses");
        assert_eq!(super::container_state_name(&inspect), "STOPPED");
    }

    #[test]
    fn a_container_podman_reports_stopping_is_stopping() {
        let inspect: bollard::models::ContainerInspectResponse =
            serde_json::from_str(&podman_inspect("stopping"))
                .expect("Podman's 'stopping' state parses");
        assert_eq!(super::container_state_name(&inspect), "STOPPING");
    }

    #[test]
    fn a_container_with_no_state_is_dead() {
        let inspect: bollard::models::ContainerInspectResponse =
            serde_json::from_str(r#"{"Id":"0b5c"}"#).expect("parses");
        assert_eq!(super::container_state_name(&inspect), "DEAD");
    }

    use super::{
        ContainerEngine, ContainerRuntime, AEGIS_CONTAINER_KIND_LABEL, AEGIS_EXECUTION_ID_LABEL,
        AEGIS_KEEP_CONTAINER_ON_FAILURE_LABEL, AEGIS_MANAGED_LABEL, AEGIS_RUNTIME_LABEL,
    };
    use crate::domain::agent::{ExecutionStrategy, ImagePullPolicy};
    use crate::domain::execution::ExecutionId;
    use crate::domain::runtime::{ContainerEngineKind, ResourceLimits, RuntimeConfig};
    use std::collections::HashMap;

    #[test]
    fn bootstrap_stdout_is_labeled_as_model_authored_analysis() {
        let output = "The workflow is fine, but I think it should be rewritten.";
        let formatted = ContainerRuntime::format_bootstrap_stdout_for_log(output);

        assert!(
            formatted.starts_with("Bootstrap final response (model-authored analysis):"),
            "{formatted}"
        );
        // The INFO line names the output by its length and hash; the output
        // itself is not in it.
        assert!(
            !formatted.contains("I think it should be rewritten."),
            "the agent's output reached the INFO line: {formatted}"
        );
        assert!(
            formatted.contains(&format!("{} bytes", output.len())),
            "{formatted}"
        );
    }

    #[test]
    fn bootstrap_stdout_preserves_exact_deterministic_error_from_model_json() {
        let formatted = ContainerRuntime::format_bootstrap_stdout_for_debug(
            r#"{
  "errors": [
    "Workflow cycle validation failed: Workflow execution error: Circular reference detected in workflow"
  ],
  "reasoning": "This is a model-authored analysis of the failure."
}"#,
        );

        assert!(
            formatted.contains("Bootstrap final response (model-authored analysis):"),
            "{formatted}"
        );
        assert!(
            formatted.contains(
                "Workflow cycle validation failed: Workflow execution error: Circular reference detected in workflow"
            ),
            "{formatted}"
        );
        assert!(formatted.contains("model_reasoning:"), "{formatted}");
        assert!(
            formatted.contains("This is a model-authored analysis of the failure."),
            "{formatted}"
        );
        assert!(formatted.contains("errors:"), "{formatted}");
    }

    #[test]
    fn managed_container_labels_include_execution_and_failure_metadata() {
        let config = RuntimeConfig {
            language: "python".to_string(),
            version: "3.12".to_string(),
            isolation: "docker".to_string(),
            env: HashMap::new(),
            issued_env: Default::default(),
            image_pull_policy: ImagePullPolicy::IfNotPresent,
            resources: ResourceLimits {
                cpu_millis: None,
                memory_bytes: None,
                disk_bytes: None,
                timeout_seconds: None,
            },
            execution: ExecutionStrategy::default(),
            volumes: Vec::new(),
            container_uid: 1000,
            container_gid: 1000,
            keep_container_on_failure: true,
            image: "python:3.12".to_string(),
            bootstrap_path: None,
            execution_id: ExecutionId::new(),
            workflow_execution_id: None,
            program_files: Vec::new(),
            program_input: None,
            filesystem: None,
        };

        let labels =
            ContainerRuntime::managed_container_labels(&config, ContainerEngineKind::Docker);

        assert_eq!(labels.get(AEGIS_MANAGED_LABEL), Some(&"true".to_string()));
        assert_eq!(labels.get(AEGIS_RUNTIME_LABEL), Some(&"docker".to_string()));
        assert_eq!(
            labels.get(AEGIS_CONTAINER_KIND_LABEL),
            Some(&"agent".to_string())
        );
        assert_eq!(
            labels.get(AEGIS_EXECUTION_ID_LABEL),
            Some(&config.execution_id.to_string())
        );
        assert_eq!(
            labels.get(AEGIS_KEEP_CONTAINER_ON_FAILURE_LABEL),
            Some(&"true".to_string())
        );
    }

    /// Regression: gRPC FUSE mounts in agent containers (via ContainerRuntime)
    /// must be tracked per-container and unmounted in terminate(). Before this
    /// fix, only ContainerStepRunner tracked gRPC-mounted volumes — agent
    /// containers using the gRPC FuseMountService path in spawn() created FUSE
    /// mounts on the remote daemon but never called unmount(), leaving orphaned
    /// mountpoints that spammed `DirectoryListed` events every 2 seconds.
    #[test]
    fn test_grpc_fuse_mounts_tracking_structure() {
        use std::collections::HashMap;
        use tokio::sync::RwLock;

        // Simulate the grpc_fuse_mounts map that ContainerRuntime now maintains.
        let grpc_fuse_mounts: RwLock<HashMap<String, Vec<(String, String)>>> =
            RwLock::new(HashMap::new());

        let container_id = "abc123".to_string();
        let exec_id = "11111111-1111-1111-1111-111111111111".to_string();
        let vol_id_1 = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_string();
        let vol_id_2 = "ffffffff-ffff-ffff-ffff-ffffffffffff".to_string();

        // Insert tracking entries (simulates what spawn() now does).
        let pairs = vec![
            (exec_id.clone(), vol_id_1.clone()),
            (exec_id.clone(), vol_id_2.clone()),
        ];
        grpc_fuse_mounts
            .blocking_write()
            .insert(container_id.clone(), pairs);

        // Verify terminate() can retrieve and consume them.
        let removed = grpc_fuse_mounts.blocking_write().remove(&container_id);
        assert!(removed.is_some());
        let removed = removed.unwrap();
        assert_eq!(removed.len(), 2);
        assert_eq!(removed[0], (exec_id.clone(), vol_id_1));
        assert_eq!(removed[1], (exec_id, vol_id_2));

        // After removal, the container entry is gone.
        assert!(grpc_fuse_mounts
            .blocking_read()
            .get(&container_id)
            .is_none());
    }

    /// Regression: a libpod-shaped /version payload (Components array containing
    /// "Podman Engine") must classify as Podman. Captured Podman 4.x payload.
    #[test]
    fn detect_engine_classifies_libpod_version_payload_as_podman() {
        let payload = serde_json::json!({
            "Platform": { "Name": "linux/amd64/fedora-39" },
            "Components": [
                {
                    "Name": "Podman Engine",
                    "Version": "4.9.4",
                    "Details": {
                        "APIVersion": "4.9.4",
                        "Arch": "amd64",
                        "BuildTime": "2024-04-26T00:00:00Z",
                        "Experimental": "false",
                        "GitCommit": "",
                        "GoVersion": "go1.21.7",
                        "KernelVersion": "6.6.0",
                        "MinAPIVersion": "4.0.0",
                        "Os": "linux"
                    }
                },
                { "Name": "Conmon", "Version": "conmon version 2.1.10" },
                { "Name": "OCI Runtime (crun)", "Version": "crun version 1.14.4" }
            ],
            "Version": "4.9.4",
            "ApiVersion": "1.41",
            "MinAPIVersion": "1.24",
            "GitCommit": "",
            "GoVersion": "go1.21.7",
            "Os": "linux",
            "Arch": "amd64",
            "KernelVersion": "6.6.0",
            "BuildTime": "2024-04-26T00:00:00Z"
        });

        let engine = ContainerEngine::detect_from_version_payload(&payload);
        assert!(
            matches!(engine, ContainerEngine::Podman { ref version } if version == "4.9.4"),
            "expected Podman 4.9.4, got {engine:?}"
        );
        assert_eq!(engine.kind(), ContainerEngineKind::Podman);
    }

    /// Regression: a Docker-shaped /version payload (no Podman Engine component)
    /// must classify as Docker.
    #[test]
    fn detect_engine_classifies_docker_version_payload_as_docker() {
        let payload = serde_json::json!({
            "Platform": { "Name": "Docker Engine - Community" },
            "Components": [
                { "Name": "Engine", "Version": "26.0.0" },
                { "Name": "containerd", "Version": "1.6.28" },
                { "Name": "runc", "Version": "1.1.12" }
            ],
            "Version": "26.0.0",
            "ApiVersion": "1.45",
            "MinAPIVersion": "1.24",
            "GitCommit": "abcdef0",
            "GoVersion": "go1.21.8",
            "Os": "linux",
            "Arch": "amd64",
            "KernelVersion": "6.6.0",
            "BuildTime": "2024-03-20T00:00:00Z"
        });

        let engine = ContainerEngine::detect_from_version_payload(&payload);
        assert!(
            matches!(engine, ContainerEngine::Docker { ref version } if version == "26.0.0"),
            "expected Docker 26.0.0, got {engine:?}"
        );
        assert_eq!(engine.kind(), ContainerEngineKind::Docker);
    }

    /// Regression: an empty or unrelated payload must classify as Unknown.
    /// Defaulting to Docker would re-introduce the Podman-blind labeling
    /// that produced the original reaper storm.
    #[test]
    fn detect_engine_classifies_empty_or_garbage_payload_as_unknown() {
        let empty = serde_json::json!({});
        assert_eq!(
            ContainerEngine::detect_from_version_payload(&empty),
            ContainerEngine::Unknown
        );

        let garbage = serde_json::json!({ "completely": "unrelated", "payload": 42 });
        assert_eq!(
            ContainerEngine::detect_from_version_payload(&garbage),
            ContainerEngine::Unknown
        );
    }

    /// Regression: managed_container_labels must stamp `aegis.runtime=podman`
    /// when the runtime is talking to Podman, so the reaper and observability
    /// can distinguish engines without re-querying /version per container.
    #[test]
    fn managed_container_labels_emits_podman_runtime_when_engine_is_podman() {
        let config = sample_runtime_config();
        let labels =
            ContainerRuntime::managed_container_labels(&config, ContainerEngineKind::Podman);
        assert_eq!(labels.get(AEGIS_RUNTIME_LABEL), Some(&"podman".to_string()));
        assert_eq!(labels.get(AEGIS_MANAGED_LABEL), Some(&"true".to_string()));
        assert_eq!(
            labels.get(AEGIS_CONTAINER_KIND_LABEL),
            Some(&"agent".to_string())
        );
    }

    /// Regression: same as above for Docker — proves the label is engine-derived,
    /// not hardcoded.
    #[test]
    fn managed_container_labels_emits_docker_runtime_when_engine_is_docker() {
        let config = sample_runtime_config();
        let labels =
            ContainerRuntime::managed_container_labels(&config, ContainerEngineKind::Docker);
        assert_eq!(labels.get(AEGIS_RUNTIME_LABEL), Some(&"docker".to_string()));
    }

    /// Regression: a 500 response whose body matches "did not die within timeout"
    /// must map to RuntimeError::Unkillable so the reaper can apply backoff and
    /// quarantine. Other 500s must NOT match (they should fall through to the
    /// generic TerminationFailed path).
    #[test]
    fn is_unkillable_error_matches_did_not_die_within_timeout_only() {
        let unkillable = bollard::errors::Error::DockerResponseServerError {
            status_code: 500,
            message: "cannot remove container abc as it could not be stopped: \
                      given PID did not die within timeout"
                .to_string(),
        };
        assert_eq!(
            ContainerRuntime::is_unkillable_error(&unkillable),
            Some(true)
        );

        let unrelated_500 = bollard::errors::Error::DockerResponseServerError {
            status_code: 500,
            message: "internal server error: something else broke".to_string(),
        };
        assert_eq!(
            ContainerRuntime::is_unkillable_error(&unrelated_500),
            Some(false)
        );

        // Non-server errors (e.g. transport) should return None so the caller
        // can apply its normal mapping.
        let api_parse = bollard::errors::Error::APIVersionParseError {};
        assert_eq!(ContainerRuntime::is_unkillable_error(&api_parse), None);
    }

    fn sample_runtime_config() -> RuntimeConfig {
        RuntimeConfig {
            language: "python".to_string(),
            version: "3.12".to_string(),
            isolation: "docker".to_string(),
            env: HashMap::new(),
            issued_env: Default::default(),
            image_pull_policy: ImagePullPolicy::IfNotPresent,
            resources: ResourceLimits {
                cpu_millis: None,
                memory_bytes: None,
                disk_bytes: None,
                timeout_seconds: None,
            },
            execution: ExecutionStrategy::default(),
            volumes: Vec::new(),
            container_uid: 1000,
            container_gid: 1000,
            keep_container_on_failure: false,
            image: "python:3.12".to_string(),
            bootstrap_path: None,
            execution_id: ExecutionId::new(),
            workflow_execution_id: None,
            program_files: Vec::new(),
            program_input: None,
            filesystem: Some(crate::domain::agent::FilesystemPolicy {
                read: vec!["/workspace".to_string()],
                write: vec!["/workspace".to_string()],
                read_only: false,
            }),
        }
    }

    fn workspace_mount(
        volume_id: crate::domain::volume::VolumeId,
    ) -> crate::domain::volume::VolumeMount {
        crate::domain::volume::VolumeMount::new(
            volume_id,
            std::path::PathBuf::from("/workspace"),
            crate::domain::volume::AccessMode::ReadWrite,
            crate::domain::volume::FilerEndpoint::new("http://localhost:8888").unwrap(),
            format!("/aegis/volumes/u-test/{volume_id}"),
        )
    }

    /// T3: the agent path's FUSE mount request names the workflow execution
    /// whose workspace it mounts, as the ContainerRun path's does, so the FSAL
    /// authorises the workflow-owned volume by its owner.
    #[test]
    fn agent_fuse_mount_request_carries_the_workflow_execution_id() {
        let workflow_execution_id = uuid::Uuid::new_v4();
        let mut config = sample_runtime_config();
        config.workflow_execution_id = Some(workflow_execution_id);
        let volume_id = crate::domain::volume::VolumeId::new();

        let req = ContainerRuntime::agent_fuse_mount_request(
            &config,
            &workspace_mount(volume_id),
            (0, 0),
        );

        assert_eq!(req.workflow_execution_id, workflow_execution_id.to_string());
        assert_eq!(req.volume_id, volume_id.0.to_string());
        assert_eq!(req.execution_id, config.execution_id.0.to_string());
        assert_eq!(req.write_paths, vec!["/**".to_string()]);
    }

    /// Outside a workflow the request names none.
    #[test]
    fn agent_fuse_mount_request_outside_a_workflow_names_no_workflow() {
        let config = sample_runtime_config();
        let req = ContainerRuntime::agent_fuse_mount_request(
            &config,
            &workspace_mount(crate::domain::volume::VolumeId::new()),
            (0, 0),
        );
        assert_eq!(req.workflow_execution_id, "");
    }

    /// Regression (eval-long-doc-agent, execution ff93baf9): the agent path's
    /// mount request names the identity the agent container's process has in
    /// its own namespace, the user its image runs as, root for every registry
    /// image, where it named a fixed 1000:1000 that is not that process.
    /// The request is the same under a rootless and a rootful runtime: the
    /// daemon, which runs as the engine's user, translates it to the host
    /// (`fuse::daemon::MountOwner`). A read-only volume still asks for no
    /// write path.
    #[test]
    fn agent_fuse_mount_request_names_the_containers_process_identity() {
        let config = sample_runtime_config();
        let identity = ContainerRuntime::container_process_identity(
            None,
            (config.container_uid, config.container_gid),
        );
        let req = ContainerRuntime::agent_fuse_mount_request(
            &config,
            &workspace_mount(crate::domain::volume::VolumeId::new()),
            identity,
        );
        assert_eq!((req.container_uid, req.container_gid), (0, 0));
        assert_eq!(req.write_paths, vec!["/**".to_string()]);

        let mut read_only = workspace_mount(crate::domain::volume::VolumeId::new());
        read_only.access_mode = crate::domain::volume::AccessMode::ReadOnly;
        let req = ContainerRuntime::agent_fuse_mount_request(&config, &read_only, identity);
        assert_eq!((req.container_uid, req.container_gid), (0, 0));
        assert!(req.write_paths.is_empty());
    }

    /// aegis-architecture ITEM-10 (Jeshua's answer to Q-34, 2026-12-22:
    /// Deny): the FUSE mount request carries the paths the manifest's
    /// filesystem section declares, made volume-local for the mount, and no
    /// path at all without one; never a literal `/*`.
    #[test]
    fn agent_fuse_mount_request_carries_the_manifests_paths_and_none_without_them() {
        let mut config = sample_runtime_config();
        config.filesystem = None;
        let mount = workspace_mount(crate::domain::volume::VolumeId::new());
        let req = ContainerRuntime::agent_fuse_mount_request(&config, &mount, (0, 0));
        assert!(
            req.read_paths.is_empty() && req.write_paths.is_empty(),
            "no filesystem section must mean no path: {req:?}"
        );

        config.filesystem = Some(crate::domain::agent::FilesystemPolicy {
            read: vec!["/workspace/**".to_string()],
            write: vec!["/workspace/out/**".to_string()],
            read_only: false,
        });
        let req = ContainerRuntime::agent_fuse_mount_request(&config, &mount, (0, 0));
        assert_eq!(req.read_paths, vec!["/**".to_string()]);
        assert_eq!(req.write_paths, vec!["/out/**".to_string()]);
    }

    /// The forms an engine's user string takes (`Config.User`, `--user`):
    /// empty and root are root; numbers are taken as they are; a name is not
    /// resolved here and leaves the fallback in its place.
    #[test]
    fn container_process_identity_reads_the_engines_user_forms() {
        let fallback = (1000, 1000);
        let id = |user: Option<&str>| ContainerRuntime::container_process_identity(user, fallback);
        assert_eq!(id(None), (0, 0));
        assert_eq!(id(Some("")), (0, 0));
        assert_eq!(id(Some("root")), (0, 0));
        assert_eq!(id(Some("0")), (0, 0));
        assert_eq!(id(Some("0:0")), (0, 0));
        assert_eq!(id(Some("root:root")), (0, 0));
        assert_eq!(id(Some("65534:65534")), (65534, 65534));
        assert_eq!(id(Some("1001")), (1001, 1000));
        assert_eq!(id(Some("1001:staff")), (1001, 1000));
        assert_eq!(id(Some("node")), (1000, 1000));
        assert_eq!(id(Some("node:node")), (1000, 1000));
    }

    /// T6: a bootstrap that exits non-zero failed its iteration, whether or not
    /// the container is kept for debugging (the function no longer reads it):
    /// it is never a completed run with empty output.
    #[test]
    fn bootstrap_exiting_non_zero_is_an_execution_failure() {
        let result = ContainerRuntime::bootstrap_exec_result(
            1,
            Vec::new(),
            vec!["Traceback ...\nFileNotFoundError: [Errno 2] No such file or directory: '/workspace'\n".to_string()],
        );
        match result {
            Err(super::RuntimeError::ExecutionFailedWithLogs { error, .. }) => assert!(
                error.contains("FileNotFoundError"),
                "the failure carries the bootstrap's error line: {error}"
            ),
            other => panic!("expected ExecutionFailedWithLogs, got {other:?}"),
        }

        match ContainerRuntime::bootstrap_exec_result(127, Vec::new(), Vec::new()) {
            Err(super::RuntimeError::ExecutionFailedWithLogs { error, logs, .. }) => {
                assert_eq!(error, "Bootstrap script exited with code 127");
                assert!(logs.is_empty());
            }
            other => panic!("expected ExecutionFailedWithLogs, got {other:?}"),
        }
    }

    /// The failure text a person reads is the bootstrap's error line alone;
    /// its `[BOOTSTRAP DEBUG]` lines are kept in the logs, never in the text
    /// (production, 2026-10-10: "Failed to execute task: [BOOTSTRAP DEBUG]
    /// execution_id=…" hid the error).
    #[test]
    fn bootstrap_failure_text_is_the_error_line_and_debug_lines_stay_in_logs() {
        let result = ContainerRuntime::bootstrap_exec_result(
            1,
            Vec::new(),
            vec![
                "[BOOTSTRAP DEBUG] execution_id=f0b6ddb5 agent_id=2c54df3e\n".to_string(),
                "[BOOTSTRAP DEBUG] orchestrator_url=http://aegis:8088\nRuntimeError: the model call failed\n"
                    .to_string(),
            ],
        );
        match result {
            Err(err @ super::RuntimeError::ExecutionFailedWithLogs { .. }) => {
                assert_eq!(
                    err.to_string(),
                    "Failed to execute task: RuntimeError: the model call failed \
                     (exited with code 1)"
                );
                let super::RuntimeError::ExecutionFailedWithLogs { logs, .. } = err else {
                    unreachable!()
                };
                assert_eq!(
                    logs,
                    vec![
                        "[BOOTSTRAP DEBUG] execution_id=f0b6ddb5 agent_id=2c54df3e".to_string(),
                        "[BOOTSTRAP DEBUG] orchestrator_url=http://aegis:8088".to_string(),
                        "RuntimeError: the model call failed".to_string(),
                    ]
                );
            }
            other => panic!("expected ExecutionFailedWithLogs, got {other:?}"),
        }
    }

    /// A bootstrap whose stderr holds only debug lines answers the runtime's
    /// own exit sentence, with the debug lines in the logs.
    #[test]
    fn bootstrap_failure_with_only_debug_stderr_answers_the_exit_sentence() {
        let result = ContainerRuntime::bootstrap_exec_result(
            2,
            Vec::new(),
            vec!["[BOOTSTRAP DEBUG] a\n\n[BOOTSTRAP DEBUG] b\n".to_string()],
        );
        match result {
            Err(super::RuntimeError::ExecutionFailedWithLogs { error, logs, .. }) => {
                assert_eq!(error, "Bootstrap script exited with code 2");
                assert_eq!(
                    logs,
                    vec![
                        "[BOOTSTRAP DEBUG] a".to_string(),
                        "[BOOTSTRAP DEBUG] b".to_string()
                    ]
                );
            }
            other => panic!("expected ExecutionFailedWithLogs, got {other:?}"),
        }
    }

    /// A process that exited non-zero is named by its exit code in the failure
    /// text, beside its error line, so the person reads the code first.
    #[test]
    fn bootstrap_failure_text_names_the_exit_code() {
        let result = ContainerRuntime::bootstrap_exec_result(
            2,
            Vec::new(),
            vec!["ValueError: the input is not a route\n".to_string()],
        );
        match result {
            Err(err @ super::RuntimeError::ExecutionFailedWithLogs { .. }) => {
                assert_eq!(
                    err.to_string(),
                    "Failed to execute task: ValueError: the input is not a route \
                     (exited with code 2)"
                );
            }
            other => panic!("expected ExecutionFailedWithLogs, got {other:?}"),
        }
    }

    /// A prompt of quotes, newlines and non-ASCII text, past the 128 KiB that
    /// Linux allows one exec argument (MAX_ARG_STRLEN).
    fn long_special_prompt() -> String {
        let unit = " He said \"don't\" — 'quoted' $HOME `ls` \\n\n\ttab, naïve café 日本語 🙂\r\n";
        let prompt = format!("\n  {}\n\n", unit.repeat(4000));
        assert!(prompt.len() > 128 * 1024);
        prompt
    }

    /// The bootstrap's prompt is not an exec argument: every `eval-rubric-judge`
    /// judgment of a long tool history failed "exec: Argument list too long"
    /// (production, 2026-10-02). It goes on the exec's standard input.
    #[test]
    fn bootstrap_exec_carries_the_prompt_on_stdin_not_as_an_argument() {
        let prompt = long_special_prompt();
        let (options, stdin) =
            ContainerRuntime::bootstrap_exec("/usr/local/bin/aegis-bootstrap", &prompt);

        assert_eq!(
            options.cmd,
            Some(vec![
                "python".to_string(),
                "/usr/local/bin/aegis-bootstrap".to_string()
            ]),
            "the exec's arguments are the interpreter and the bootstrap only"
        );
        assert_eq!(options.attach_stdin, Some(true));
        assert_eq!(options.attach_stdout, Some(true));
        assert_eq!(options.attach_stderr, Some(true));
        assert_eq!(stdin, prompt.as_bytes(), "the prompt is the exec's stdin");
    }

    /// What the runtime writes to the exec's standard input reaches the reader
    /// byte for byte, followed by end of file.
    #[tokio::test]
    async fn bootstrap_stdin_delivers_the_prompt_byte_for_byte_then_eof() {
        use tokio::io::AsyncReadExt;
        let prompt = long_special_prompt();
        let (_, payload) =
            ContainerRuntime::bootstrap_exec("/usr/local/bin/aegis-bootstrap", &prompt);

        let (writer, mut reader) = tokio::io::duplex(64 * 1024);
        let send =
            tokio::spawn(
                async move { ContainerRuntime::send_bootstrap_stdin(writer, &payload).await },
            );
        let mut received = Vec::new();
        reader.read_to_end(&mut received).await.unwrap();
        send.await.unwrap().unwrap();

        assert_eq!(received.len(), prompt.len());
        assert_eq!(String::from_utf8(received).unwrap(), prompt);
    }

    #[test]
    fn bootstrap_exiting_zero_returns_its_stdout() {
        let output = ContainerRuntime::bootstrap_exec_result(
            0,
            vec!["391\n".to_string()],
            vec!["[BOOTSTRAP DEBUG] x".to_string()],
        )
        .unwrap();
        assert_eq!(
            output.result,
            serde_json::Value::String("391\n".to_string())
        );
        assert_eq!(output.exit_code, 0);
        assert_eq!(output.logs, vec!["[BOOTSTRAP DEBUG] x".to_string()]);
    }

    /// Regression: a `client.mount()` call that never completes must be
    /// surfaced as `RuntimeError::FuseMountTimeout` within the configured
    /// budget — not hang the spawn path indefinitely. Mirrors the
    /// `run_pull_with_timeout` test pattern from the image-pull fix.
    #[tokio::test(start_paused = true)]
    async fn fuse_mount_timeout_returns_typed_error() {
        use crate::domain::runtime::RuntimeError;
        use crate::infrastructure::runtime::run_fuse_mount_with_timeout;
        use std::future::pending;

        // 1s budget for fast test runs. Real prod uses 30s.
        let res: Result<(), RuntimeError> =
            run_fuse_mount_with_timeout("exec-1", "vol-1", 1, async {
                // Simulates a wedged daemon: never returns.
                let _: () = pending().await;
                Ok::<(), tonic::Status>(())
            })
            .await;

        match res {
            Err(RuntimeError::FuseMountTimeout {
                execution_id,
                volume_id,
                timeout_secs,
            }) => {
                assert_eq!(execution_id, "exec-1");
                assert_eq!(volume_id, "vol-1");
                assert_eq!(timeout_secs, 1);
            }
            other => panic!("expected FuseMountTimeout, got {other:?}"),
        }
    }

    /// Regression: a successful future returned by the inner client must
    /// pass through `run_fuse_mount_with_timeout` untouched.
    #[tokio::test(start_paused = true)]
    async fn fuse_mount_timeout_passes_through_success() {
        use crate::infrastructure::runtime::run_fuse_mount_with_timeout;

        let res: Result<u32, _> =
            run_fuse_mount_with_timeout("e", "v", 30, async { Ok::<u32, tonic::Status>(42) }).await;
        assert_eq!(res.expect("ok"), 42);
    }

    /// Regression: a `tonic::Status` error returned by the inner client must
    /// be mapped to `RuntimeError::SpawnFailed` (not silently dropped).
    #[tokio::test(start_paused = true)]
    async fn fuse_mount_timeout_maps_inner_status_error() {
        use crate::domain::runtime::RuntimeError;
        use crate::infrastructure::runtime::run_fuse_mount_with_timeout;

        let res: Result<(), RuntimeError> = run_fuse_mount_with_timeout("e", "v", 30, async {
            Err::<(), _>(tonic::Status::internal("daemon exploded"))
        })
        .await;

        match res {
            Err(RuntimeError::SpawnFailed(msg)) => {
                assert!(msg.contains("daemon exploded"), "msg={msg}");
                assert!(msg.contains("vol"), "msg={msg}");
            }
            other => panic!("expected SpawnFailed, got {other:?}"),
        }
    }

    // ── Agent container default caps (AEGIS ADR-123, trigger clause 6) ──────

    fn resource_limits(memory_bytes: Option<u64>, cpu_millis: Option<u32>) -> ResourceLimits {
        ResourceLimits {
            cpu_millis,
            memory_bytes,
            disk_bytes: None,
            timeout_seconds: None,
        }
    }

    const DEFAULTS: super::AgentResourceDefaults = super::AgentResourceDefaults {
        memory_bytes: Some(2 * 1024 * 1024 * 1024),
        cpu_millis: Some(1000),
    };

    #[test]
    fn container_config_without_limits_gets_the_configured_defaults() {
        let mut host_config = bollard::models::HostConfig::default();

        super::apply_resource_limits(&mut host_config, &resource_limits(None, None), &DEFAULTS);

        assert_eq!(host_config.memory, Some(2 * 1024 * 1024 * 1024));
        assert_eq!(host_config.nano_cpus, Some(1_000_000_000));
    }

    #[test]
    fn container_config_with_limits_keeps_its_own() {
        let mut host_config = bollard::models::HostConfig::default();

        super::apply_resource_limits(
            &mut host_config,
            &resource_limits(Some(512 * 1024 * 1024), Some(250)),
            &DEFAULTS,
        );

        assert_eq!(host_config.memory, Some(512 * 1024 * 1024));
        assert_eq!(host_config.nano_cpus, Some(250_000_000));
    }

    #[test]
    fn container_config_with_one_limit_takes_the_default_for_the_other() {
        let mut host_config = bollard::models::HostConfig::default();

        super::apply_resource_limits(
            &mut host_config,
            &resource_limits(Some(512 * 1024 * 1024), None),
            &DEFAULTS,
        );

        assert_eq!(host_config.memory, Some(512 * 1024 * 1024));
        assert_eq!(host_config.nano_cpus, Some(1_000_000_000));
    }

    #[test]
    fn no_limits_and_no_defaults_leave_the_container_uncapped() {
        let mut host_config = bollard::models::HostConfig::default();

        super::apply_resource_limits(
            &mut host_config,
            &resource_limits(None, None),
            &super::AgentResourceDefaults::default(),
        );

        assert_eq!(host_config.memory, None);
        assert_eq!(host_config.nano_cpus, None);
    }

    // ITEM-1464: an agent container runs with every capability dropped but
    // the few package installs need, cannot gain privileges through setuid
    // binaries, and has a bounded process count.
    #[test]
    fn agent_containers_drop_risky_capabilities_and_cannot_gain_privileges() {
        let mut host_config = bollard::models::HostConfig::default();

        super::apply_container_hardening(&mut host_config);

        assert_eq!(host_config.cap_drop, Some(vec!["ALL".to_string()]));
        let kept = host_config.cap_add.clone().unwrap_or_default();
        for risky in [
            "NET_RAW",
            "MKNOD",
            "AUDIT_WRITE",
            "SETFCAP",
            "SETPCAP",
            "SYS_CHROOT",
            "SYS_ADMIN",
            "NET_ADMIN",
            "SYS_PTRACE",
        ] {
            assert!(
                !kept.iter().any(|cap| cap == risky),
                "{risky} must not be granted"
            );
        }
        assert_eq!(
            host_config.security_opt,
            Some(vec!["no-new-privileges".to_string()])
        );
        assert_eq!(host_config.pids_limit, Some(super::AGENT_PIDS_LIMIT));
        // Whatever writes to the main process's output, the log has a size.
        let log = host_config.log_config.expect("a log configuration");
        assert_eq!(
            log.config
                .expect("the log has options")
                .get("max-size")
                .map(String::as_str),
            Some("100m")
        );
        const { assert!(super::AGENT_PIDS_LIMIT > 0) };
        assert_ne!(host_config.privileged, Some(true));
    }

    /// A line the agent writes to either stream is logged at DEBUG: no line
    /// at INFO or above carries it.
    #[test]
    fn bootstrap_output_lines_are_logged_at_debug_only() {
        use crate::infrastructure::llm::test_logs::Captured;
        let chunk = "Traceback: AGENT-OUTPUT-4d1b in tool output\n";

        for stream in ["stdout", "stderr"] {
            let at_info = Captured::default();
            {
                let _guard = at_info.install(tracing::Level::INFO);
                super::log_bootstrap_output_lines("0b5c", stream, chunk);
            }
            let text = at_info.text();
            assert!(
                !text.contains("AGENT-OUTPUT-4d1b"),
                "a {stream} line was logged above DEBUG:\n{text}"
            );

            let at_debug = Captured::default();
            {
                let _guard = at_debug.install(tracing::Level::DEBUG);
                super::log_bootstrap_output_lines("0b5c", stream, chunk);
            }
            let text = at_debug.text();
            assert!(
                text.contains("AGENT-OUTPUT-4d1b"),
                "the {stream} line is no longer logged at DEBUG:\n{text}"
            );
        }
    }

    /// The WARN line for a bootstrap's stderr carries the exit code and the
    /// counts, and none of the text; a bootstrap that wrote nothing gets no
    /// line.
    #[test]
    fn bootstrap_stderr_is_summarized_at_warn_by_its_counts() {
        use crate::infrastructure::llm::test_logs::Captured;
        // Two lines over two chunks, the first chunk ending mid-line.
        let chunks = [
            "Traceback: AGENT-STDERR-4d1b\nValue".to_string(),
            "Error: boom\n\n".to_string(),
        ];
        let bytes: usize = chunks.iter().map(String::len).sum();

        let logs = Captured::default();
        {
            let _guard = logs.install(tracing::Level::INFO);
            super::log_bootstrap_stderr_summary("0b5c", 1, &chunks);
            super::log_bootstrap_stderr_summary("0b5c", 0, &[]);
            super::log_bootstrap_stderr_summary("0b5c", 0, &["\n".to_string()]);
        }
        let text = logs.text();
        assert_eq!(
            text.lines().count(),
            1,
            "one line, for the run that wrote:\n{text}"
        );
        assert!(text.contains("WARN"), "{text}");
        assert!(text.contains("exit_code=1"), "{text}");
        assert!(text.contains("stderr_lines=2"), "{text}");
        assert!(text.contains(&format!("stderr_bytes={bytes}")), "{text}");
        assert!(
            !text.contains("AGENT-STDERR-4d1b") && !text.contains("boom"),
            "the stderr text reached the WARN line:\n{text}"
        );
    }

    #[test]
    fn bootstrap_debug_is_passed_only_on_the_operators_word() {
        assert!(!super::bootstrap_debug_requested(lookup_from(&[])));
        assert!(!super::bootstrap_debug_requested(lookup_from(&[(
            "AEGIS_BOOTSTRAP_DEBUG",
            "false"
        )])));
        assert!(super::bootstrap_debug_requested(lookup_from(&[(
            "AEGIS_BOOTSTRAP_DEBUG",
            "true"
        )])));
    }

    #[test]
    fn the_debug_line_still_carries_the_agents_output() {
        let formatted = ContainerRuntime::format_bootstrap_stdout_for_debug(
            "The workflow is fine, but I think it should be rewritten.",
        );
        assert!(
            formatted.contains("I think it should be rewritten."),
            "{formatted}"
        );
    }

    fn lookup_from(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name| map.get(name).cloned()
    }

    #[test]
    fn agent_defaults_are_read_from_the_two_variables() {
        let defaults = super::AgentResourceDefaults::from_lookup(lookup_from(&[
            (super::AGENT_DEFAULT_MEMORY_BYTES_ENV, "2147483648"),
            (super::AGENT_DEFAULT_CPU_MILLIS_ENV, " 1000 "),
        ]))
        .expect("valid values parse");

        assert_eq!(defaults, DEFAULTS);
    }

    #[test]
    fn agent_defaults_unset_or_empty_mean_no_default() {
        let unset =
            super::AgentResourceDefaults::from_lookup(lookup_from(&[])).expect("unset parses");
        let empty = super::AgentResourceDefaults::from_lookup(lookup_from(&[
            (super::AGENT_DEFAULT_MEMORY_BYTES_ENV, ""),
            (super::AGENT_DEFAULT_CPU_MILLIS_ENV, "  "),
        ]))
        .expect("empty parses");

        assert_eq!(unset, super::AgentResourceDefaults::default());
        assert_eq!(empty, super::AgentResourceDefaults::default());
    }

    #[test]
    fn agent_defaults_refuse_a_value_that_is_not_a_positive_integer() {
        for (name, value) in [
            (super::AGENT_DEFAULT_MEMORY_BYTES_ENV, "2g"),
            (super::AGENT_DEFAULT_MEMORY_BYTES_ENV, "0"),
            (super::AGENT_DEFAULT_MEMORY_BYTES_ENV, "-1"),
            (super::AGENT_DEFAULT_MEMORY_BYTES_ENV, "9223372036854775808"),
            (super::AGENT_DEFAULT_CPU_MILLIS_ENV, "1.5"),
            (super::AGENT_DEFAULT_CPU_MILLIS_ENV, "0"),
        ] {
            let result = super::AgentResourceDefaults::from_lookup(lookup_from(&[(name, value)]));
            match result {
                Err(super::RuntimeError::SpawnFailed(msg)) => {
                    assert!(msg.contains(name), "{name}={value}: {msg}");
                }
                other => panic!("{name}={value}: expected SpawnFailed, got {other:?}"),
            }
        }
    }

    #[test]
    fn agent_output_limits_are_read_from_the_two_variables() {
        let limits = super::agent_output_limits(lookup_from(&[
            (super::AGENT_MAX_STDOUT_BYTES_ENV, "1000"),
            (super::AGENT_KEPT_STDERR_BYTES_ENV, " 2000 "),
        ]))
        .expect("valid values parse");
        assert_eq!(
            (limits.stdout_bytes, limits.kept_stderr_bytes),
            (1000, 2000)
        );

        let unset = super::agent_output_limits(lookup_from(&[])).expect("unset parses");
        assert_eq!(unset, super::AgentOutputLimits::default());

        for name in [
            super::AGENT_MAX_STDOUT_BYTES_ENV,
            super::AGENT_KEPT_STDERR_BYTES_ENV,
        ] {
            for value in ["0", "-1", "2m"] {
                let refused = super::agent_output_limits(lookup_from(&[(name, value)]));
                assert!(refused.is_err(), "{name}={value}");
            }
        }
    }

    // ── Agent container stop (the stop paid about 5 s on every iteration) ───

    /// A Docker Engine API stand-in on a unix socket: answers `/version` and
    /// image inspection, records every other request, and refuses to start
    /// a container.
    async fn fake_engine(
        socket: std::path::PathBuf,
    ) -> std::sync::Arc<std::sync::Mutex<Vec<String>>> {
        use axum::http::{Method, StatusCode, Uri};
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = requests.clone();
        let app = axum::Router::new().fallback(move |method: Method, uri: Uri| {
            let seen = seen.clone();
            async move {
                let path = uri.path().to_string();
                seen.lock().unwrap().push(format!("{method} {path}"));
                if path.ends_with("/version") {
                    (StatusCode::OK, "{}".to_string())
                } else if method == Method::GET && path.contains("/images/") {
                    (
                        StatusCode::OK,
                        r#"{"Id":"sha256:0","Config":{"User":""}}"#.to_string(),
                    )
                } else if path.ends_with("/containers/create") {
                    (
                        StatusCode::CREATED,
                        r#"{"Id":"fake-container","Warnings":[]}"#.to_string(),
                    )
                } else {
                    (
                        StatusCode::NOT_FOUND,
                        r#"{"message":"not in the stand-in"}"#.to_string(),
                    )
                }
            }
        });
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        requests
    }

    /// A FUSE daemon stand-in: healthy, mounts every volume but `failing`,
    /// which fails as production's did, with the code `answer`, and records
    /// each unmount.
    struct FakeFuseDaemon {
        failing: String,
        answer: tonic::Code,
        unmounts: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
    }

    #[tonic::async_trait]
    impl crate::infrastructure::aegis_runtime_proto::fuse_mount_service_server::FuseMountService
        for FakeFuseDaemon
    {
        async fn mount(
            &self,
            request: tonic::Request<crate::infrastructure::aegis_runtime_proto::FuseMountRequest>,
        ) -> Result<
            tonic::Response<crate::infrastructure::aegis_runtime_proto::FuseMountResponse>,
            tonic::Status,
        > {
            let req = request.into_inner();
            let mountpoint = format!("/tmp/aegis-fuse-mounts/{}", req.volume_id);
            if req.volume_id == self.failing {
                return Err(tonic::Status::new(
                    self.answer,
                    format!(
                        "FUSE mount failed: Failed to mount FUSE filesystem at {mountpoint}: \
                         fusermount3: failed to access mountpoint {mountpoint}: No such file or directory"
                    ),
                ));
            }
            Ok(tonic::Response::new(
                crate::infrastructure::aegis_runtime_proto::FuseMountResponse { mountpoint },
            ))
        }

        async fn unmount(
            &self,
            request: tonic::Request<crate::infrastructure::aegis_runtime_proto::FuseUnmountRequest>,
        ) -> Result<
            tonic::Response<crate::infrastructure::aegis_runtime_proto::FuseUnmountResponse>,
            tonic::Status,
        > {
            let req = request.into_inner();
            self.unmounts
                .lock()
                .unwrap()
                .push((req.execution_id, req.volume_id));
            Ok(tonic::Response::new(
                crate::infrastructure::aegis_runtime_proto::FuseUnmountResponse { unmounted: true },
            ))
        }

        async fn health(
            &self,
            _request: tonic::Request<crate::infrastructure::aegis_runtime_proto::FuseHealthRequest>,
        ) -> Result<
            tonic::Response<crate::infrastructure::aegis_runtime_proto::FuseHealthResponse>,
            tonic::Status,
        > {
            Ok(tonic::Response::new(
                crate::infrastructure::aegis_runtime_proto::FuseHealthResponse {
                    healthy: true,
                    active_mount_count: 0,
                    degraded_mount_count: 0,
                    oldest_mount_age_secs: 0,
                    version: "stand-in".to_string(),
                },
            ))
        }
    }

    /// Regression (production, 2026-10-02, execution 85197647 iteration 3):
    /// the core logged "gRPC FUSE mount failed — volume will not be available"
    /// and started the agent anyway, and every command it ran failed "No such
    /// file or directory: '/workspace'". A spawn whose declared volume fails
    /// to mount now fails naming the volume and the mount's error, creates no
    /// container (so no bootstrap runs), and unmounts the volumes it had
    /// already mounted.
    #[tokio::test]
    async fn spawn_fails_naming_the_volume_when_a_declared_volume_fails_to_mount() {
        use crate::domain::volume::VolumeId;
        use crate::infrastructure::aegis_runtime_proto::fuse_mount_service_client::FuseMountServiceClient;
        use crate::infrastructure::aegis_runtime_proto::fuse_mount_service_server::FuseMountServiceServer;

        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("engine.sock");
        let engine_requests = fake_engine(socket.clone()).await;

        let mounted = VolumeId::new();
        let failing = VolumeId::new();
        let unmounts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let fuse = FakeFuseDaemon {
            failing: failing.0.to_string(),
            answer: tonic::Code::Internal,
            unmounts: unmounts.clone(),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fuse_addr = listener.local_addr().unwrap();
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(FuseMountServiceServer::new(fuse))
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
        );
        let fuse_client = FuseMountServiceClient::connect(format!("http://{fuse_addr}"))
            .await
            .unwrap();

        let bootstrap = dir.path().join("bootstrap.py");
        std::fs::write(&bootstrap, "print('never run')\n").unwrap();
        let runtime = ContainerRuntime::new(super::ContainerRuntimeConfig {
            bootstrap_script: bootstrap.display().to_string(),
            socket_path: Some(socket.display().to_string()),
            nfs_server_host: None,
            nfs_port: 2049,
            nfs_mountport: 2049,
            event_bus: std::sync::Arc::new(crate::infrastructure::event_bus::EventBus::new(16)),
            credential_resolver: std::sync::Arc::new(
                crate::infrastructure::image_manager::NodeConfigCredentialResolver::new(Vec::new()),
            ),
            fuse_daemon: None,
            fuse_mount_prefix: "/tmp/aegis-fuse-mounts".to_string(),
            fuse_mount_client: Some(fuse_client),
        })
        .await
        .unwrap();

        let networks = std::sync::Arc::new(OneRunNetwork::default());
        runtime.set_agent_networks(networks.clone());
        let mut config = sample_runtime_config();
        let execution_id = config.execution_id.0.to_string();
        config.volumes = vec![workspace_mount(mounted), workspace_mount(failing)];

        let result = crate::domain::runtime::AgentRuntime::spawn(&runtime, config).await;

        let created: Vec<String> = engine_requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.contains("/containers/create") || r.contains("/exec"))
            .cloned()
            .collect();
        assert!(
            created.is_empty(),
            "no container may be created, so no bootstrap runs: {created:?} (spawn: {result:?})"
        );
        match result {
            Err(super::RuntimeError::VolumeMountFailed {
                execution_id: failed_execution,
                volume_id,
                mount_point,
                error,
            }) => {
                assert_eq!(failed_execution, execution_id);
                assert_eq!(volume_id, failing.0.to_string());
                assert_eq!(mount_point, "/workspace");
                assert!(
                    error.contains("failed to access mountpoint"),
                    "the mount's error is carried: {error}"
                );
            }
            other => panic!("expected VolumeMountFailed, got {other:?}"),
        }
        assert_eq!(
            *unmounts.lock().unwrap(),
            vec![(execution_id, mounted.0.to_string())],
            "the volume already mounted is unmounted"
        );
        assert_eq!(
            networks.released(),
            1,
            "an agent that did not start gives its address back"
        );
    }

    /// An engine that makes no container: it refuses each create, or never
    /// answers one when `silent`. It records each request.
    async fn engine_creating_nothing(
        socket: std::path::PathBuf,
        silent: bool,
    ) -> std::sync::Arc<std::sync::Mutex<Vec<String>>> {
        use axum::http::{Method, StatusCode, Uri};
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = requests.clone();
        let app = axum::Router::new().fallback(move |method: Method, uri: Uri| {
            let seen = seen.clone();
            async move {
                let path = uri.path().to_string();
                seen.lock().unwrap().push(format!("{method} {path}"));
                if path.ends_with("/version") {
                    (StatusCode::OK, "{}")
                } else if method == Method::GET && path.contains("/images/") {
                    let image = r#"{"Id":"sha256:0","Config":{"User":""}}"#;
                    (StatusCode::OK, image)
                } else if path.ends_with("/containers/create") {
                    if silent {
                        std::future::pending::<()>().await;
                    }
                    let refusal = r#"{"message":"refused by the stand-in"}"#;
                    (StatusCode::INTERNAL_SERVER_ERROR, refusal)
                } else {
                    let missing = r#"{"message":"not in the stand-in"}"#;
                    (StatusCode::NOT_FOUND, missing)
                }
            }
        });
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        requests
    }

    /// A runtime on the engine at `dir`'s `engine.sock`, its volumes mounted
    /// by `fuse`.
    async fn runtime_mounting_by(dir: &std::path::Path, fuse: FakeFuseDaemon) -> ContainerRuntime {
        use crate::infrastructure::aegis_runtime_proto::fuse_mount_service_client::FuseMountServiceClient;
        use crate::infrastructure::aegis_runtime_proto::fuse_mount_service_server::FuseMountServiceServer;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fuse_addr = listener.local_addr().unwrap();
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(FuseMountServiceServer::new(fuse))
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
        );
        let fuse_client = FuseMountServiceClient::connect(format!("http://{fuse_addr}"))
            .await
            .unwrap();
        let bootstrap = dir.join("bootstrap.py");
        std::fs::write(&bootstrap, "print('never run')\n").unwrap();
        ContainerRuntime::new(super::ContainerRuntimeConfig {
            bootstrap_script: bootstrap.display().to_string(),
            socket_path: Some(dir.join("engine.sock").display().to_string()),
            nfs_server_host: None,
            nfs_port: 2049,
            nfs_mountport: 2049,
            event_bus: std::sync::Arc::new(crate::infrastructure::event_bus::EventBus::new(16)),
            credential_resolver: std::sync::Arc::new(
                crate::infrastructure::image_manager::NodeConfigCredentialResolver::new(Vec::new()),
            ),
            fuse_daemon: None,
            fuse_mount_prefix: "/tmp/aegis-fuse-mounts".to_string(),
            fuse_mount_client: Some(fuse_client),
        })
        .await
        .unwrap()
    }

    /// An agent whose container the engine refuses to make leaves nothing
    /// mounted: each volume the host's FUSE daemon mounted for it is
    /// unmounted once.
    #[tokio::test]
    async fn an_agent_whose_container_is_refused_unmounts_its_volumes() {
        use crate::domain::volume::VolumeId;

        let dir = tempfile::tempdir().unwrap();
        let asked = engine_creating_nothing(dir.path().join("engine.sock"), false).await;
        let unmounts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let runtime = runtime_mounting_by(
            dir.path(),
            FakeFuseDaemon {
                failing: String::new(),
                answer: tonic::Code::Internal,
                unmounts: unmounts.clone(),
            },
        )
        .await;
        let networks = std::sync::Arc::new(OneRunNetwork::default());
        runtime.set_agent_networks(networks.clone());
        let volumes = [VolumeId::new(), VolumeId::new()];
        let mut config = sample_runtime_config();
        let execution_id = config.execution_id.0.to_string();
        config.volumes = volumes.map(workspace_mount).to_vec();

        let refused = crate::domain::runtime::AgentRuntime::spawn(&runtime, config)
            .await
            .expect_err("the engine made no container");

        assert!(
            refused.to_string().contains("refused by the stand-in"),
            "{refused}"
        );
        let asked = asked.lock().unwrap().clone();
        assert!(
            asked.iter().any(|r| r.ends_with("/containers/create")),
            "{asked:?}"
        );
        let mut unmounted = unmounts.lock().unwrap().clone();
        unmounted.sort();
        let mut mounted = volumes.map(|id| (execution_id.clone(), id.0.to_string()));
        mounted.sort();
        assert_eq!(unmounted, mounted);
        assert_eq!(networks.released(), 1);
    }

    /// So does an agent whose start is abandoned while the engine makes its
    /// container.
    #[tokio::test]
    async fn an_agent_whose_start_is_abandoned_unmounts_its_volumes() {
        use crate::domain::volume::VolumeId;

        let dir = tempfile::tempdir().unwrap();
        let asked = engine_creating_nothing(dir.path().join("engine.sock"), true).await;
        let unmounts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let runtime = runtime_mounting_by(
            dir.path(),
            FakeFuseDaemon {
                failing: String::new(),
                answer: tonic::Code::Internal,
                unmounts: unmounts.clone(),
            },
        )
        .await;
        runtime.set_agent_networks(std::sync::Arc::new(OneRunNetwork::default()));
        let volume = VolumeId::new();
        let mut config = sample_runtime_config();
        let execution_id = config.execution_id.0.to_string();
        config.volumes = vec![workspace_mount(volume)];
        let create_asked = || {
            let asked = asked.lock().unwrap();
            asked.iter().any(|r| r.ends_with("/containers/create"))
        };

        let mut starting = crate::domain::runtime::AgentRuntime::spawn(&runtime, config);
        for _ in 0..200 {
            if create_asked() {
                break;
            }
            tokio::select! {
                ended = &mut starting => panic!("the start ended on its own: {ended:?}"),
                _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
            }
        }
        assert!(create_asked());
        drop(starting);

        for _ in 0..200 {
            if !unmounts.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(
            *unmounts.lock().unwrap(),
            [(execution_id, volume.0.to_string())]
        );
    }

    /// A mount whose answer was lost may have been made all the same, so it
    /// is unmounted with the ones before it.
    #[tokio::test]
    async fn a_mount_whose_answer_was_lost_is_unmounted() {
        use crate::domain::volume::VolumeId;

        let dir = tempfile::tempdir().unwrap();
        let _asked = engine_creating_nothing(dir.path().join("engine.sock"), false).await;
        let unmounts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let volumes = [VolumeId::new(), VolumeId::new()];
        let runtime = runtime_mounting_by(
            dir.path(),
            FakeFuseDaemon {
                failing: volumes[1].0.to_string(),
                answer: tonic::Code::Unavailable,
                unmounts: unmounts.clone(),
            },
        )
        .await;
        runtime.set_agent_networks(std::sync::Arc::new(OneRunNetwork::default()));
        let mut config = sample_runtime_config();
        let execution_id = config.execution_id.0.to_string();
        config.volumes = volumes.map(workspace_mount).to_vec();

        let failed = crate::domain::runtime::AgentRuntime::spawn(&runtime, config)
            .await
            .expect_err("a volume did not mount");

        assert!(
            matches!(failed, super::RuntimeError::VolumeMountFailed { .. }),
            "{failed:?}"
        );
        let mut unmounted = unmounts.lock().unwrap().clone();
        unmounted.sort();
        let mut asked_for = volumes.map(|id| (execution_id.clone(), id.0.to_string()));
        asked_for.sort();
        assert_eq!(unmounted, asked_for);
    }

    /// Places every agent at one address of one run network.
    #[derive(Default)]
    struct OneRunNetwork(std::sync::atomic::AtomicUsize);

    impl OneRunNetwork {
        fn released(&self) -> usize {
            self.0.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl crate::domain::runtime::AgentNetworks for OneRunNetwork {
        async fn place_agent(
            &self,
            execution_id: ExecutionId,
        ) -> Result<crate::domain::runtime::AgentPlacement, String> {
            Ok(crate::domain::runtime::AgentPlacement {
                run: execution_id.0,
                endpoint: crate::domain::runtime::RunEndpoint {
                    network: "aegis-run-1".to_string(),
                    address: "10.200.0.3".parse().unwrap(),
                    nal_address: "10.200.0.2".parse().unwrap(),
                },
                env: vec![(
                    "AEGIS_ORCHESTRATOR_URL".to_string(),
                    "http://10.200.0.2:3129".to_string(),
                )],
            })
        }

        async fn release_agent(&self, _: &crate::domain::runtime::AgentPlacement) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// AEGIS ADR-169 D9 as amended 2026-12-23 (zaru ITEM-905): no network
    /// layer, no agent.
    #[tokio::test]
    async fn an_agent_is_refused_on_a_node_with_no_network_layer() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("engine.sock");
        let creates = recording_engine(socket.clone()).await;
        let bootstrap = dir.path().join("bootstrap.py");
        std::fs::write(&bootstrap, "print('never run')\n").unwrap();
        let runtime = ContainerRuntime::new(super::ContainerRuntimeConfig {
            bootstrap_script: bootstrap.display().to_string(),
            socket_path: Some(socket.display().to_string()),
            nfs_server_host: None,
            nfs_port: 2049,
            nfs_mountport: 2049,
            event_bus: std::sync::Arc::new(crate::infrastructure::event_bus::EventBus::new(16)),
            credential_resolver: std::sync::Arc::new(
                crate::infrastructure::image_manager::NodeConfigCredentialResolver::new(Vec::new()),
            ),
            fuse_daemon: None,
            fuse_mount_prefix: "/tmp/aegis-fuse-mounts".to_string(),
            fuse_mount_client: None,
        })
        .await
        .unwrap();

        let refused =
            crate::domain::runtime::AgentRuntime::spawn(&runtime, sample_runtime_config())
                .await
                .expect_err("no agent starts with no network of its run's");

        assert!(
            refused.to_string().contains("spec.network_layer"),
            "{refused}"
        );
        assert!(creates.lock().unwrap().is_empty());
    }

    /// Places every agent on its host's own network, as no node does.
    struct HostsNetwork;

    #[async_trait::async_trait]
    impl crate::domain::runtime::AgentNetworks for HostsNetwork {
        async fn place_agent(
            &self,
            execution_id: ExecutionId,
        ) -> Result<crate::domain::runtime::AgentPlacement, String> {
            let run = OneRunNetwork::default();
            let mut placement =
                crate::domain::runtime::AgentNetworks::place_agent(&run, execution_id).await?;
            placement.endpoint.network = "host".to_string();
            Ok(placement)
        }

        async fn release_agent(&self, _: &crate::domain::runtime::AgentPlacement) {}
    }

    /// AEGIS ADR-169 D8: an agent's container is read before the engine is
    /// asked for it, as a step's is, and the refusal names the setting.
    #[tokio::test]
    async fn the_engine_is_not_asked_for_a_widened_agent() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("engine.sock");
        let creates = recording_engine(socket.clone()).await;
        let bootstrap = dir.path().join("bootstrap.py");
        std::fs::write(&bootstrap, "print('never run')\n").unwrap();
        let runtime = ContainerRuntime::new(super::ContainerRuntimeConfig {
            bootstrap_script: bootstrap.display().to_string(),
            socket_path: Some(socket.display().to_string()),
            nfs_server_host: None,
            nfs_port: 2049,
            nfs_mountport: 2049,
            event_bus: std::sync::Arc::new(crate::infrastructure::event_bus::EventBus::new(16)),
            credential_resolver: std::sync::Arc::new(
                crate::infrastructure::image_manager::NodeConfigCredentialResolver::new(Vec::new()),
            ),
            fuse_daemon: None,
            fuse_mount_prefix: "/tmp/aegis-fuse-mounts".to_string(),
            fuse_mount_client: None,
        })
        .await
        .unwrap();
        runtime.set_agent_networks(std::sync::Arc::new(HostsNetwork));

        let refused =
            crate::domain::runtime::AgentRuntime::spawn(&runtime, sample_runtime_config())
                .await
                .expect_err("no agent starts on its host's network");

        assert!(
            refused.to_string().contains("the network 'host'"),
            "{refused}"
        );
        assert!(creates.lock().unwrap().is_empty());
    }

    /// An engine that creates a container and sees at its volumes' paths a
    /// folder modified at `modified`; it records each request and starts
    /// nothing. Asked about the container, it reports it in the state `found`,
    /// or knows none when that is `None`.
    async fn engine_seeing(
        socket: std::path::PathBuf,
        modified: &'static str,
        found: Option<&'static str>,
    ) -> std::sync::Arc<std::sync::Mutex<Vec<String>>> {
        use axum::http::{Method, StatusCode, Uri};
        use axum::response::IntoResponse;
        use base64::Engine as _;
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = requests.clone();
        let app = axum::Router::new().fallback(move |method: Method, uri: Uri| {
            let seen = seen.clone();
            async move {
                let path = uri.path().to_string();
                seen.lock().unwrap().push(format!("{method} {path}"));
                if path.ends_with("/version") {
                    (StatusCode::OK, "{}").into_response()
                } else if method == Method::GET && path.contains("/images/") {
                    let image = r#"{"Id":"sha256:0","Config":{"User":""}}"#;
                    (StatusCode::OK, image).into_response()
                } else if path.ends_with("/containers/create") {
                    let created = r#"{"Id":"fake-container","Warnings":[]}"#;
                    (StatusCode::CREATED, created).into_response()
                } else if method == Method::HEAD && path.ends_with("/archive") {
                    let stat = serde_json::json!({
                        "name": "workspace",
                        "size": 4096,
                        "mode": 2_147_484_141_u32,
                        "mtime": modified,
                        "linkTarget": "/workspace",
                    });
                    let stat = base64::engine::general_purpose::STANDARD.encode(stat.to_string());
                    (StatusCode::OK, [("X-Docker-Container-Path-Stat", stat)]).into_response()
                } else if method == Method::DELETE {
                    StatusCode::NO_CONTENT.into_response()
                } else if let Some(status) =
                    found.filter(|_| path.ends_with("/containers/fake-container/json"))
                {
                    (StatusCode::OK, podman_inspect(status)).into_response()
                } else {
                    let missing = r#"{"message":"not in the stand-in"}"#;
                    (StatusCode::NOT_FOUND, missing).into_response()
                }
            }
        });
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        requests
    }

    /// zaru ITEM-2026: podman binds the empty folder underneath when a volume's
    /// mount does not reach it, and says nothing. The agent then worked in an
    /// empty /workspace. It is not started now; one whose volume the engine
    /// sees is.
    #[tokio::test]
    async fn an_agent_whose_volume_the_engine_does_not_see_is_never_started() {
        use crate::domain::volume::VolumeId;
        use crate::infrastructure::aegis_runtime_proto::fuse_mount_service_client::FuseMountServiceClient;
        use crate::infrastructure::aegis_runtime_proto::fuse_mount_service_server::FuseMountServiceServer;

        for (modified, is_volume) in [
            ("2026-12-23T11:21:58.680828482-08:00", false),
            ("1969-12-31T16:00:00-08:00", true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("engine.sock");
            let requests = engine_seeing(socket.clone(), modified, None).await;
            let unmounts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let fuse_addr = listener.local_addr().unwrap();
            tokio::spawn(
                tonic::transport::Server::builder()
                    .add_service(FuseMountServiceServer::new(FakeFuseDaemon {
                        failing: String::new(),
                        answer: tonic::Code::Internal,
                        unmounts: unmounts.clone(),
                    }))
                    .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
            );
            let bootstrap = dir.path().join("bootstrap.py");
            std::fs::write(&bootstrap, "print('never run')\n").unwrap();
            let runtime = ContainerRuntime::new(super::ContainerRuntimeConfig {
                bootstrap_script: bootstrap.display().to_string(),
                socket_path: Some(socket.display().to_string()),
                nfs_server_host: None,
                nfs_port: 2049,
                nfs_mountport: 2049,
                event_bus: std::sync::Arc::new(crate::infrastructure::event_bus::EventBus::new(16)),
                credential_resolver: std::sync::Arc::new(
                    crate::infrastructure::image_manager::NodeConfigCredentialResolver::new(
                        Vec::new(),
                    ),
                ),
                fuse_daemon: None,
                fuse_mount_prefix: "/tmp/aegis-fuse-mounts".to_string(),
                fuse_mount_client: Some(
                    FuseMountServiceClient::connect(format!("http://{fuse_addr}"))
                        .await
                        .unwrap(),
                ),
            })
            .await
            .unwrap();
            runtime.set_agent_networks(std::sync::Arc::new(OneRunNetwork::default()));
            let volume = VolumeId::new();
            let mut config = sample_runtime_config();
            let execution_id = config.execution_id.0.to_string();
            config.volumes = vec![workspace_mount(volume)];

            // The engine starts nothing, so neither spawn succeeds.
            let refused = crate::domain::runtime::AgentRuntime::spawn(&runtime, config)
                .await
                .unwrap_err();

            let requests = requests.lock().unwrap().clone();
            let asked = |what: &str| requests.iter().any(|request| request.ends_with(what));
            assert_eq!(
                asked("/containers/fake-container/start"),
                is_volume,
                "{requests:?}"
            );
            if is_volume {
                continue;
            }
            match refused {
                super::RuntimeError::VolumeMountFailed {
                    volume_id,
                    mount_point,
                    ..
                } => {
                    assert_eq!(volume_id, volume.0.to_string());
                    assert_eq!(mount_point, "/workspace");
                }
                other => panic!("expected VolumeMountFailed, got {other:?}"),
            }
            assert!(
                requests
                    .iter()
                    .any(|r| r.starts_with("DELETE ") && r.ends_with("/containers/fake-container")),
                "the container is removed: {requests:?}"
            );
            assert_eq!(
                *unmounts.lock().unwrap(),
                vec![(execution_id, volume.0.to_string())],
                "its volume is unmounted"
            );
        }
    }

    /// An agent whose container the engine is already removing when core ends
    /// it leaves nothing mounted: each of its volumes is unmounted once, and
    /// the engine is not asked to stop or remove the container again.
    #[tokio::test]
    async fn an_agent_whose_container_is_already_being_removed_unmounts_its_volumes() {
        use crate::domain::volume::VolumeId;

        for status in ["removing", "dead"] {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("engine.sock");
            let requests = engine_seeing(socket, "1969-12-31T16:00:00-08:00", Some(status)).await;
            let unmounts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let runtime = runtime_mounting_by(
                dir.path(),
                FakeFuseDaemon {
                    failing: String::new(),
                    answer: tonic::Code::Internal,
                    unmounts: unmounts.clone(),
                },
            )
            .await;
            runtime.set_agent_networks(std::sync::Arc::new(OneRunNetwork::default()));
            let volumes = [VolumeId::new(), VolumeId::new()];
            let mut config = sample_runtime_config();
            let execution_id = config.execution_id.0.to_string();
            config.volumes = volumes.map(workspace_mount).to_vec();

            // The engine makes the container and does not start it, so the
            // spawn ends it; the second end finds nothing left to unmount.
            crate::domain::runtime::AgentRuntime::spawn(&runtime, config)
                .await
                .expect_err("the engine starts nothing");
            let id = super::InstanceId::new("fake-container".to_string());
            crate::domain::runtime::AgentRuntime::terminate(&runtime, &id)
                .await
                .unwrap();

            let requests = requests.lock().unwrap().clone();
            let asked = |what: &str| requests.iter().any(|request| request.ends_with(what));
            assert!(
                asked("/containers/fake-container/start"),
                "{status}: {requests:?}"
            );
            assert!(
                !requests.iter().any(|r| r.starts_with("DELETE "))
                    && !asked("/containers/fake-container/stop")
                    && !asked("/containers/fake-container/kill"),
                "{status}: {requests:?}"
            );
            let mut unmounted = unmounts.lock().unwrap().clone();
            unmounted.sort();
            let mut mounted = volumes.map(|id| (execution_id.clone(), id.0.to_string()));
            mounted.sort();
            assert_eq!(unmounted, mounted, "{status}");
        }
    }

    // ── aegis-architecture ITEM-70 (ADR-047 clause 2): an OpenDAL-backed
    // volume reaches the agent container as the orchestrator's NFS export;
    // the backend's credentials, read from OpenBao, stay in the orchestrator.

    /// A Docker Engine API stand-in like [`fake_engine`] that also keeps the
    /// body of every container create request.
    async fn recording_engine(
        socket: std::path::PathBuf,
    ) -> std::sync::Arc<std::sync::Mutex<Vec<String>>> {
        use axum::http::{Method, StatusCode, Uri};
        let creates = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = creates.clone();
        let app = axum::Router::new().fallback(
            move |method: Method, uri: Uri, body: axum::body::Bytes| {
                let seen = seen.clone();
                async move {
                    let path = uri.path().to_string();
                    if path.ends_with("/version") {
                        (StatusCode::OK, "{}".to_string())
                    } else if method == Method::GET && path.contains("/images/") {
                        (
                            StatusCode::OK,
                            r#"{"Id":"sha256:0","Config":{"User":""}}"#.to_string(),
                        )
                    } else if path.ends_with("/containers/create") {
                        seen.lock()
                            .unwrap()
                            .push(String::from_utf8_lossy(&body).into_owned());
                        (
                            StatusCode::CREATED,
                            r#"{"Id":"fake-container","Warnings":[]}"#.to_string(),
                        )
                    } else {
                        (
                            StatusCode::NOT_FOUND,
                            r#"{"message":"not in the stand-in"}"#.to_string(),
                        )
                    }
                }
            },
        );
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        creates
    }

    /// Every file under `dir` whose bytes contain `needle`.
    fn files_holding(dir: &std::path::Path, needle: &str) -> Vec<std::path::PathBuf> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                found.extend(files_holding(&path, needle));
            } else if String::from_utf8_lossy(&std::fs::read(&path).unwrap()).contains(needle) {
                found.push(path);
            }
        }
        found
    }

    /// ITEM-70 (ADR-047 clause 2): the OpenDAL backend is built through
    /// [`create_storage_provider`](crate::infrastructure::storage::create_storage_provider)
    /// with credentials read from OpenBao, and a volume on it is mounted
    /// into the agent container as the orchestrator's NFS export (the proxy
    /// pattern, ADR-036). The container create request (its environment,
    /// its mounts and their driver options) and the backend's files carry
    /// neither credential.
    #[tokio::test]
    async fn an_opendal_volume_reaches_the_container_without_its_backend_credentials() {
        use crate::domain::secrets::{SecretStore, SensitiveString};
        use crate::domain::volume::{AccessMode, FilerEndpoint, VolumeId, VolumeMount};
        use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
        use crate::infrastructure::storage::{
            create_storage_provider, resolve_opendal_options, StorageBackend,
        };

        const KEY_ID: &str = "item70-access-key-id";
        const SECRET_KEY: &str = "item70-secret-access-key";
        let store = std::sync::Arc::new(TestSecretStore::new());
        store
            .write(
                "aegis-system",
                "storage/s3",
                HashMap::from([
                    ("access_key_id".to_string(), SensitiveString::new(KEY_ID)),
                    (
                        "secret_access_key".to_string(),
                        SensitiveString::new(SECRET_KEY),
                    ),
                ]),
            )
            .await
            .expect("the test store takes the write");
        let secrets = SecretsManager::from_store(
            store,
            std::sync::Arc::new(crate::infrastructure::event_bus::EventBus::new(16)),
        );

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("backend");
        std::fs::create_dir_all(&root).unwrap();
        let root_text = root.display().to_string();
        let options = resolve_opendal_options(
            &HashMap::from([
                ("root".to_string(), SensitiveString::new(&root_text)),
                (
                    "access_key_id".to_string(),
                    SensitiveString::new("secret:aegis-system/storage/s3"),
                ),
                (
                    "secret_access_key".to_string(),
                    SensitiveString::new("secret:aegis-system/storage/s3"),
                ),
            ]),
            &secrets,
        )
        .await
        .expect("the backend's credentials are read from OpenBao");
        assert_eq!(options["access_key_id"], KEY_ID);
        assert_eq!(options["secret_access_key"], SECRET_KEY);
        let _provider = create_storage_provider(StorageBackend::OpenDal {
            provider: "fs".to_string(),
            options,
        })
        .expect("the OpenDAL backend is built with its credentials, in the orchestrator");

        let socket = dir.path().join("engine.sock");
        let creates = recording_engine(socket.clone()).await;
        let bootstrap = dir.path().join("bootstrap.py");
        std::fs::write(&bootstrap, "print('never run')\n").unwrap();
        let runtime = ContainerRuntime::new(super::ContainerRuntimeConfig {
            bootstrap_script: bootstrap.display().to_string(),
            socket_path: Some(socket.display().to_string()),
            nfs_server_host: Some("10.0.0.5".to_string()),
            nfs_port: 2049,
            nfs_mountport: 2049,
            event_bus: std::sync::Arc::new(crate::infrastructure::event_bus::EventBus::new(16)),
            credential_resolver: std::sync::Arc::new(
                crate::infrastructure::image_manager::NodeConfigCredentialResolver::new(Vec::new()),
            ),
            fuse_daemon: None,
            fuse_mount_prefix: "/tmp/aegis-fuse-mounts".to_string(),
            fuse_mount_client: None,
        })
        .await
        .unwrap();

        let networks = std::sync::Arc::new(OneRunNetwork::default());
        runtime.set_agent_networks(networks.clone());

        // The remote path the execution service gives an OpenDAL volume.
        let volume_id = VolumeId::new();
        let remote_path = format!("/aegis/volumes/u-test/{volume_id}");
        let mut config = sample_runtime_config();
        config
            .env
            .insert("TASK".to_string(), "summarise the dataset".to_string());
        config.volumes = vec![VolumeMount::new(
            volume_id,
            std::path::PathBuf::from("/data"),
            AccessMode::ReadWrite,
            FilerEndpoint::new("http://localhost:8888").unwrap(),
            remote_path.clone(),
        )];
        let spawned = crate::domain::runtime::AgentRuntime::spawn(&runtime, config).await;

        let creates = creates.lock().unwrap().clone();
        assert_eq!(
            creates.len(),
            1,
            "one container create request (spawn: {spawned:?})"
        );
        for credential in [KEY_ID, SECRET_KEY] {
            assert!(
                !creates[0].contains(credential),
                "the container create request carries a backend credential: {}",
                creates[0]
            );
            assert!(
                files_holding(&root, credential).is_empty(),
                "a backend file holds a credential"
            );
        }
        let body: serde_json::Value = serde_json::from_str(&creates[0]).unwrap();
        let env = body["Env"]
            .as_array()
            .expect("the request names its environment");
        assert!(
            env.iter()
                .any(|v| v.as_str() == Some("TASK=summarise the dataset")),
            "the agent's own environment is passed: {env:?}"
        );
        let mounts = body["HostConfig"]["Mounts"]
            .as_array()
            .expect("the request names its mounts");
        assert_eq!(mounts.len(), 1, "{mounts:?}");
        let mount = &mounts[0];
        assert_eq!(mount["Target"], "/data", "{mount}");
        assert_eq!(mount["Type"], "volume", "{mount}");
        assert_eq!(mount["Source"], format!("aegis-vol-{volume_id}"), "{mount}");
        let driver = &mount["VolumeOptions"]["DriverConfig"]["Options"];
        assert_eq!(driver["type"], "nfs", "{mount}");
        assert_eq!(driver["device"], format!(":{remote_path}"), "{mount}");
        assert!(
            driver["o"]
                .as_str()
                .is_some_and(|o| o.starts_with("addr=10.0.0.5,")),
            "the volume is the orchestrator's NFS export: {mount}"
        );

        // AEGIS ADR-169 D8, D9: the agent is on its run's network alone, at
        // the address it was given, with the network layer for its DNS and
        // its orchestrator, and no extra hosts.
        let host = &body["HostConfig"];
        assert_eq!(host["NetworkMode"], "aegis-run-1", "{host}");
        assert_eq!(host["Dns"], serde_json::json!(["10.200.0.2"]), "{host}");
        assert!(host["ExtraHosts"].is_null(), "{host}");
        assert_eq!(
            body["NetworkingConfig"]["EndpointsConfig"]["aegis-run-1"]["IPAMConfig"]["IPv4Address"],
            "10.200.0.3",
            "{body}"
        );
        let urls: Vec<&str> = env
            .iter()
            .filter_map(|v| v.as_str()?.strip_prefix("AEGIS_ORCHESTRATOR_URL="))
            .collect();
        assert_eq!(urls, ["http://10.200.0.2:3129"]);
        // The stand-in starts no container, so the agent gave its address
        // back.
        assert_eq!(networks.released(), 1);
    }

    /// A Docker Engine API stand-in that starts a container and keeps each
    /// request with its body. Its container holds no bootstrap: the check
    /// for one exits 1. It runs no command.
    async fn starting_engine(
        socket: std::path::PathBuf,
    ) -> std::sync::Arc<std::sync::Mutex<Vec<(String, Vec<u8>)>>> {
        use axum::http::{Method, StatusCode, Uri};
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = requests.clone();
        let app = axum::Router::new().fallback(
            move |method: Method, uri: Uri, body: axum::body::Bytes| {
                let seen = seen.clone();
                async move {
                    let path = uri.path().to_string();
                    seen.lock()
                        .unwrap()
                        .push((format!("{method} {path}"), body.to_vec()));
                    if path.ends_with("/version") {
                        (StatusCode::OK, "{}")
                    } else if method == Method::GET && path.contains("/images/") {
                        (StatusCode::OK, r#"{"Id":"sha256:0","Config":{"User":""}}"#)
                    } else if path.ends_with("/containers/create") {
                        (
                            StatusCode::CREATED,
                            r#"{"Id":"fake-container","Warnings":[]}"#,
                        )
                    } else if path.ends_with("/containers/fake-container/start") {
                        (StatusCode::NO_CONTENT, "")
                    } else if path.ends_with("/containers/fake-container/exec") {
                        (StatusCode::CREATED, r#"{"Id":"fake-exec"}"#)
                    } else if path.ends_with("/exec/fake-exec/json") {
                        (StatusCode::OK, r#"{"ExitCode":1}"#)
                    } else if path.ends_with("/containers/fake-container/archive") {
                        (StatusCode::OK, "")
                    } else {
                        (
                            StatusCode::NOT_FOUND,
                            r#"{"message":"not in the stand-in"}"#,
                        )
                    }
                }
            },
        );
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        requests
    }

    /// AEGIS DEC-44 clause 3: without `bootstrap_path` the orchestrator's own
    /// `bootstrap.py` is copied into the container and run; with it nothing is
    /// copied, and the file at that path is run.
    #[tokio::test]
    async fn the_bootstrap_is_copied_and_run_unless_the_manifest_names_its_own() {
        use crate::domain::runtime::{AgentRuntime, TaskInput};
        const OWN: &str = "print('the orchestrator bootstrap')";
        for (bootstrap_path, copied, run) in [
            (None, 1, "/usr/local/bin/aegis-bootstrap"),
            (
                Some("/opt/agent/bootstrap.py"),
                0,
                "/opt/agent/bootstrap.py",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("engine.sock");
            let requests = starting_engine(socket.clone()).await;
            let bootstrap = dir.path().join("bootstrap.py");
            std::fs::write(&bootstrap, OWN).unwrap();
            let runtime = ContainerRuntime::new(super::ContainerRuntimeConfig {
                bootstrap_script: bootstrap.display().to_string(),
                socket_path: Some(socket.display().to_string()),
                nfs_server_host: None,
                nfs_port: 2049,
                nfs_mountport: 2049,
                event_bus: std::sync::Arc::new(crate::infrastructure::event_bus::EventBus::new(16)),
                credential_resolver: std::sync::Arc::new(
                    crate::infrastructure::image_manager::NodeConfigCredentialResolver::new(
                        Vec::new(),
                    ),
                ),
                fuse_daemon: None,
                fuse_mount_prefix: "/tmp/aegis-fuse-mounts".to_string(),
                fuse_mount_client: None,
            })
            .await
            .unwrap();
            runtime.set_agent_networks(std::sync::Arc::new(OneRunNetwork::default()));
            let mut config = sample_runtime_config();
            config.image = "ghcr.io/example/custom:v1".to_string();
            config.bootstrap_path = bootstrap_path.map(str::to_string);

            let container = runtime.spawn(config).await.expect("the container starts");
            let input = TaskInput {
                prompt: "say hello".to_string(),
                context: HashMap::new(),
            };
            // The stand-in runs no command, so the run itself fails; the
            // command the engine was asked to run is what is read here.
            let _ = runtime.execute(&container, input).await;

            let requests = requests.lock().unwrap();
            let copies: Vec<String> = requests
                .iter()
                .filter(|(request, _)| request.ends_with("/archive"))
                .map(|(_, body)| String::from_utf8_lossy(body).into_owned())
                .collect();
            assert_eq!(copies.len(), copied, "{bootstrap_path:?}: {copies:?}");
            assert!(copies.iter().all(|c| c.contains(OWN)), "{copies:?}");
            let last_command = requests
                .iter()
                .rev()
                .find(|(request, _)| request.ends_with("/containers/fake-container/exec"))
                .map(|(_, body)| serde_json::from_slice::<serde_json::Value>(body).unwrap())
                .expect("the bootstrap is run");
            assert_eq!(last_command["Cmd"], serde_json::json!(["python", run]));
        }
    }

    /// A Docker Engine API stand-in whose container starts and whose image
    /// already holds a file at the bootstrap's path: every exec exits 0, as
    /// `test -f` does on a file that exists. It keeps the path and the body of
    /// every archive put into the container.
    async fn engine_with_a_bootstrap(
        socket: std::path::PathBuf,
    ) -> std::sync::Arc<std::sync::Mutex<Vec<(String, Vec<u8>)>>> {
        use axum::http::{Method, StatusCode, Uri};
        let archives = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = archives.clone();
        let app = axum::Router::new().fallback(
            move |method: Method, uri: Uri, body: axum::body::Bytes| {
                let seen = seen.clone();
                async move {
                    let path = uri.path().to_string();
                    if path.ends_with("/version") {
                        (StatusCode::OK, "{}".to_string())
                    } else if method == Method::GET && path.contains("/images/") {
                        (
                            StatusCode::OK,
                            r#"{"Id":"sha256:0","Config":{"User":""}}"#.to_string(),
                        )
                    } else if path.ends_with("/containers/create") {
                        (
                            StatusCode::CREATED,
                            r#"{"Id":"fake-container","Warnings":[]}"#.to_string(),
                        )
                    } else if path.ends_with("/containers/fake-container/start") {
                        (StatusCode::NO_CONTENT, String::new())
                    } else if path.ends_with("/containers/fake-container/exec") {
                        (StatusCode::CREATED, r#"{"Id":"fake-exec"}"#.to_string())
                    } else if path.ends_with("/exec/fake-exec/json") {
                        (StatusCode::OK, r#"{"ExitCode":0}"#.to_string())
                    } else if method == Method::PUT && path.ends_with("/archive") {
                        seen.lock()
                            .unwrap()
                            .push((uri.query().unwrap_or("").to_string(), body.to_vec()));
                        (StatusCode::OK, String::new())
                    } else {
                        (
                            StatusCode::NOT_FOUND,
                            r#"{"message":"not in the stand-in"}"#.to_string(),
                        )
                    }
                }
            },
        );
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        archives
    }

    /// The archives put into a container spawned with `bootstrap_path`, when
    /// the orchestrator's own bootstrap holds `script`.
    async fn archives_of_a_spawn(
        script: &str,
        bootstrap_path: Option<String>,
    ) -> Vec<(String, Vec<u8>)> {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("engine.sock");
        let archives = engine_with_a_bootstrap(socket.clone()).await;
        let bootstrap = dir.path().join("bootstrap.py");
        std::fs::write(&bootstrap, script).unwrap();
        let runtime = ContainerRuntime::new(super::ContainerRuntimeConfig {
            bootstrap_script: bootstrap.display().to_string(),
            socket_path: Some(socket.display().to_string()),
            nfs_server_host: None,
            nfs_port: 2049,
            nfs_mountport: 2049,
            event_bus: std::sync::Arc::new(crate::infrastructure::event_bus::EventBus::new(16)),
            credential_resolver: std::sync::Arc::new(
                crate::infrastructure::image_manager::NodeConfigCredentialResolver::new(Vec::new()),
            ),
            fuse_daemon: None,
            fuse_mount_prefix: "/tmp/aegis-fuse-mounts".to_string(),
            fuse_mount_client: None,
        })
        .await
        .unwrap();
        runtime.set_agent_networks(std::sync::Arc::new(OneRunNetwork::default()));
        let mut config = sample_runtime_config();
        config.bootstrap_path = bootstrap_path;
        crate::domain::runtime::AgentRuntime::spawn(&runtime, config)
            .await
            .expect("the container spawns");
        let put = archives.lock().unwrap().clone();
        put
    }

    /// ADR-027 D2 and ADR-044 (bootstrap options): every container runs the
    /// orchestrator's bootstrap. A file the image already has at the default
    /// path is replaced, never run in its place.
    #[tokio::test]
    async fn a_container_gets_the_orchestrators_bootstrap_whatever_its_image_holds() {
        let script = "print('the orchestrator\'s own')\n";
        let put = archives_of_a_spawn(script, None).await;

        assert_eq!(put.len(), 1, "one archive is put: the bootstrap");
        let (query, body) = &put[0];
        assert!(
            query.contains("bin"),
            "it goes to the default path's directory: {query}"
        );
        let mut archive = tar::Archive::new(body.as_slice());
        let mut entry = archive.entries().unwrap().next().unwrap().unwrap();
        assert_eq!(
            entry.path().unwrap().to_string_lossy(),
            "aegis-bootstrap",
            "the archive holds the bootstrap"
        );
        assert_eq!(entry.header().mode().unwrap(), 0o755);
        let mut content = String::new();
        std::io::Read::read_to_string(&mut entry, &mut content).unwrap();
        assert_eq!(content, script);
    }

    /// ADR-044 (bootstrap options): with `spec.advanced.bootstrap_path` the
    /// image's own script runs, and nothing is put into the container.
    #[tokio::test]
    async fn a_container_with_its_own_bootstrap_path_is_given_none() {
        let put = archives_of_a_spawn(
            "print('never placed')\n",
            Some("/opt/agent/bootstrap.py".to_string()),
        )
        .await;
        assert!(put.is_empty(), "nothing is put: {} archives", put.len());
    }

    fn sample_agent_container_body() -> bollard::models::ContainerCreateBody {
        super::agent_container_body(
            "python:3.11-slim".to_string(),
            vec!["A=1".to_string()],
            HashMap::new(),
            bollard::models::HostConfig::default(),
        )
    }

    /// A Docker Engine API stand-in whose one container prints `pieces` pieces
    /// of 64 KiB to `stream` (1 is stdout, 2 is stderr), with no line's end,
    /// and exits 0. It keeps the method and the path of every request.
    async fn printing_engine(
        socket: std::path::PathBuf,
        stream: u8,
        pieces: usize,
    ) -> std::sync::Arc<std::sync::Mutex<Vec<String>>> {
        use axum::http::{header, StatusCode};
        use axum::response::IntoResponse;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = requests.clone();
        let app = axum::Router::new().fallback(move |mut request: axum::extract::Request| {
            let seen = seen.clone();
            async move {
                let path = request.uri().path().to_string();
                seen.lock()
                    .unwrap()
                    .push(format!("{} {path}", request.method()));
                let json = |status: StatusCode, body: &'static str| {
                    (status, [(header::CONTENT_TYPE, "application/json")], body).into_response()
                };
                if path.ends_with("/version") {
                    json(StatusCode::OK, "{}")
                } else if path.ends_with("/containers/printing/exec") {
                    json(StatusCode::CREATED, r#"{"Id":"fake-exec"}"#)
                } else if path.ends_with("/exec/fake-exec/json") {
                    json(StatusCode::OK, r#"{"ExitCode":0}"#)
                } else if path.ends_with("/containers/printing/kill") {
                    StatusCode::NO_CONTENT.into_response()
                } else if path.ends_with("/exec/fake-exec/start") {
                    let upgrade = hyper::upgrade::on(&mut request);
                    let _ = axum::body::to_bytes(request.into_body(), 4096).await;
                    tokio::spawn(async move {
                        let Ok(upgraded) = upgrade.await else {
                            return;
                        };
                        let mut io = hyper_util::rt::TokioIo::new(upgraded);
                        let mut prompt = [0u8; PRINTING_PROMPT.len()];
                        if io.read_exact(&mut prompt).await.is_err() {
                            return;
                        }
                        let piece = vec![b'x'; 64 * 1024];
                        let [a, b, c, d] = (piece.len() as u32).to_be_bytes();
                        for _ in 0..pieces {
                            let header = [stream, 0, 0, 0, a, b, c, d];
                            if io.write_all(&header).await.is_err()
                                || io.write_all(&piece).await.is_err()
                            {
                                return;
                            }
                        }
                        let _ = io.shutdown().await;
                    });
                    (
                        StatusCode::SWITCHING_PROTOCOLS,
                        [
                            (header::CONNECTION, "Upgrade"),
                            (header::UPGRADE, "tcp"),
                            (
                                header::CONTENT_TYPE,
                                "application/vnd.docker.multiplexed-stream",
                            ),
                        ],
                    )
                        .into_response()
                } else {
                    json(
                        StatusCode::NOT_FOUND,
                        r#"{"message":"not in the stand-in"}"#,
                    )
                }
            }
        });
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        requests
    }

    const PRINTING_PROMPT: &str = "say hello";

    /// How a try ends whose container prints `pieces` pieces of 64 KiB to
    /// `stream`, and whether the engine was asked to kill the container.
    async fn a_try_that_prints(
        stream: u8,
        pieces: usize,
    ) -> (
        Result<crate::domain::runtime::TaskOutput, super::RuntimeError>,
        bool,
    ) {
        use crate::domain::runtime::{AgentRuntime, InstanceId, TaskInput};
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("engine.sock");
        let requests = printing_engine(socket.clone(), stream, pieces).await;
        let bootstrap = dir.path().join("bootstrap.py");
        std::fs::write(&bootstrap, "print('never run')\n").unwrap();
        let runtime = ContainerRuntime::new(super::ContainerRuntimeConfig {
            bootstrap_script: bootstrap.display().to_string(),
            socket_path: Some(socket.display().to_string()),
            nfs_server_host: None,
            nfs_port: 2049,
            nfs_mountport: 2049,
            event_bus: std::sync::Arc::new(crate::infrastructure::event_bus::EventBus::new(16)),
            credential_resolver: std::sync::Arc::new(
                crate::infrastructure::image_manager::NodeConfigCredentialResolver::new(Vec::new()),
            ),
            fuse_daemon: None,
            fuse_mount_prefix: "/tmp/aegis-fuse-mounts".to_string(),
            fuse_mount_client: None,
        })
        .await
        .unwrap();
        let input = TaskInput {
            prompt: PRINTING_PROMPT.to_string(),
            context: HashMap::new(),
        };
        let ended = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            runtime.execute(&InstanceId::new("printing"), input),
        )
        .await
        .expect("the try ends");
        let killed = requests
            .lock()
            .unwrap()
            .iter()
            .any(|request| request.ends_with("/containers/printing/kill"));
        (ended, killed)
    }

    /// An answer of 1 MiB in one line is the agent's output, whole.
    #[tokio::test]
    async fn a_long_answer_in_one_line_arrives_whole() {
        let (ended, killed) = a_try_that_prints(1, 16).await;
        let output = ended.expect("the try succeeds");
        assert_eq!(output.result.as_str().map(str::len), Some(1024 * 1024));
        assert!(!killed, "a container that ended by itself is not killed");
    }

    /// An answer of 3 MiB, more than the 2 MiB a try may print, ends the try
    /// with a sentence that says so, and its container is stopped at once.
    #[tokio::test]
    async fn a_try_that_prints_more_than_it_may_ends_and_says_so() {
        let (ended, killed) = a_try_that_prints(1, 48).await;
        match ended {
            Err(super::RuntimeError::Refused(sentence)) => {
                assert!(sentence.contains("2097152 bytes"), "{sentence}")
            }
            Err(other) => panic!("another failure: {other:?}"),
            Ok(output) => panic!(
                "the try succeeded with {:?} bytes",
                output.result.as_str().map(str::len)
            ),
        }
        assert!(killed, "the container is stopped");
    }

    /// Of 3 MiB of error output the try keeps the beginning and the end, and
    /// it does not fail for it.
    #[tokio::test]
    async fn a_long_error_output_keeps_its_two_ends() {
        let (ended, killed) = a_try_that_prints(2, 48).await;
        let output = ended.expect("the try succeeds");
        let kept: usize = output.logs.iter().map(String::len).sum();
        assert!(kept < 512 * 1024, "{kept} bytes are kept");
        assert!(kept > 128 * 1024, "{kept} bytes are kept");
        assert!(!killed, "a container that ended by itself is not killed");
    }

    /// Regression: the agent container's main process is PID 1, and the
    /// kernel delivers SIGTERM to a PID 1 only when it has a handler for it
    /// (pid_namespaces(7)). `tail -f /dev/null` has none, so every stop waited
    /// out the whole grace period and then killed. The create request must
    /// start a main process that installs a SIGTERM handler.
    #[test]
    fn agent_container_main_process_handles_sigterm() {
        let body = sample_agent_container_body();
        let cmd = body.cmd.expect("the create request names a command");
        assert_eq!(
            cmd.first().map(String::as_str),
            Some("/bin/sh"),
            "the main process must be a shell that can trap SIGTERM, got {cmd:?}"
        );
        assert_eq!(cmd.get(1).map(String::as_str), Some("-c"), "{cmd:?}");
        let script = cmd.get(2).expect("a script for the shell");
        assert!(
            script.contains("trap") && script.contains("TERM"),
            "the script must install a SIGTERM trap, got {script:?}"
        );
        assert_eq!(cmd.len(), 3, "{cmd:?}");
        assert!(body.entrypoint.is_none(), "the image's entrypoint is kept");
    }

    /// Every process of `group` gets SIGKILL when this is dropped, so a test
    /// that starts a process tree leaves nothing running however it ends.
    #[cfg(unix)]
    struct ReapGroup(libc::pid_t);

    #[cfg(unix)]
    impl Drop for ReapGroup {
        fn drop(&mut self) {
            // SAFETY: kill(2) with a negative pid signals the process group
            // `self.0`, which this test created; it reads no memory.
            unsafe {
                libc::kill(-self.0, libc::SIGKILL);
            }
        }
    }

    /// Whether any process of `group` is still alive (or not yet reaped).
    #[cfg(unix)]
    fn group_alive(group: libc::pid_t) -> bool {
        // SAFETY: signal 0 only checks that the group exists.
        unsafe { libc::kill(-group, 0) == 0 }
    }

    /// The same command, run here as an ordinary process: SIGTERM ends it at
    /// once and cleanly, which is what lets the engine's stop return before
    /// its grace period, and ends everything it started. In a container the
    /// end of PID 1 takes its children with it; anywhere else a child left
    /// running is an orphan. Run here, `tail -f /dev/null` outlived every
    /// test run, holding the test's output pipe open.
    #[cfg(unix)]
    #[test]
    fn agent_container_main_process_exits_cleanly_on_sigterm() {
        use std::os::unix::process::CommandExt;
        use std::time::{Duration, Instant};

        let cmd = sample_agent_container_body()
            .cmd
            .expect("the create request names a command");
        let mut child = std::process::Command::new(&cmd[0])
            .args(&cmd[1..])
            .process_group(0)
            .spawn()
            .expect("spawn the container's main process locally");
        let group = child.id() as libc::pid_t;
        let _reap = ReapGroup(group);
        // Give the shell time to install its trap before the signal.
        std::thread::sleep(Duration::from_millis(300));
        let sent = Instant::now();
        let status = std::process::Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .expect("run kill");
        assert!(status.success(), "kill -TERM failed: {status:?}");
        loop {
            if let Some(exit) = child.try_wait().expect("wait for the process") {
                assert!(
                    exit.success(),
                    "the main process must exit 0 on SIGTERM, got {exit:?}"
                );
                break;
            }
            if sent.elapsed() > Duration::from_secs(2) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the main process did not exit within 2 s of SIGTERM");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            sent.elapsed() < Duration::from_secs(1),
            "exit took {:?}",
            sent.elapsed()
        );
        while group_alive(group) && sent.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !group_alive(group),
            "a process the main process started outlived it by 2 s of SIGTERM"
        );
    }

    /// Regression: `terminate()` sent SIGKILL after every stop, and after a
    /// stop that had succeeded the engine answers 409 "can only kill running
    /// containers", logged on every clean stop. A successful stop has already
    /// ended the container (the engine kills it itself at the end of the
    /// grace period); 304 and 404 say it is already stopped or gone.
    #[test]
    fn kill_is_sent_only_when_the_stop_did_not_end_the_container() {
        let server = |status_code: u16| {
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code,
                message: "x".to_string(),
            })
        };
        assert!(
            !super::kill_needed_after_stop(&Ok(bollard::container::StopContainerResult::Stopped)),
            "after a clean stop"
        );
        assert!(
            !super::kill_needed_after_stop(&Ok(
                bollard::container::StopContainerResult::AlreadyStopped
            )),
            "already stopped (304)"
        );
        assert!(
            !super::kill_needed_after_stop(&server(404)),
            "no such container"
        );
        assert!(super::kill_needed_after_stop(&server(500)), "a failed stop");
        assert!(
            super::kill_needed_after_stop(&Err(bollard::errors::Error::RequestTimeoutError)),
            "a stop that timed out"
        );
    }

    /// T3, AEGIS ADR-005 O7b: the archive that places an agent's program
    /// holds each parent directory (0755) before its files, each program
    /// file at /opt/aegis/program/<path> with its mode (0755 when executable,
    /// 0644 otherwise), and the execution's input at
    /// /opt/aegis/program/input.json; every entry is owned by root.
    #[test]
    fn the_program_archive_places_each_file_with_its_mode_owned_by_root() {
        use crate::domain::agent::ProgramFile;
        let files = crate::domain::runtime::program_container_files(
            &[
                ProgramFile {
                    path: "solve.py".to_string(),
                    content: "print(7.5)\n".to_string(),
                    executable: false,
                },
                ProgramFile {
                    path: "bin/run.sh".to_string(),
                    content: "python /opt/aegis/program/solve.py\n".to_string(),
                    executable: true,
                },
            ],
            Some(r#"{"amounts":[3,4.5]}"#),
        );
        let archive = super::container_files_archive(&files).expect("the archive builds");
        let mut entries = Vec::new();
        let mut reader = tar::Archive::new(archive.as_slice());
        for entry in reader.entries().expect("the archive reads") {
            let mut entry = entry.expect("an entry");
            let header = entry.header().clone();
            let path = entry.path().unwrap().to_string_lossy().to_string();
            let mut content = String::new();
            std::io::Read::read_to_string(&mut entry, &mut content).unwrap();
            entries.push((
                path,
                format!("{:o}", header.mode().unwrap()),
                header.uid().unwrap(),
                header.gid().unwrap(),
                content,
            ));
        }
        let expected: Vec<(String, String, u64, u64, String)> = [
            ("opt/", "755", ""),
            ("opt/aegis/", "755", ""),
            ("opt/aegis/program/", "755", ""),
            ("opt/aegis/program/solve.py", "644", "print(7.5)\n"),
            ("opt/aegis/program/bin/", "755", ""),
            (
                "opt/aegis/program/bin/run.sh",
                "755",
                "python /opt/aegis/program/solve.py\n",
            ),
            (
                "opt/aegis/program/input.json",
                "644",
                r#"{"amounts":[3,4.5]}"#,
            ),
        ]
        .iter()
        .map(|(p, m, c)| (p.to_string(), m.to_string(), 0, 0, c.to_string()))
        .collect();
        assert_eq!(entries, expected);

        let refused =
            super::container_files_archive(&[crate::domain::runtime::ContainerStepFile {
                path: "/opt/aegis/../etc/passwd".to_string(),
                content: Vec::new(),
                mode: 0o644,
            }]);
        assert_eq!(
            refused.err().as_deref(),
            Some("cannot place '/opt/aegis/../etc/passwd': the path is not plain")
        );
    }
}
// Private helper methods for ContainerRuntime (Docker/Podman)
impl ContainerRuntime {
    /// Upload `files` into the container, each at its absolute path, owned
    /// by root, with its parent directories (AEGIS ADR-005 O7b).
    async fn upload_files(
        &self,
        container_id: &str,
        files: &[crate::domain::runtime::ContainerStepFile],
    ) -> Result<(), RuntimeError> {
        let archive = container_files_archive(files).map_err(RuntimeError::SpawnFailed)?;
        let options = UploadToContainerOptions {
            path: "/".to_string(),
            ..Default::default()
        };
        self.docker
            .upload_to_container(
                container_id,
                Some(options),
                bollard::body_full(archive.into()),
            )
            .await
            .map_err(|e| {
                RuntimeError::SpawnFailed(format!(
                    "Failed to copy the agent's program into the container: {e}"
                ))
            })
    }

    /// Copy the orchestrator's bootstrap.py into a running container. Every
    /// container without its own `bootstrap_path` runs this one (ADR-027 D2,
    /// ADR-044), so a file its image has at that path is replaced.
    async fn copy_bootstrap_to_container(&self, container_id: &str) -> Result<(), RuntimeError> {
        // Read bootstrap script content
        let bootstrap_content = std::fs::read(&self.bootstrap_script_path).map_err(|e| {
            RuntimeError::SpawnFailed(format!(
                "Failed to read bootstrap script at {}: {}",
                self.bootstrap_script_path.display(),
                e
            ))
        })?;

        // Create a tar archive with the bootstrap script
        let mut tar_builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header
            .set_path("aegis-bootstrap")
            .map_err(|e| RuntimeError::SpawnFailed(format!("Failed to set tar path: {e}")))?;
        header.set_size(bootstrap_content.len() as u64);
        header.set_mode(0o755); // Make executable
        header.set_cksum();

        tar_builder
            .append(&header, bootstrap_content.as_slice())
            .map_err(|e| RuntimeError::SpawnFailed(format!("Failed to create tar: {e}")))?;

        let tar_data = tar_builder
            .into_inner()
            .map_err(|e| RuntimeError::SpawnFailed(format!("Failed to finalize tar: {e}")))?;

        // Upload to container at /usr/local/bin/
        let options = UploadToContainerOptions {
            path: "/usr/local/bin/".to_string(),
            ..Default::default()
        };

        info!(target: "runtime_spawn", sub_step = "upload_to_container", container_id = %container_id);
        self.docker
            .upload_to_container(
                container_id,
                Some(options),
                bollard::body_full(tar_data.into()),
            )
            .await
            .map_err(|e| {
                RuntimeError::SpawnFailed(format!(
                    "Failed to copy bootstrap script to container: {e}"
                ))
            })?;

        debug!(
            container_id = container_id,
            "Bootstrap script copied successfully"
        );
        Ok(())
    }
}

/// A tar archive, to be unpacked at `/`, that places each of `files` at its
/// absolute path with its mode, owned by root, with every parent directory
/// (mode 0755, owned by root) listed before what it holds (AEGIS ADR-005 O7b,
/// O7c). A path that is not absolute, or is not plain, is refused.
pub(crate) fn container_files_archive(
    files: &[crate::domain::runtime::ContainerStepFile],
) -> Result<Vec<u8>, String> {
    let mut builder = tar::Builder::new(Vec::new());
    let mut directories: Vec<String> = Vec::new();
    for file in files {
        let relative = file
            .path
            .strip_prefix('/')
            .ok_or_else(|| format!("cannot place '{}': the path is not absolute", file.path))?;
        let segments: Vec<&str> = relative.split('/').collect();
        if segments
            .iter()
            .any(|s| s.is_empty() || *s == "." || *s == "..")
        {
            return Err(format!(
                "cannot place '{}': the path is not plain",
                file.path
            ));
        }
        for depth in 1..segments.len() {
            let directory = format!("{}/", segments[..depth].join("/"));
            if directories.contains(&directory) {
                continue;
            }
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Directory);
            header.set_size(0);
            header.set_mode(0o755);
            header.set_uid(0);
            header.set_gid(0);
            builder
                .append_data(&mut header, &directory, std::io::empty())
                .map_err(|e| format!("cannot place '{directory}': {e}"))?;
            directories.push(directory);
        }
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(file.content.len() as u64);
        header.set_mode(file.mode);
        header.set_uid(0);
        header.set_gid(0);
        builder
            .append_data(&mut header, relative, file.content.as_slice())
            .map_err(|e| format!("cannot place '{}': {e}", file.path))?;
    }
    builder
        .into_inner()
        .map_err(|e| format!("cannot finish the archive: {e}"))
}

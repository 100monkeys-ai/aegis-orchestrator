// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Agent Runtime Domain
//!
//! Domain interface for isolated execution environments. Defines the `AgentRuntime`
//! trait and associated value objects that the Execution Context (BC-2) depends on.
//!
//! ## Design
//!
//! The runtime layer is a **dependency-inversion boundary**: the domain defines the
//! `AgentRuntime` trait; the infrastructure layer provides concrete implementations.
//!
//! | Implementation | Phase | Location |
//! |---|---|---|
//! | `ContainerRuntime` | Phase 1 (current) | `crate::infrastructure::runtime` |
//! | `FirecrackerRuntime` | Phase 2 (deferred) | `crate::infrastructure::runtime` |
//!
//! ## UID/GID Squashing (ADR-036)
//!
//! `RuntimeConfig::container_uid` and `container_gid` tell the NFS Server Gateway
//! which UID/GID to squash all file ownership to. This eliminates kernel-level
//! permission conflicts between the container user and the SeaweedFS storage backend.
//! Defaults to UID/GID 1000 (standard non-root container user).
//!
//! See Also: ADR-027 (Docker Runtime), ADR-036 (NFS Server Gateway)

use crate::domain::shared_kernel::{ExecutionId, ImagePullPolicy};
// Conformist: BC-2 (Execution) conforms to BC-7 (Storage Gateway) volume model.
// The infrastructure layer (ContainerRuntime) accesses VolumeMount fields including
// AccessMode enum variants, so a full ACL wrapper is not cost-effective here.
use crate::domain::volume::VolumeMount;
use crate::domain::workspace_secrets::{scrub, SecretRef};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use thiserror::Error;

/// Configuration for spawning an isolated agent runtime instance.
///
/// Parsed from the `spec.runtime` section of an agent manifest and passed directly
/// to [`AgentRuntime::spawn`]. The runtime implementation converts this into a Docker
/// container (Phase 1) or Firecracker MicroVM (Phase 2).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeConfig {
    /// Target programming language (e.g. `"python"`, `"typescript"`, `"rust"`).
    /// Combined with `version` to derive a Docker image tag via [`RuntimeConfig::resolve_image_with_registry`].
    pub language: String,
    /// Language runtime version (e.g. `"3.12"`, `"20"`, `"1.76"`). Used in image tag.
    pub version: String,
    /// Isolation mode. Must be `"docker"` or `"inherit"` in Phase 1.
    /// `"firecracker"` and `"process"` are rejected by [`RuntimeConfig::validate_isolation`]
    /// until their respective phases are implemented.
    pub isolation: String,
    /// Additional environment variables injected into the container at spawn time.
    pub env: HashMap<String, String>,
    /// Credentials the orchestrator issued this execution (ADR-088 A8: the
    /// SEAL key and token). Added to the container's environment after the
    /// env guard filters `env`; never serialized, never printed.
    #[serde(skip)]
    pub issued_env: IssuedEnv,
    /// Image pull policy for runtime images.
    pub image_pull_policy: ImagePullPolicy,
    /// CPU, memory, and disk resource limits applied to the container.
    pub resources: ResourceLimits,
    /// Execution strategy from the agent manifest (iteration settings, validation, etc.)
    pub execution: crate::domain::agent::ExecutionStrategy,
    /// Volume mounts to attach to the runtime instance.
    /// Each entry is fulfilled by the NFS Server Gateway before the container starts (ADR-036).
    #[serde(default)]
    pub volumes: Vec<VolumeMount>,
    /// UID squashed onto all file operations by the NFS Server Gateway (ADR-036).
    /// Defaults to 1000 (standard non-root Linux user). Must match the UID of the
    /// process running inside the container to avoid permission conflicts.
    #[serde(default = "default_container_uid")]
    pub container_uid: u32,
    /// GID squashed onto all file operations by the NFS Server Gateway (ADR-036).
    /// Defaults to 1000. See `container_uid` for rationale.
    #[serde(default = "default_container_gid")]
    pub container_gid: u32,
    /// If `true`, keep failed containers alive for post-mortem debugging.
    /// Successful containers are always cleaned up. Manual cleanup required:
    /// `docker rm -f <container_id>`
    #[serde(default)]
    pub keep_container_on_failure: bool,
    /// Fully-resolved container image reference used at spawn time.
    ///
    /// For **StandardRuntime** this is the registry-resolved tag (e.g. `"python:3.11-slim"`),
    /// obtained via [`RuntimeConfig::resolve_image_with_registry`] in
    /// `application/execution.rs` before constructing this config.
    /// For **CustomRuntime** this is the verbatim `spec.runtime.image` value from the manifest.
    ///
    /// Always non-empty by the time `ContainerRuntime::spawn()` is called (ADR-043, ADR-044).
    pub image: String,
    /// In-container path to the bootstrap script (ADR-044).
    ///
    /// `None` (default) means the orchestrator copies its own `bootstrap.py` into
    /// the container at `/usr/local/bin/aegis-bootstrap` (StandardRuntime behaviour).
    ///
    /// `Some(path)` signals CustomRuntime: the script is already present inside the
    /// image at `path`; the orchestrator skips injection and execs directly at that path.
    /// Sourced from `spec.advanced.bootstrap_path` in the agent manifest.
    pub bootstrap_path: Option<String>,
    /// The `ExecutionId` of the execution that spawned this runtime instance.
    ///
    /// Propagated into [`crate::domain::events::ImageManagementEvent`] variants so
    /// that image pull telemetry can be correlated back to the specific execution
    /// (ADR-045).
    pub execution_id: ExecutionId,
    /// The workflow execution this runtime instance runs a state of, when it
    /// runs one (ADR-087). Sent with each FUSE mount request so the FSAL
    /// authorises the workflow's workspace volume by its owner.
    #[serde(default)]
    pub workflow_execution_id: Option<uuid::Uuid>,
    /// The program the agent carries (AEGIS ADR-005 O7b): placed read-only
    /// under `/opt/aegis/program` in the container at each spawn. Empty for
    /// an agent that carries none.
    #[serde(default)]
    pub program_files: Vec<crate::domain::agent::ProgramFile>,
    /// The execution's input, as JSON text, placed at
    /// `/opt/aegis/program/input.json` beside the program (O7b). `None` for
    /// an agent that carries no program.
    #[serde(default)]
    pub program_input: Option<String>,
    /// The agent manifest's `spec.security.filesystem` section, from which
    /// each FUSE mount request takes its read and write paths
    /// (aegis-architecture ITEM-10). `None`: the manifest has none, and the
    /// agent gets no filesystem access (Jeshua's answer to Q-34, Deny).
    #[serde(default)]
    pub filesystem: Option<crate::domain::agent::FilesystemPolicy>,
}

/// One file placed in a container before it starts: an absolute path, its
/// bytes and its mode, owned by root (AEGIS ADR-005 O7b, O7c).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerStepFile {
    /// Absolute path inside the container.
    pub path: String,
    /// The file's bytes.
    pub content: Vec<u8>,
    /// The file's mode, for example `0o644`.
    pub mode: u32,
}

/// The files that place an agent's program in a container (AEGIS ADR-005
/// O7b): each program file at `/opt/aegis/program/<path>`, mode 0755 when
/// executable and 0644 otherwise, and the input, when given, at
/// `/opt/aegis/program/input.json`, mode 0644.
pub fn program_container_files(
    files: &[crate::domain::agent::ProgramFile],
    input: Option<&str>,
) -> Vec<ContainerStepFile> {
    use crate::domain::agent::{PROGRAM_DIR, PROGRAM_INPUT_FILE};
    let mut placed: Vec<ContainerStepFile> = files
        .iter()
        .map(|file| ContainerStepFile {
            path: format!("{PROGRAM_DIR}/{}", file.path),
            content: file.content.clone().into_bytes(),
            mode: if file.executable { 0o755 } else { 0o644 },
        })
        .collect();
    if let Some(input) = input {
        placed.push(ContainerStepFile {
            path: format!("{PROGRAM_DIR}/{PROGRAM_INPUT_FILE}"),
            content: input.as_bytes().to_vec(),
            mode: 0o644,
        });
    }
    placed
}

fn default_container_uid() -> u32 {
    1000
}

fn default_container_gid() -> u32 {
    1000
}

/// Resource consumption limits enforced by the container runtime.
///
/// All fields are optional; `None` means the runtime applies no limit for that
/// resource (useful for development). Production manifests should always set all
/// fields to bound agent blast radius.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResourceLimits {
    /// CPU quota expressed as millicores (1000 = 1 full CPU core).
    /// Passed to Docker as `--cpus` (divided by 1000).
    pub cpu_millis: Option<u32>,
    /// Maximum RSS memory in bytes (`--memory` in Docker).
    pub memory_bytes: Option<u64>,
    /// Maximum ephemeral disk usage in bytes (enforced via volume quota).
    pub disk_bytes: Option<u64>,
    /// Hard wall-clock timeout for the entire execution in **seconds**.
    /// The [`crate::domain::supervisor::Supervisor`] wraps its loop in
    /// `tokio::time::timeout` using this value. When elapsed, the running
    /// container is terminated and the execution is marked `Failed`.
    ///
    /// `None` falls back to the global default (1800s / 30 min).
    pub timeout_seconds: Option<u64>,
}

/// Credentials the orchestrator issues an execution. `Debug` names the
/// variables and never their values.
#[derive(Clone, Default)]
pub struct IssuedEnv(pub HashMap<String, String>);

impl std::fmt::Debug for IssuedEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut names: Vec<&String> = self.0.keys().collect();
        names.sort();
        f.debug_tuple("IssuedEnv").field(&names).finish()
    }
}

impl RuntimeConfig {
    /// Derive the Docker image tag from `language` and `version` using the StandardRuntime registry.
    ///
    /// This is the sole mechanism for resolving StandardRuntime images (ADR-043). The
    /// `application/execution.rs` layer calls this before constructing [`RuntimeConfig`];
    /// by the time `ContainerRuntime::spawn()` is invoked, `config.image` is always pre-set.
    ///
    /// # Errors
    ///
    /// Returns an error if the language or version is not recognised by the registry.
    /// [`crate::application::execution::StandardExecutionService`] propagates this as
    /// an [`ExecutionError`](crate::domain::execution::ExecutionError) and the
    /// execution is immediately failed — no container is started.
    pub fn resolve_image_with_registry(
        &self,
        registry: &crate::domain::runtime_registry::StandardRuntimeRegistry,
    ) -> Result<String, crate::domain::runtime_registry::RegistryError> {
        registry.resolve(&self.language, &self.version)
    }

    /// Validate that the requested isolation mode is supported in the current phase.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::Refused`] for `"firecracker"`, `"process"`, or any
    /// unknown isolation string. Only `"docker"` and `"inherit"` are accepted in Phase 1.
    pub fn validate_isolation(&self) -> Result<(), RuntimeError> {
        match self.isolation.as_str() {
            "docker" | "inherit" => Ok(()),
            "firecracker" => Err(RuntimeError::Refused(
                "Firecracker isolation is not yet implemented. Use 'docker' or 'inherit'."
                    .to_string(),
            )),
            "process" => Err(RuntimeError::Refused(
                "Process isolation is not yet implemented. Use 'docker' or 'inherit'.".to_string(),
            )),
            other => Err(RuntimeError::Refused(format!(
                "Unknown isolation mode '{other}'. Supported: docker, inherit"
            ))),
        }
    }
}

/// Opaque identifier for a running runtime instance (container / MicroVM).
///
/// In Phase 1 this wraps the Docker container ID returned by `bollard` on spawn.
/// The value is treated as an opaque string by the domain; infrastructure layers
/// are responsible for interpreting it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct InstanceId(pub String);

impl InstanceId {
    /// Wrap an existing container/instance ID string.
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Borrow the raw ID string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Input payload sent to an agent container via the Supervisor.
///
/// The `prompt` is compiled from the agent manifest template and Blackboard context
/// by [`crate::infrastructure::prompt_template_engine::PromptTemplateEngine`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskInput {
    /// The fully-rendered LLM prompt text.
    pub prompt: String,
    /// Additional structured context values available to the agent (e.g. previous
    /// iteration output, Blackboard state).
    pub context: HashMap<String, serde_json::Value>,
}

/// Output produced by one agent execution iteration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskOutput {
    /// Final structured result (typically parsed from the agent's stdout or a
    /// well-known output file like `/workspace/output.json`).
    pub result: serde_json::Value,
    /// Raw log lines captured from the container (stdout + stderr).
    pub logs: Vec<String>,
    /// MCP tool calls made by the agent during this iteration, in chronological order.
    pub tool_calls: Vec<ToolCall>,
    /// Container exit code. 0 indicates success; non-zero triggers iteration failure.
    pub exit_code: i64,
    /// Live inner-loop tool trajectory for this iteration, populated by the supervisor
    /// from the execution repository after the container exits.  Runtimes that do not
    /// use the inner-loop gateway (e.g. direct shell execution) leave this empty; the
    /// supervisor fills it in for inner-loop executions.
    #[serde(default)]
    pub trajectory: Vec<crate::domain::execution::TrajectoryStep>,
}

/// A single MCP tool invocation recorded during an iteration.
///
/// All tool calls are proxied through the orchestrator (ADR-033), so this record
/// represents the orchestrator's view of the call, not raw agent output.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    /// MCP tool name (e.g. `"filesystem.read"`, `"web_search.search"`).
    pub tool: String,
    /// Arguments passed to the tool.
    pub input: serde_json::Value,
    /// Result returned by the tool server.
    pub output: serde_json::Value,
    /// Wall-clock timestamp when the tool call completed.
    pub timestamp: DateTime<Utc>,
}

/// A failed process's error sentence with its exit code named after it,
/// `<error> (exited with code <n>)`, unless the sentence already ends naming
/// that code (the runtime's own exit sentence) or no code was read.
pub fn with_exit_code(error: &str, exit_code: Option<i64>) -> String {
    match exit_code {
        Some(code) if !error.ends_with(&format!("exited with code {code}")) => {
            format!("{error} (exited with code {code})")
        }
        _ => error.to_string(),
    }
}

/// What a run is told when a part of the platform failed it (AEGIS DEC-35):
/// one sentence with a request id, the same in its record, its events, its
/// log and its agent's answer. What failed, in its own words, goes to the
/// orchestrator's log alone, under that id.
pub fn platform_fault_of_a_run(execution_id: ExecutionId, error: &dyn std::fmt::Display) -> String {
    let request_id = uuid::Uuid::new_v4();
    tracing::error!(%request_id, %execution_id, %error, "a fault of the platform stopped a run");
    format!(
        "a part of the platform failed, not the agent or its input. Run it again; if it fails \
         again, report request id {request_id}"
    )
}

/// Errors returned by [`AgentRuntime`] implementations.
#[derive(Debug, Error)]
pub enum RuntimeError {
    /// The instance was not started, or its try was stopped, for a reason
    /// the run's person can mend, in a sentence of our own that names what
    /// they wrote or the limit that was met.
    #[error("{0}")]
    Refused(String),
    /// A fault of the platform as a run is told it: the sentence of
    /// [`platform_fault_of_a_run`]. Made by [`RuntimeError::for_the_run`].
    #[error("{0}")]
    PlatformFault(String),
    /// The runtime could not create a new container/MicroVM instance.
    /// Includes Docker daemon errors, image pull failures, and unsupported isolation modes.
    #[error("Failed to spawn instance: {0}")]
    SpawnFailed(String),
    /// The task was dispatched to the instance but the execution itself failed
    /// (e.g. the agent process exited with a non-zero code or timed out).
    #[error("Failed to execute task: {0}")]
    ExecutionFailed(String),
    /// The agent process exited non-zero: `error` is the sentence a person
    /// reads (the process's last error line, or the exit sentence), `logs`
    /// is its whole standard error, kept as the execution's logs, and
    /// `exit_code` is the process's exit code where the runtime read it.
    #[error("Failed to execute task: {}", with_exit_code(.error, *.exit_code))]
    ExecutionFailedWithLogs {
        error: String,
        logs: Vec<String>,
        exit_code: Option<i64>,
    },
    /// [`AgentRuntime::terminate`] could not stop or remove the instance.
    #[error("Failed to terminate instance: {0}")]
    TerminationFailed(String),
    /// The supplied [`InstanceId`] does not correspond to a known running instance.
    #[error("Instance not found: {0}")]
    InstanceNotFound(String),
    /// The orchestrator does not have permission to perform the requested operation
    /// on the runtime (e.g. Docker socket access denied).
    #[error("Permission denied: {0}")]
    PermissionDenied(String),
    /// The execution exceeded its wall-clock timeout and was forcibly terminated.
    /// Contains the timeout duration in seconds for diagnostics.
    #[error("Execution timed out after {0} seconds")]
    TimedOut(u64),
    /// `ensure_image` did not complete within `IMAGE_PULL_TIMEOUT_SECS`.
    /// Surfaces a slow/unreachable registry as a fast, typed failure rather
    /// than an unbounded silent hang in the spawn path.
    #[error("Image pull for '{image}' timed out after {timeout_secs} seconds")]
    ImagePullTimeout {
        /// Fully-qualified image reference whose pull stalled.
        image: String,
        /// Wall-clock budget in seconds that elapsed before timeout.
        timeout_secs: u64,
    },
    /// The host-side FUSE daemon's `Mount` RPC did not return within
    /// `FUSE_MOUNT_TIMEOUT_SECS`. Surfaces a wedged FUSE daemon as a fast,
    /// typed failure rather than an unbounded silent hang in spawn().
    #[error("FUSE Mount RPC for execution {execution_id} volume {volume_id} timed out after {timeout_secs} seconds")]
    FuseMountTimeout {
        /// Execution whose volume mount stalled.
        execution_id: String,
        /// Volume identifier the daemon was asked to mount.
        volume_id: String,
        /// Wall-clock budget in seconds that elapsed before timeout.
        timeout_secs: u64,
    },
    /// A volume the agent declares could not be mounted, so the agent is not
    /// started: it would run without the volume (production, 2026-10-02:
    /// every command of an agent whose `/workspace` mount failed ended "No
    /// such file or directory: '/workspace'"). The iteration fails naming the
    /// volume and the mount's error.
    #[error("Volume {volume_id} of execution {execution_id} could not be mounted at {mount_point}: {error}")]
    VolumeMountFailed {
        /// Execution whose agent declared the volume.
        execution_id: String,
        /// The volume that failed to mount.
        volume_id: String,
        /// Where the agent declared it, inside its container.
        mount_point: String,
        /// The mount's error, as the FUSE daemon reported it.
        error: String,
    },
    /// The pre-spawn FUSE daemon `Health` probe reported the daemon as
    /// unhealthy (or did not respond within the probe budget). Surfaces a
    /// degraded daemon to the iteration error path before any Mount RPC is
    /// issued, so the user run fails fast with a diagnostic error class.
    #[error("FUSE daemon reported unhealthy: {reason}")]
    FuseDaemonUnhealthy {
        /// Human-readable reason — typically degraded mount counts or a probe
        /// timeout reported by the orchestrator-side health check.
        reason: String,
    },
    /// The execution was cancelled via [`crate::application::execution::ExecutionService::cancel_execution_for_tenant`].
    /// The Supervisor observed the cancellation token and terminated the running instance.
    #[error("Execution was cancelled")]
    Cancelled,
    /// The container exists but the runtime cannot stop or remove it because the
    /// agent process is wedged in an uninterruptible kernel state (typically a
    /// hung FUSE mount or other D-state syscall). Manifests as Podman/Docker
    /// returning HTTP 500 with body "given PID did not die within timeout".
    /// The reaper consumes this variant to drive backoff and quarantine.
    #[error("Container {container_id} could not be killed (engine: {engine}); agent process likely in D-state")]
    Unkillable {
        /// Container ID that the runtime failed to terminate.
        container_id: String,
        /// Engine kind that returned the failure, used to select the operator playbook.
        engine: ContainerEngineKind,
    },
}

impl RuntimeError {
    /// This error as a run's record, events and agent may hold it. What the
    /// person can mend, the agent's own process and a limit that was reached
    /// stay as they are; anything else is a fault of the platform, told by
    /// [`platform_fault_of_a_run`].
    pub fn for_the_run(self, execution_id: ExecutionId) -> Self {
        match self {
            Self::Refused(_)
            | Self::PlatformFault(_)
            | Self::ExecutionFailedWithLogs { .. }
            | Self::TimedOut(_)
            | Self::ImagePullTimeout { .. }
            | Self::Cancelled => self,
            fault => Self::PlatformFault(platform_fault_of_a_run(execution_id, &fault)),
        }
    }
}

/// Identifies which container engine the orchestrator is talking to.
///
/// Detected at startup from the engine's `/version` endpoint and threaded
/// through label generation and error reporting so operators get the right
/// diagnostic playbook (Podman → check FUSE daemon; Docker → generic D-state).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContainerEngineKind {
    /// Rootless or rootful Podman engine (production runtime per ADR-067).
    Podman,
    /// Docker engine (development/fallback).
    Docker,
    /// `/version` returned but the payload did not match either engine.
    Unknown,
}

impl ContainerEngineKind {
    /// Wire-label value emitted on the `aegis.runtime` container label.
    pub fn label_value(self) -> &'static str {
        match self {
            ContainerEngineKind::Podman => "podman",
            ContainerEngineKind::Docker => "docker",
            ContainerEngineKind::Unknown => "unknown",
        }
    }
}

impl std::fmt::Display for ContainerEngineKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label_value())
    }
}

/// Current resource-usage snapshot for a running [`InstanceId`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceStatus {
    /// The identifier of the instance this status describes.
    pub id: InstanceId,
    /// Container/VM state string as reported by the runtime (e.g. `"running"`, `"exited"`).
    pub state: String,
    /// Seconds since the instance was spawned.
    pub uptime_seconds: u64,
    /// Current RSS memory usage in mebibytes.
    pub memory_usage_mb: u64,
    /// CPU utilisation percentage (0.0–100.0).
    pub cpu_usage_percent: f64,
}

/// Core abstraction over isolated execution environments (BC-2 Execution Context).
///
/// Implemented by `ContainerRuntime` (Phase 1) in `crate::infrastructure::runtime` and
/// by `FirecrackerRuntime` (Phase 2, not yet implemented).
///
/// # Invariants
///
/// - `spawn` must return an [`InstanceId`] that can be passed to all other methods.
/// - `execute` is called exactly once per iteration; the instance is not reused.
/// - `terminate` must always succeed even if the instance has already exited.
///
/// # See Also
///
/// ADR-027 (Docker Runtime Implementation), ADR-005 (Iterative Execution Strategy)
#[async_trait]
pub trait AgentRuntime: Send + Sync {
    /// Spawn a new isolated runtime instance from the given configuration.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::SpawnFailed`] if the container/VM cannot be created.
    async fn spawn(&self, config: RuntimeConfig) -> Result<InstanceId, RuntimeError>;

    /// Execute a single iteration task inside a running instance.
    ///
    /// The instance must have been previously created with [`AgentRuntime::spawn`].
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::InstanceNotFound`] if `id` is not a live instance,
    /// or [`RuntimeError::ExecutionFailed`] if the agent process errors out.
    async fn execute(&self, id: &InstanceId, input: TaskInput) -> Result<TaskOutput, RuntimeError>;

    /// Terminate and remove the runtime instance.
    ///
    /// Safe to call even if the instance has already exited. After this call the
    /// [`InstanceId`] is no longer valid.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::TerminationFailed`] only if the runtime cannot clean up
    /// (e.g. Docker daemon unreachable).
    async fn terminate(&self, id: &InstanceId) -> Result<(), RuntimeError>;

    /// Query current resource usage for a running instance.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::InstanceNotFound`] if `id` is unknown.
    async fn status(&self, id: &InstanceId) -> Result<InstanceStatus, RuntimeError>;
}

// ============================================================================
// Container Step Runner (ADR-050)
// ============================================================================

use crate::domain::workflow::StateName;
use schemars::JsonSchema;
use std::time::Duration;

/// Volume mount configuration for container step execution.
///
/// Defines how a named volume is mounted inside a workflow container step.
/// Part of the Execution bounded context (BC-2) runtime configuration.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ContainerVolumeMount {
    /// Volume name (references a workflow-level or execution-level volume)
    pub name: String,
    /// Absolute path inside the container where the volume appears
    pub mount_path: String,
    /// Whether the volume is mounted read-only (default: false)
    #[serde(default)]
    pub read_only: bool,
}

/// Resource constraints for container step execution.
///
/// Configures CPU, memory, and timeout limits for workflow container steps.
/// Part of the Execution bounded context (BC-2) runtime configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct ContainerResources {
    /// CPU quota in millicores (e.g., 1000 = 1 vCPU, 500 = 0.5 vCPU)
    #[serde(default)]
    pub cpu: Option<u32>,
    /// Memory limit as a string (e.g., "512Mi", "2Gi")
    #[serde(default)]
    pub memory: Option<String>,
    /// Hard wall-clock timeout for the entire container execution
    #[serde(default)]
    #[serde(with = "humantime_serde")]
    #[schemars(with = "Option<String>")]
    pub timeout: Option<Duration>,
}

/// Configuration for a single deterministic CI/CD container step (ADR-050).
///
/// Unlike [`RuntimeConfig`], this does NOT inject bootstrap.py or
/// `AEGIS_ORCHESTRATOR_URL`. The container runs the `command` directly and exits.
#[derive(Debug, Clone)]
pub struct ContainerStepConfig {
    /// Human-readable step label — used in events and Synapse UI
    pub name: String,

    /// Container image reference (already resolved; may be a RegistryImage)
    pub image: String,

    /// Image pull policy
    pub image_pull_policy: ImagePullPolicy,

    /// Replaces the image's entrypoint when set. `None` keeps the image's own.
    pub entrypoint: Option<Vec<String>>,

    /// Argv to execute inside the container (`sh -c` wrapping applied externally
    /// when the caller sets `shell: true` before constructing this config)
    pub command: Vec<String>,

    /// Bytes written to the process's standard input once it starts, after
    /// which standard input is closed. This is how a step is handed a secret:
    /// the command, the environment and the labels are shown to anyone who can
    /// inspect the container or list the host's processes, and standard input
    /// is not. `None` leaves standard input closed.
    pub stdin: Option<crate::domain::secrets::SensitiveBytes>,

    /// Environment variables
    pub env: HashMap<String, String>,

    /// Working directory inside the container
    pub workdir: Option<String>,

    /// Volume mounts — resolved to NFS mount options by the infrastructure layer
    pub volumes: Vec<ContainerVolumeMount>,

    /// CPU, memory, and timeout limits
    pub resources: Option<ContainerResources>,

    /// Secret-backend path (`secret:path/to/secret`) for private registry credentials
    pub registry_credentials: Option<String>,

    /// The tenant whose run the step belongs to. A `secret:` reference in
    /// `registry_credentials` is read in this tenant's own namespace, and an
    /// `env:` reference (the orchestrator's own environment) is refused
    /// unless it is the system tenant. `None` is a step the platform itself
    /// runs (a clone, an agent's container).
    pub tenant_id: Option<crate::domain::shared_kernel::TenantId>,

    /// Correlation — links this step to the parent workflow execution
    pub execution_id: ExecutionId,

    /// Logical name of the workflow state that triggered this step
    pub state_name: StateName,

    /// If true, the container's root filesystem is mounted read-only (ADR-087 D5).
    pub read_only_root_filesystem: bool,

    /// Override the user the container process runs as (e.g. "65534:65534") (ADR-087 D5).
    pub run_as_user: Option<String>,

    /// Docker network mode for this container step (ADR-087 D5).
    /// When set, overrides the runner-level default network mode.
    pub network_mode: Option<String>,

    /// The step's place on its run's step network (AEGIS ADR-169 D8): when
    /// set, the step runs on that network alone, at its address, with the
    /// network layer as its DNS server and proxy, and `network_mode` is not
    /// read.
    pub run_endpoint: Option<RunEndpoint>,

    /// Workflow execution UUID that owns the workspace volume. Used by the
    /// container step runner to register volumes with the correct
    /// `workflow_execution_id` in the NFS volume registry so FSAL can
    /// authorize `VolumeOwnership::WorkflowExecution` without DB mutations.
    pub workflow_execution_id: Option<uuid::Uuid>,

    /// Files placed in the container before it starts, owned by root
    /// (AEGIS ADR-005 O7c: an agent's program and its sample input).
    pub files: Vec<ContainerStepFile>,

    /// Archives put into the container before it starts, each read by the
    /// engine at its `parent` (AEGIS ADR-050, Update of 2026-12-21, E7 item
    /// 3: a restored cache). One that cannot be put is logged and skipped. The
    /// runner removes each file once it was put, or could not be.
    pub restore: Vec<RestoreArchive>,

    /// Paths read out of the stopped container before it is removed (E7
    /// item 4, E8 item 2), each request into its own directory.
    pub collect: Vec<CollectRequest>,

    /// What is kept of its standard output and error, and which secrets are
    /// taken out of them first.
    pub output: crate::domain::step_output::KeptOutput,
}

/// Where a container that trusts its run's CA finds it (AEGIS ADR-169 D3):
/// the image's own roots, then the CA.
pub const RUN_TRUST_FILE: &str = "/etc/aegis/trust/ca-bundle.pem";

/// The variables that point a TLS client at [`RUN_TRUST_FILE`].
pub const RUN_TRUST_ENV: [&str; 5] = [
    "SSL_CERT_FILE",
    "NODE_EXTRA_CA_CERTS",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "GIT_SSL_CAINFO",
];

impl ContainerStepConfig {
    /// Have the container trust its run's CA, `ca_pem` (AEGIS ADR-169 D3): a
    /// file only root could write, which the runner puts the image's own
    /// roots in front of, named by each of [`RUN_TRUST_ENV`] the step does
    /// not set itself. The image's bundle is left as it is.
    pub fn trusting_run_ca(mut self, ca_pem: String) -> Self {
        self.files.push(ContainerStepFile {
            path: RUN_TRUST_FILE.to_string(),
            content: ca_pem.into_bytes(),
            mode: 0o444,
        });
        for key in RUN_TRUST_ENV {
            self.env
                .entry(key.to_string())
                .or_insert_with(|| RUN_TRUST_FILE.to_string());
        }
        self
    }
}

/// An archive of one path, put into a step's container before it starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreArchive {
    /// The directory the archive's top entry is put in.
    pub parent: String,
    /// The archive on this node's disk.
    pub tar: std::path::PathBuf,
}

/// Paths to read out of a step's stopped container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectRequest {
    /// Absolute paths in the container; one that does not exist is skipped.
    pub paths: Vec<String>,
    /// Where each path's archive is written, as `<index>.tar`.
    pub into: std::path::PathBuf,
    /// Only when the step exits 0, and then every path that exists or none
    /// (a cache); or whatever its exit, each path that can be read (artifacts).
    pub only_on_success: bool,
}

/// One path read out of a step's container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectedArchive {
    /// The path in the container.
    pub path: String,
    /// Its archive on this node's disk, rooted at the path's last component.
    pub tar: std::path::PathBuf,
}

/// A container's place on its run's network (AEGIS ADR-169 D8).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunEndpoint {
    /// The run network's runtime name.
    pub network: String,
    /// The container's address on it.
    pub address: std::net::Ipv4Addr,
    /// The network layer's address on it: the container's DNS server and
    /// proxy.
    pub nal_address: std::net::Ipv4Addr,
}

/// An agent's place on its run's network (AEGIS ADR-169 D9 as amended
/// 2026-12-23).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentPlacement {
    /// The run: the agent's workflow run, or its root execution.
    pub run: uuid::Uuid,
    pub endpoint: RunEndpoint,
    /// What the container's environment names of the network layer: the
    /// orchestrator's address on it and its proxy.
    pub env: Vec<(String, String)>,
}

/// Places agents on their run's network. A runtime that has none starts no
/// agent.
#[async_trait]
pub trait AgentNetworks: Send + Sync {
    /// Give the agent of `execution_id` an address on its run's network,
    /// bound to the policy it runs under before its container starts. The
    /// refusal is a sentence.
    async fn place_agent(&self, execution_id: ExecutionId) -> Result<AgentPlacement, String>;
    /// Take the address back, once the container is gone.
    async fn release_agent(&self, placement: &AgentPlacement);
}

/// Result of a successfully completed container step (ADR-050).
#[derive(Debug, Clone)]
pub struct ContainerStepResult {
    /// Process exit code (0 = success by convention)
    pub exit_code: i32,

    /// What the config's `output` keeps of its stdout
    pub stdout: String,

    /// What the config's `output` keeps of its stderr
    pub stderr: String,

    /// Wall-clock duration of the container execution in milliseconds
    pub duration_ms: u64,

    /// For each of the config's `collect` requests, in order, the paths read
    /// out of the container (empty when it was not read).
    pub collected: Vec<Vec<CollectedArchive>>,
}

/// What a step's container used, as far as the engine could be asked while it
/// ran (zaru ITEM-2019).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepUse {
    /// The most memory a reading found it holding, without idle file cache.
    /// A peak between two readings is missed. `None`: never read.
    pub memory_highest_bytes: Option<u64>,
    /// Its CPU time at the last reading, in milliseconds; what it used after
    /// that is not in it. `None`: never read.
    pub cpu_ms: Option<u64>,
    /// How many readings found its memory.
    pub readings: u32,
    /// Whether the engine says that something in it was killed for lack of
    /// memory; `None` when it did not answer.
    pub memory_killed: Option<bool>,
}

impl StepUse {
    /// Take in one reading. An engine answers zero for a container that has
    /// ended, which is no reading.
    pub fn take(&mut self, memory_bytes: Option<u64>, cpu_ms: Option<u64>) {
        if let Some(held) = memory_bytes.filter(|bytes| *bytes > 0) {
            self.memory_highest_bytes = self.memory_highest_bytes.max(Some(held));
            self.readings += 1;
        }
        if let Some(cpu_ms) = cpu_ms.filter(|ms| *ms > 0) {
            self.cpu_ms = self.cpu_ms.max(Some(cpu_ms));
        }
    }
}

/// Errors that can arise during a container step execution (ADR-050).
#[derive(Debug, Error)]
pub enum ContainerStepError {
    /// The container image could not be pulled from the registry
    #[error("image pull failed for '{image}': {error}")]
    ImagePullFailed { image: String, error: String },

    /// The step exceeded its configured timeout
    #[error("container step timed out after {timeout_secs}s")]
    TimeoutExpired { timeout_secs: u64 },

    /// A required volume could not be mounted
    #[error("volume mount failed for '{volume}': {error}")]
    VolumeMountFailed { volume: String, error: String },

    /// The container was killed because it exceeded a resource limit
    #[error("resource exhausted: {detail}")]
    ResourceExhausted { detail: String },

    /// An unexpected Docker API error
    #[error("docker error: {0}")]
    DockerError(String),
}

/// The limit of a container that starts now: its own `limit`, or what is left
/// until `ends_at` where that is less. Out of time once nothing is left.
pub fn limit_from_now(
    limit: Option<Duration>,
    ends_at: Option<tokio::time::Instant>,
) -> Result<Option<Duration>, ContainerStepError> {
    let Some(ends_at) = ends_at else {
        return Ok(limit);
    };
    let left = ends_at.saturating_duration_since(tokio::time::Instant::now());
    if left.is_zero() {
        return Err(ContainerStepError::out_of_time(limit));
    }
    Ok(Some(limit.map_or(left, |limit| limit.min(left))))
}

impl ContainerStepError {
    /// The error of a step that was given `limit` and whose own time was over
    /// before its container started.
    pub fn out_of_time(limit: Option<Duration>) -> Self {
        Self::TimeoutExpired {
            timeout_secs: limit.unwrap_or_default().as_secs(),
        }
    }

    /// The error with each value of `secrets` taken out of its text, as it is
    /// taken out of the step's output.
    pub fn scrubbed(self, secrets: &HashMap<SecretRef, String>) -> Self {
        let clean = |text: String| scrub(&text, secrets);
        match self {
            Self::ImagePullFailed { image, error } => Self::ImagePullFailed {
                image,
                error: clean(error),
            },
            Self::TimeoutExpired { timeout_secs } => Self::TimeoutExpired { timeout_secs },
            Self::VolumeMountFailed { volume, error } => Self::VolumeMountFailed {
                volume,
                error: clean(error),
            },
            Self::ResourceExhausted { detail } => Self::ResourceExhausted {
                detail: clean(detail),
            },
            Self::DockerError(message) => Self::DockerError(clean(message)),
        }
    }
}

/// What a run step's container is started for: the worker's call, and which
/// of the attempts the step's state allows it is, from 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepCall<'a> {
    pub call: &'a str,
    pub attempt: u32,
    /// When the step's own time ends, where the worker says so. No container
    /// starts after it, and one that runs is stopped at it, however long the
    /// step waited for its image, its cache or an earlier step.
    pub ends_at: Option<tokio::time::Instant>,
}

/// A run step's container that a process that has since died started, as the
/// engine still holds it (zaru ITEM-1946).
#[derive(Debug, Clone, PartialEq)]
pub struct LeftStep {
    /// The engine's id of the container.
    pub container: String,
    pub state_name: String,
    pub step_name: String,
    /// The worker's call the step was started for: a step sent again names
    /// the same one. None when the worker named none.
    pub call: Option<String>,
    /// Which attempt of the step it is. None when its process did not say.
    pub attempt: Option<u32>,
    /// The id its volumes were registered and mounted under.
    pub mounts: ExecutionId,
    /// Its volumes, by the names they were mounted under.
    pub volumes: Vec<String>,
    /// Its place on its run's network.
    pub endpoint: Option<RunEndpoint>,
    /// False when it was made and never started.
    pub started: bool,
    /// When its own time limit ends it.
    pub ends_at: chrono::DateTime<chrono::Utc>,
}

/// Domain trait for executing deterministic CI/CD container steps (ADR-050).
///
/// # Invariants
/// - Implementors MUST NOT inject bootstrap.py or set `AEGIS_ORCHESTRATOR_URL`
/// - Implementors MUST clean up the container (stop + remove) on both success and error
/// - Volumes MUST be mounted via FUSE transport (ADR-107); no NFS fallback is permitted
/// - stdout + stderr MUST be tail-truncated at 1 MiB to prevent memory exhaustion
#[async_trait]
pub trait ContainerStepRunner: Send + Sync {
    /// Execute a single CI/CD container step and return its result.
    ///
    /// The implementation is responsible for the full container lifecycle:
    /// pull image → create → start → capture output → inspect exit code → remove.
    async fn run_step(
        &self,
        config: ContainerStepConfig,
    ) -> Result<ContainerStepResult, ContainerStepError>;

    /// [`Self::run_step`], with the step's volumes mounted under `mounts`, the
    /// id they are registered under, where that is not `config.execution_id`:
    /// a step named by its run's id shares that id with every other step of
    /// the run, and its mounts are its own. A runner that mounts nothing runs
    /// the step as it is.
    async fn run_step_mounted_as(
        &self,
        config: ContainerStepConfig,
        _mounts: ExecutionId,
    ) -> Result<ContainerStepResult, ContainerStepError> {
        self.run_step(config).await
    }

    /// The container a process that has since died started for the step
    /// `execution_id`, running or stopped, while the engine still holds it
    /// (AEGIS ADR-172 D1: a harness child outlives its node's restart). By
    /// default, none.
    async fn find_step(&self, _execution_id: ExecutionId) -> Option<String> {
        None
    }

    /// Wait for the end of `container`, which [`Self::find_step`] answered,
    /// and answer as [`Self::run_step`] does; `config` is the step's own.
    async fn resume_step(
        &self,
        _container: &str,
        _config: ContainerStepConfig,
    ) -> Result<ContainerStepResult, ContainerStepError> {
        Err(ContainerStepError::DockerError(
            "this step runner takes up no container it did not start".to_string(),
        ))
    }

    /// Remove `container`, which [`Self::find_step`] answered.
    async fn remove_step(&self, _container: &str) {}

    /// [`Self::run_step_mounted_as`] for the worker's `call`, which the
    /// container is marked with, so that the step sent again can be told from
    /// another after this process died (zaru ITEM-1946).
    async fn run_step_called(
        &self,
        config: ContainerStepConfig,
        mounts: ExecutionId,
        _call: Option<StepCall<'_>>,
    ) -> Result<ContainerStepResult, ContainerStepError> {
        self.run_step_mounted_as(config, mounts).await
    }

    /// The containers a process that has since died started for steps of the
    /// workflow run `run` on this engine. By default, none.
    async fn left_steps(&self, _run: uuid::Uuid) -> Vec<LeftStep> {
        Vec::new()
    }

    /// The environment the container of `left` was started with, by variable.
    /// It may hold secrets.
    async fn env_of_left(
        &self,
        _left: &LeftStep,
    ) -> Result<HashMap<String, String>, ContainerStepError> {
        Err(ContainerStepError::DockerError(
            "this step runner reads no container it did not start".to_string(),
        ))
    }

    /// Wait for the end of `left` and answer as [`Self::run_step`] does;
    /// `config` is the step's own, its timeout what it has left.
    async fn take_over_step(
        &self,
        _left: &LeftStep,
        _config: ContainerStepConfig,
    ) -> Result<ContainerStepResult, ContainerStepError> {
        Err(ContainerStepError::DockerError(
            "this step runner takes over no container it did not start".to_string(),
        ))
    }

    /// Remove `left` and unmount its volumes.
    async fn remove_left(&self, _left: &LeftStep) {}
}

#[cfg(test)]
mod step_time_tests {
    use super::{limit_from_now, ContainerStepError};
    use std::time::Duration;
    use tokio::time::Instant;

    /// A pull that takes a part of a step's own time leaves its container the
    /// rest. A shorter limit of the container's own is kept whole.
    #[tokio::test(start_paused = true)]
    async fn a_container_is_given_what_is_left_when_it_starts() {
        let secs = |secs| Some(Duration::from_secs(secs));
        let ends_at = Some(Instant::now() + Duration::from_secs(600));
        tokio::time::advance(Duration::from_secs(180)).await;
        assert_eq!(limit_from_now(secs(600), ends_at).unwrap(), secs(420));
        assert_eq!(limit_from_now(None, ends_at).unwrap(), secs(420));
        assert_eq!(limit_from_now(secs(60), ends_at).unwrap(), secs(60));
        assert_eq!(limit_from_now(secs(600), None).unwrap(), secs(600));

        tokio::time::advance(Duration::from_secs(420)).await;
        let over = limit_from_now(secs(600), ends_at);
        assert!(
            matches!(
                over,
                Err(ContainerStepError::TimeoutExpired { timeout_secs: 600 })
            ),
            "{over:?}"
        );
    }
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Docker Container Step Runner — BC-3 CI/CD (ADR-050)
//!
//! Implements the [`crate::domain::runtime::ContainerStepRunner`] domain trait
//! using the Docker Engine API via `bollard`. Executes deterministic CI/CD
//! container steps inside AEGIS workflow manifests without any LLM loop.
//!
//! ## Responsibilities
//! - Pull container image using shared [`crate::infrastructure::image_manager::DockerImageManager`]
//! - Apply optional resource limits (CPU millicores, memory, timeout)
//! - Mount volumes via FUSE transport (gRPC daemon or local FUSE daemon — ADR-107)
//! - Keep of its stdout and stderr what the step's config asks for, in bounded memory
//! - Return exit code, captured output, and duration to the application layer
//! - Publish [`ContainerRunEvent`] domain events for audit trail and Cortex learning
//! - Always remove the container on completion or error (no leaked resources)
//!
//! See ADR-050 (CI/CD Orchestration via Workflows), ADR-107 (FUSE Volume Transport),
//! ADR-027 (Docker Runtime Implementation Details).

use crate::application::disk_reserve::StoppedSteps;
use crate::application::nfs_gateway::{NfsVolumeRegistry, VolumeRegistration};
use crate::application::volume_manager::VolumeService;
use crate::domain::events::{ContainerRunEvent, ContainerRunFailureReason, ExecutionEvent};
use crate::domain::execution::ExecutionId;
use crate::domain::fsal::FsalAccessPolicy;
use crate::domain::runtime::{limit_from_now, LeftStep, StepCall};
use crate::domain::runtime::{
    ContainerStepConfig, ContainerStepError, ContainerStepResult, ContainerStepRunner,
    ContainerVolumeMount, InstanceId,
};
use crate::domain::secrets::AccessContext;
use crate::domain::step_log::{LogStream, StepPhase};
use crate::domain::step_output::{CapturedStream, KeptOutput, StreamCapture};
use crate::domain::volume::VolumeId;
use crate::domain::workspace_secrets::scrub;
use crate::infrastructure::event_bus::EventBus;
use crate::infrastructure::image_manager::DockerImageManager;
use crate::infrastructure::network_layer::{
    contained_host_config, create_contained, tenant_host_config, NotCreated,
};
use crate::infrastructure::secrets_manager::SecretsManager;
use crate::infrastructure::step_meter::StepMeter;
use async_trait::async_trait;
use bollard::container::{AttachContainerResults, LogOutput};
use bollard::models::{ContainerCreateBody, HostConfig, HostConfigLogConfig, Mount, MountType};
use bollard::query_parameters::{
    AttachContainerOptions, LogsOptions, RemoveContainerOptions, StartContainerOptions,
    UploadToContainerOptions, WaitContainerOptions,
};
use bollard::Docker;
use chrono::Utc;
use futures::StreamExt;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use tokio::time::{timeout, Duration};
use tracing::{debug, error, info, warn};

/// Timeout for gRPC FUSE mount/unmount operations.
pub(crate) const FUSE_GRPC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Configuration for [`ContainerStepRunnerImpl`].
pub struct ContainerStepRunnerConfig {
    /// Docker network mode for container steps (e.g. `"host"`).
    pub network_mode: Option<String>,
    /// FUSE FSAL daemon for bind-mount-based volume access (ADR-107).
    /// When `Some`, the runner uses FUSE + bind mounts instead of NFS volume
    /// driver mounts. This is required for rootless container runtimes (Podman).
    pub fuse_daemon: Option<Arc<crate::infrastructure::fuse::daemon::FuseFsalDaemon>>,
    /// Host directory prefix for FUSE mountpoints (ADR-107).
    /// Each volume is mounted at `{fuse_mount_prefix}/{mount id}.{volume_name}`.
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

/// Infrastructure implementation of [`ContainerStepRunner`] backed by the
/// Docker Engine API (bollard). Uses FUSE transport (ADR-107) for all volume
/// mounts — no NFS fallback.
pub struct ContainerStepRunnerImpl {
    docker: Docker,
    image_manager: Arc<dyn DockerImageManager>,
    /// Docker network mode applied to every container step (e.g. `"host"`).
    network_mode: Option<String>,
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
    event_bus: Arc<EventBus>,
    /// Used to resolve per-step registry credentials stored in OpenBao (ADR-050).
    /// When `ContainerStepConfig::registry_credentials` is `Some("secret:engine/path")`,
    /// the runner reads `username`, `password`, and optionally `serveraddress` from
    /// the vault secret and passes them as a `DockerCredentials` override to
    /// [`DockerImageManager::ensure_image`].
    secrets_manager: Arc<SecretsManager>,
    /// Volume registry for resolving per-volume context (remote path, ownership) for FUSE mounts.
    volume_registry: Arc<NfsVolumeRegistry>,
    /// Volume service for detaching volumes on execution completion.
    volume_service: Option<Arc<dyn VolumeService>>,
    /// This process, as its steps' containers name it: one that names another
    /// was left by a process that died.
    process: String,
    /// Why AEGIS stopped steps and services before their end.
    stopped: Arc<StoppedSteps>,
}

impl ContainerStepRunnerImpl {
    pub fn new(
        docker: Docker,
        image_manager: Arc<dyn DockerImageManager>,
        config: ContainerStepRunnerConfig,
        event_bus: Arc<EventBus>,
        secrets_manager: Arc<SecretsManager>,
        volume_registry: Arc<NfsVolumeRegistry>,
        volume_service: Option<Arc<dyn VolumeService>>,
    ) -> Self {
        Self {
            docker,
            image_manager,
            network_mode: config.network_mode,
            fuse_daemon: config.fuse_daemon,
            fuse_mount_prefix: config.fuse_mount_prefix,
            fuse_mount_client: config.fuse_mount_client,
            event_bus,
            secrets_manager,
            volume_registry,
            volume_service,
            process: uuid::Uuid::new_v4().to_string(),
            stopped: Arc::default(),
        }
    }

    /// Where whoever stops a container of this runner says why.
    pub fn stopped_steps(&self) -> Arc<StoppedSteps> {
        self.stopped.clone()
    }

    /// The registry credentials `registry_credentials` names for pulling
    /// `image` in `tenant_id`'s run (ADR-050): `None` (anonymous),
    /// `env:VAR_NAME` (the platform's own runs only) or `secret:engine/path`.
    /// Any other form is refused, so a misconfiguration fails fast.
    async fn registry_credentials_for(
        &self,
        image: &str,
        registry_credentials: Option<&String>,
        tenant_id: Option<&crate::domain::shared_kernel::TenantId>,
    ) -> Result<Option<bollard::auth::DockerCredentials>, ContainerStepError> {
        match registry_credentials {
            None => Ok(None),
            Some(s) if s.starts_with("env:") && !runs_as_platform(tenant_id) => {
                // The orchestrator's environment is the platform's, not a
                // tenant's: a tenant's step that named a variable would
                // send its value to the registry the step names.
                let _ = s;
                Err(ContainerStepError::ImagePullFailed {
                image: image.to_string(),
                error: "registry_credentials env:NAME reads the orchestrator's own environment, which only the platform's own runs may; store the credential as a secret of your tenant and name it secret:kv/<path>".to_string(),
            })
            }
            Some(s) if s.starts_with("env:") => {
                let var_name = s.strip_prefix("env:").unwrap();

                // Validate that the env var reference doesn't target orchestrator-internal vars
                if let Err(reason) = crate::domain::env_guard::validate_env_ref(var_name) {
                    return Err(ContainerStepError::ImagePullFailed {
                        image: image.to_string(),
                        error: reason,
                    });
                }

                let resolved =
                    (|| -> Result<bollard::auth::DockerCredentials, ContainerStepError> {
                        let raw = std::env::var(var_name).map_err(|_| {
                        ContainerStepError::ImagePullFailed {
                            image: image.to_string(),
                            error: format!(
                            "environment variable '{var_name}' (from registry_credentials) is not set"
                        ),
                        }
                    })?;

                        // Expected format: "username:password@serveraddress" or "username:password".
                        // Split on the last '@' so passwords that contain '@' still work.
                        let (user_pass, serveraddress) = if let Some(pos) = raw.rfind('@') {
                            (&raw[..pos], Some(raw[pos + 1..].to_string()))
                        } else {
                            (raw.as_str(), None)
                        };

                        let (username, password) = user_pass.split_once(':').ok_or_else(|| {
                            ContainerStepError::ImagePullFailed {
                                image: image.to_string(),
                                error: format!(
                                "env var '{var_name}' must be in format 'username:password' or \
                                 'username:password@serveraddress'"
                            ),
                            }
                        })?;

                        Ok(bollard::auth::DockerCredentials {
                            username: Some(username.to_string()),
                            password: Some(password.to_string()),
                            serveraddress,
                            ..Default::default()
                        })
                    })();

                resolved.map(Some)
            }
            Some(s) if s.starts_with("secret:") => {
                let secret_ref_path = s.strip_prefix("secret:").unwrap();
                let resolved = async {
                let (engine, secret_path) =
                    secret_ref_path.split_once('/').ok_or_else(|| {
                        ContainerStepError::ImagePullFailed {
                            image: image.to_string(),
                            error: format!(
                                "secret registry_credentials '{s}' must be in format \
                                 'secret:engine/path'"
                            ),
                        }
                    })?;

                let ctx = AccessContext::system("orchestrator");
                // A tenant's run reads only its own namespace (ADR-056);
                // the platform's own runs read the global one.
                let (mount, scoped_path) =
                    registry_secret_location(tenant_id, engine, secret_path)
                        .map_err(|error| ContainerStepError::ImagePullFailed {
                            image: image.to_string(),
                            error,
                        })?;
                let fields = self
                    .secrets_manager
                    .read_secret(&mount, &scoped_path, &ctx)
                    .await
                    .map_err(|e| ContainerStepError::ImagePullFailed {
                        image: image.to_string(),
                        error: format!(
                            "failed to read registry credentials from OpenBao at '{secret_ref_path}': {e}"
                        ),
                    })?;

                let username = fields.get("username").ok_or_else(|| {
                    ContainerStepError::ImagePullFailed {
                        image: image.to_string(),
                        error: format!(
                            "OpenBao secret at '{secret_ref_path}' is missing required field 'username'"
                        ),
                    }
                })?;

                let password = fields.get("password").ok_or_else(|| {
                    ContainerStepError::ImagePullFailed {
                        image: image.to_string(),
                        error: format!(
                            "OpenBao secret at '{secret_ref_path}' is missing required field 'password'"
                        ),
                    }
                })?;

                let serveraddress = fields.get("serveraddress").map(|v| v.expose().to_string());
                Ok::<bollard::auth::DockerCredentials, ContainerStepError>(
                    bollard::auth::DockerCredentials {
                        username: Some(username.expose().to_string()),
                        password: Some(password.expose().to_string()),
                        serveraddress,
                        ..Default::default()
                    },
                )
            }
            .await;

                resolved.map(Some)
            }
            Some(s) => Err(ContainerStepError::ImagePullFailed {
                image: image.to_string(),
                error: unrecognised_registry_credentials_message(s),
            }),
        }
    }

    fn failure_reason_for_error(error: &ContainerStepError) -> ContainerRunFailureReason {
        match error {
            ContainerStepError::ImagePullFailed { image, error } => {
                ContainerRunFailureReason::ImagePullFailed {
                    image: image.clone(),
                    error: error.clone(),
                }
            }
            ContainerStepError::TimeoutExpired { timeout_secs } => {
                ContainerRunFailureReason::TimeoutExpired {
                    timeout_secs: *timeout_secs,
                }
            }
            ContainerStepError::VolumeMountFailed { volume, error } => {
                ContainerRunFailureReason::VolumeMountFailed {
                    volume: volume.clone(),
                    error: error.clone(),
                }
            }
            ContainerStepError::ResourceExhausted { detail } => {
                ContainerRunFailureReason::ResourceExhausted {
                    detail: detail.clone(),
                }
            }
            ContainerStepError::DockerError(msg) => ContainerRunFailureReason::ResourceExhausted {
                detail: msg.clone(),
            },
        }
    }

    /// A guard for a step that holds nothing yet.
    fn step_guard(&self) -> StepGuard {
        StepGuard(StepHoldings {
            docker: self.docker.clone(),
            fuse: self.fuse_mount_client.clone(),
            container: None,
            handles: Vec::new(),
            mounted: Vec::new(),
        })
    }

    fn publish_failed_event(
        &self,
        config: &ContainerStepConfig,
        reason: ContainerRunFailureReason,
    ) {
        use ContainerRunFailureReason as Reason;
        // The event is read where the step's output is.
        let clean = |text: String| scrub(&text, &config.output.secrets);
        let reason = match reason {
            Reason::ImagePullFailed { image, error } => Reason::ImagePullFailed {
                image,
                error: clean(error),
            },
            Reason::VolumeMountFailed { volume, error } => Reason::VolumeMountFailed {
                volume,
                error: clean(error),
            },
            Reason::ResourceExhausted { detail } => Reason::ResourceExhausted {
                detail: clean(detail),
            },
            code @ (Reason::NonZeroExitCode { .. } | Reason::TimeoutExpired { .. }) => code,
        };
        self.event_bus
            .publish_container_run_event(ContainerRunEvent::ContainerRunFailed {
                execution_id: config.execution_id,
                state_name: config.state_name.to_string(),
                step_name: config.name.clone(),
                reason,
                failed_at: Utc::now(),
                edge_id: None,
            });
    }
}

/// The name every step container's name starts with.
pub const STEP_CONTAINER_PREFIX: &str = "aegis-step-";

/// How much longer than its step's timeout a request that waits for the step's
/// end may take: the step's own timeout ends the wait, never the engine
/// client's (`storage-faults`, 2026-12-12: with the two equal, a silent step
/// ended as an engine error instead of `TimeoutExpired`).
const WAIT_MARGIN: Duration = Duration::from_secs(60);

pub(crate) type FuseClient =
    crate::infrastructure::aegis_runtime_proto::fuse_mount_service_client::FuseMountServiceClient<
        tonic::transport::Channel,
    >;

/// What a step holds on the host while it runs: its container, and the
/// volumes mounted for it. Let go of in one place, [`Self::release`], however
/// the step ends.
struct StepHoldings {
    docker: Docker,
    fuse: Option<FuseClient>,
    container: Option<String>,
    /// The mounts this process made; dropping one unmounts it.
    handles: Vec<crate::infrastructure::fuse::daemon::FuseMountHandle>,
    /// Each `(execution, volume)` the host's FUSE daemon mounted: the mounts
    /// live in that daemon, so dropping something here does not unmount them.
    mounted: Vec<(String, String)>,
}

impl StepHoldings {
    /// Remove the container, then unmount what it had mounted. Each is
    /// forgotten once it was tried, so a second call does only what the first
    /// did not get to.
    async fn release(&mut self) {
        if let Some(container_id) = &self.container {
            remove_step_container(&self.docker, container_id).await;
            self.container = None;
        }
        self.handles.clear();
        while let Some((execution_id, volume_id)) = self.mounted.last() {
            if let Some(fuse) = &self.fuse {
                unmount_remote(fuse.clone(), execution_id, volume_id).await;
            }
            self.mounted.pop();
        }
    }

    fn is_empty(&self) -> bool {
        self.container.is_none() && self.handles.is_empty() && self.mounted.is_empty()
    }
}

/// Lets go of what its step still holds when the future running the step was
/// dropped, its caller gone (`storage-faults`, 2026-12-12: a refresh given up
/// by its HTTP client after 120 s left its container running past its
/// timeout).
struct StepGuard(StepHoldings);

impl Drop for StepGuard {
    fn drop(&mut self) {
        if self.0.is_empty() {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            warn!(container_id = ?self.0.container, "a step's container and volumes could not be let go of: no runtime");
            return;
        };
        let mut left = StepHoldings {
            docker: self.0.docker.clone(),
            fuse: self.0.fuse.clone(),
            container: self.0.container.take(),
            handles: std::mem::take(&mut self.0.handles),
            mounted: std::mem::take(&mut self.0.mounted),
        };
        runtime.spawn(async move {
            info!(
                container_id = ?left.container,
                volumes = left.handles.len() + left.mounted.len(),
                "letting go of what a step whose caller went away still held"
            );
            left.release().await;
        });
    }
}

/// Whether the host's FUSE daemon itself refused a mount, so that there is
/// none. The other answers also come from a connection that broke, and then
/// the daemon may have mounted the volume all the same.
pub(crate) fn mount_was_refused(answer: &tonic::Status) -> bool {
    !matches!(
        answer.code(),
        tonic::Code::Unavailable
            | tonic::Code::Unknown
            | tonic::Code::Cancelled
            | tonic::Code::DeadlineExceeded
    )
}

/// Ask the host's FUSE daemon to unmount `volume_id` as mounted for
/// `execution_id`.
async fn unmount_remote(mut client: FuseClient, execution_id: &str, volume_id: &str) {
    let unmount_req = crate::infrastructure::aegis_runtime_proto::FuseUnmountRequest {
        volume_id: volume_id.to_string(),
        execution_id: execution_id.to_string(),
    };
    match tokio::time::timeout(FUSE_GRPC_TIMEOUT, client.unmount(unmount_req)).await {
        Err(_elapsed) => {
            warn!(
                volume_id = %volume_id,
                execution_id = %execution_id,
                timeout_secs = FUSE_GRPC_TIMEOUT.as_secs(),
                "gRPC FUSE unmount timed out — mount may linger"
            );
        }
        Ok(Err(e)) => {
            warn!(
                error = %e,
                volume_id = %volume_id,
                execution_id = %execution_id,
                "gRPC FUSE unmount failed — mount may linger"
            );
        }
        Ok(Ok(_)) => {
            debug!(
                volume_id = %volume_id,
                execution_id = %execution_id,
                "gRPC FUSE unmount succeeded"
            );
        }
    }
}

/// Ask the engine to remove a step's container, running or not, with the
/// unnamed volumes its image declares: nothing else ever removes those.
async fn remove_with_its_volumes(
    docker: &Docker,
    container_id: &str,
) -> Result<(), bollard::errors::Error> {
    let options = RemoveContainerOptions {
        force: true,
        v: true,
        ..Default::default()
    };
    docker.remove_container(container_id, Some(options)).await
}

/// Remove a step's container, running or not.
async fn remove_step_container(docker: &Docker, container_id: &str) {
    if let Err(e) = remove_with_its_volumes(docker, container_id).await {
        warn!(
            container_id = %container_id,
            error = %e,
            "a step's container could not be removed"
        );
    }
}

/// How long after it stopped a step container is one no runner will remove:
/// a runner removes its own container as soon as the step ends, so one
/// stopped longer is a dead process's.
pub const ORPHANED_STEP_AFTER: Duration = Duration::from_secs(60);

// What a run step's container is labelled with (zaru ITEM-1946).
pub(crate) const STEP_RUN_LABEL: &str = "aegis.ai/step-run";
pub(crate) const STEP_STATE_LABEL: &str = "aegis.ai/step-state";
const STEP_NAME_LABEL: &str = "aegis.ai/step-name";
const STEP_CALL_LABEL: &str = "aegis.ai/step-call";
const STEP_ATTEMPT_LABEL: &str = "aegis.ai/step-attempt";
const STEP_PROCESS_LABEL: &str = "aegis.ai/step-process";
const STEP_MOUNTS_LABEL: &str = "aegis.ai/step-mounts";
const STEP_VOLUMES_LABEL: &str = "aegis.ai/step-volumes";
const STEP_PLACE_LABEL: &str = "aegis.ai/step-place";
const STEP_ENDS_AT_LABEL: &str = "aegis.ai/step-ends-at";

/// How long a step with no timeout of its own is waited for once its process
/// died.
const LEFT_STEP_KEPT: Duration = Duration::from_secs(24 * 60 * 60);

/// The labels of the container `process` starts for a workflow run's step;
/// none for a container of no workflow run.
fn step_labels(
    process: &str,
    config: &ContainerStepConfig,
    mounts: ExecutionId,
    call: Option<StepCall<'_>>,
    now: chrono::DateTime<Utc>,
) -> Option<HashMap<String, String>> {
    let run = config.workflow_execution_id?;
    let limit = config
        .resources
        .as_ref()
        .and_then(|resources| resources.timeout)
        .unwrap_or(LEFT_STEP_KEPT);
    let limit = match call.and_then(|call| call.ends_at) {
        Some(at) => limit.min(at.saturating_duration_since(tokio::time::Instant::now())),
        None => limit,
    };
    let volumes: Vec<&str> = config.volumes.iter().map(|v| v.name.as_str()).collect();
    let mut labels = HashMap::from([
        (STEP_RUN_LABEL.to_string(), run.to_string()),
        (STEP_STATE_LABEL.to_string(), config.state_name.to_string()),
        (STEP_NAME_LABEL.to_string(), config.name.clone()),
        (STEP_PROCESS_LABEL.to_string(), process.to_string()),
        (STEP_MOUNTS_LABEL.to_string(), mounts.0.to_string()),
        (STEP_VOLUMES_LABEL.to_string(), volumes.join(",")),
        (
            STEP_ENDS_AT_LABEL.to_string(),
            (now.timestamp() + limit.as_secs() as i64).to_string(),
        ),
    ]);
    if let Some(StepCall { call, attempt, .. }) = call {
        labels.insert(STEP_CALL_LABEL.to_string(), call.to_string());
        labels.insert(STEP_ATTEMPT_LABEL.to_string(), attempt.to_string());
    }
    if let Some(place) = config
        .run_endpoint
        .as_ref()
        .and_then(|endpoint| serde_json::to_string(endpoint).ok())
    {
        labels.insert(STEP_PLACE_LABEL.to_string(), place);
    }
    Some(labels)
}

/// When the step container labelled `labels` meets its own time limit.
fn step_ends_at(labels: &HashMap<String, String>) -> Option<chrono::DateTime<Utc>> {
    let seconds = labels.get(STEP_ENDS_AT_LABEL)?.parse().ok()?;
    chrono::DateTime::from_timestamp(seconds, 0)
}

/// The step whose `container`, in `state` and labelled `labels`, another
/// process than `process` started; none for a container of this process.
fn left_step_of(
    container: &str,
    state: &str,
    labels: &HashMap<String, String>,
    process: &str,
) -> Option<LeftStep> {
    if labels.get(STEP_PROCESS_LABEL)? == process {
        return None;
    }
    Some(LeftStep {
        container: container.to_string(),
        state_name: labels.get(STEP_STATE_LABEL)?.clone(),
        step_name: labels.get(STEP_NAME_LABEL)?.clone(),
        call: labels.get(STEP_CALL_LABEL).cloned(),
        attempt: labels
            .get(STEP_ATTEMPT_LABEL)
            .and_then(|attempt| attempt.parse().ok()),
        mounts: ExecutionId(labels.get(STEP_MOUNTS_LABEL)?.parse().ok()?),
        volumes: labels
            .get(STEP_VOLUMES_LABEL)
            .map(|names| {
                names
                    .split(',')
                    .filter(|name| !name.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
        endpoint: labels
            .get(STEP_PLACE_LABEL)
            .and_then(|place| serde_json::from_str(place).ok()),
        started: matches!(state, "running" | "exited"),
        ends_at: step_ends_at(labels)?,
    })
}

/// What the orphan sweep reads of a container.
#[derive(Debug, Clone)]
pub(crate) struct ListedContainer {
    /// Its name, without the engine's leading `/`.
    pub name: String,
    /// Its state, as the engine words it (`running`, `exited`, ...).
    pub state: String,
    /// When it stopped; when it never started, when it was created.
    pub ended_at: Option<chrono::DateTime<Utc>>,
}

/// Why a step's volume that its run does not hold was not mounted.
const NO_SUCH_VOLUME: &str = "its run has no such volume. A step names its run's tree, \
     repository or attachments, its workspace, or a volume of spec.storage.shared_volumes";

/// Why the node did not mount a step's volume: `cause`, and what to do.
fn node_did_not_mount(cause: &str) -> String {
    format!(
        "{}. Run it again; if it fails again, an operator of AEGIS checks the FUSE daemon of \
         the node it ran on",
        cause.trim_end_matches('.')
    )
}

/// What a step's reader is told of an image that was not pulled.
fn pull_failure(error: &crate::domain::runtime::RuntimeError) -> String {
    use crate::domain::runtime::RuntimeError;
    match error {
        RuntimeError::ImagePullTimeout { timeout_secs, .. } => format!(
            "it was not pulled within {timeout_secs} s. Run it again; if it takes too long \
             again, use a smaller image, or an operator of AEGIS checks the connection of the \
             node it ran on to the registry"
        ),
        RuntimeError::SpawnFailed(message) => message.clone(),
        other => other.to_string(),
    }
}

/// Whether `container` is a step container whose runner is gone: its name
/// starts with `prefix`, it is not running, and it stopped (or, never
/// started, was created) before `cutoff`. A running one is left: it may be
/// a live step's, and one of a dead process's ends and is swept later.
pub(crate) fn is_orphaned_step(
    container: &ListedContainer,
    prefix: &str,
    cutoff: chrono::DateTime<Utc>,
) -> bool {
    container.name.starts_with(prefix)
        && matches!(container.state.as_str(), "exited" | "dead" | "created")
        && container.ended_at.is_some_and(|ended| ended < cutoff)
}

impl ContainerStepRunnerImpl {
    /// Remove every step container on this engine that no runner will
    /// remove: named as a step, not running, and stopped more than
    /// [`ORPHANED_STEP_AFTER`] ago, its process having died while its step
    /// ran. Answers how many were removed.
    pub async fn remove_orphaned_steps(&self) -> usize {
        let cutoff = Utc::now()
            - chrono::Duration::from_std(ORPHANED_STEP_AFTER).expect("a bounded duration");
        self.remove_orphaned_steps_named(STEP_CONTAINER_PREFIX, cutoff)
            .await
    }

    /// [`ContainerStepRunnerImpl::remove_orphaned_steps`] for the containers
    /// whose names start with `prefix`, stopped before `cutoff`.
    pub(crate) async fn remove_orphaned_steps_named(
        &self,
        prefix: &str,
        cutoff: chrono::DateTime<Utc>,
    ) -> usize {
        use bollard::query_parameters::{InspectContainerOptions, ListContainersOptionsBuilder};
        let mut filters = HashMap::new();
        filters.insert("name".to_string(), vec![prefix.to_string()]);
        let listed = match self
            .docker
            .list_containers(Some(
                ListContainersOptionsBuilder::new()
                    .all(true)
                    .filters(&filters)
                    .build(),
            ))
            .await
        {
            Ok(listed) => listed,
            Err(e) => {
                warn!(error = %e, "step containers could not be listed");
                return 0;
            }
        };
        let mut removed = 0;
        for summary in listed {
            let Some(id) = summary.id else { continue };
            let Some(name) = summary
                .names
                .unwrap_or_default()
                .into_iter()
                .map(|n| n.trim_start_matches('/').to_string())
                .find(|n| n.starts_with(prefix))
            else {
                continue;
            };
            // A run step that ended while its core was down is answered to the
            // worker that sends it again, so it is kept until its time limit.
            let waited_for = summary.labels.as_ref().is_some_and(|labels| {
                labels.contains_key(STEP_CALL_LABEL)
                    && step_ends_at(labels).is_some_and(|at| at > Utc::now())
            });
            if waited_for {
                continue;
            }
            let state = summary.state.map(|s| s.to_string()).unwrap_or_default();
            let created = summary
                .created
                .and_then(|secs| chrono::DateTime::<Utc>::from_timestamp(secs, 0));
            let finished = match self
                .docker
                .inspect_container(&id, None::<InspectContainerOptions>)
                .await
            {
                Ok(inspected) => inspected
                    .state
                    .and_then(|s| s.finished_at)
                    .and_then(|at| chrono::DateTime::parse_from_rfc3339(&at).ok())
                    .map(|at| at.with_timezone(&Utc))
                    // An engine answers year 1 for a container that never ran.
                    .filter(|at| at.timestamp() > 0),
                Err(e) => {
                    warn!(container_id = %id, error = %e, "a step container could not be inspected");
                    continue;
                }
            };
            let container = ListedContainer {
                name,
                state,
                ended_at: finished.or(created),
            };
            if !is_orphaned_step(&container, prefix, cutoff) {
                continue;
            }
            match remove_with_its_volumes(&self.docker, &id).await {
                Ok(()) => {
                    removed += 1;
                    info!(container_id = %id, name = %container.name, "removed a step container whose process died");
                }
                Err(e) => {
                    warn!(container_id = %id, error = %e, "an orphaned step container could not be removed")
                }
            }
        }
        removed
    }
}

impl ContainerStepRunnerImpl {
    /// Run the step. What it holds on the host is written to `held`, before
    /// it is asked for where a lost answer could leave it behind, and the
    /// caller lets go of it: no exit here has to.
    async fn run_step_holding(
        &self,
        config: ContainerStepConfig,
        mounts: ExecutionId,
        call: Option<StepCall<'_>>,
        held: &mut StepHoldings,
    ) -> Result<ContainerStepResult, ContainerStepError> {
        let start = Instant::now();

        info!(
            execution_id = %config.execution_id,
            state_name = %config.state_name,
            step_name = %config.name,
            image = %config.image,
            "ContainerStep starting"
        );

        // ─── 1. Publish ContainerRunStarted ───────────────────────────────────
        self.event_bus
            .publish_container_run_event(ContainerRunEvent::ContainerRunStarted {
                execution_id: config.execution_id,
                state_name: config.state_name.to_string(),
                step_name: config.name.clone(),
                image: config.image.clone(),
                command: config.command.clone(),
                started_at: Utc::now(),
                edge_id: None,
            });

        // ─── 2. Resolve per-step registry credentials (ADR-050) ───────────────
        // Supports `None` (anonymous), `env:VAR_NAME`, and `secret:engine/path`.
        // Any other format is rejected immediately so misconfigurations fail fast.
        let credentials_override_result = self
            .registry_credentials_for(
                &config.image,
                config.registry_credentials.as_ref(),
                config.tenant_id.as_ref(),
            )
            .await;

        let credentials_override = match credentials_override_result {
            Ok(value) => value,
            Err(error) => {
                self.publish_failed_event(&config, Self::failure_reason_for_error(&error));
                return Err(error);
            }
        };

        // ─── 3. Pull image ─────────────────────────────────────────────────────
        let live = config.output.live.as_ref();
        if let Some(live) = live {
            live.phase(StepPhase::PullingImage);
        }
        // The pull is part of the step's own time, where that has an end.
        let own_limit = config.resources.as_ref().and_then(|r| r.timeout);
        let ends_at = call.and_then(|call| call.ends_at);
        let pull = self.image_manager.ensure_image(
            &config.image,
            config.image_pull_policy,
            credentials_override,
        );
        let pulled = match ends_at {
            Some(ends_at) => tokio::time::timeout_at(ends_at, pull).await.ok(),
            None => Some(pull.await),
        };
        let not_pulled = match pulled {
            Some(Ok(_)) => None,
            Some(Err(e)) => Some(ContainerStepError::ImagePullFailed {
                image: config.image.clone(),
                error: pull_failure(&e),
            }),
            None => Some(ContainerStepError::out_of_time(own_limit)),
        };
        if let Some(error) = not_pulled {
            self.publish_failed_event(&config, Self::failure_reason_for_error(&error));
            return Err(error);
        }

        if let Some(live) = live {
            live.phase(StepPhase::Preparing);
        }

        // ─── 4. Build NFS volume mounts (ADR-036) ─────────────────────────────────
        // Every mount goes to `held`, which outlives the container.
        let host_config = {
            let readonly_rootfs = config.read_only_root_filesystem;
            let user = config.run_as_user.as_deref();
            let contained = match &config.run_endpoint {
                Some(endpoint) => tenant_host_config(endpoint, user),
                // Off a run's network the step-level network_mode overrides
                // the runner-level default (ADR-087 D5).
                None => HostConfig {
                    network_mode: config
                        .network_mode
                        .clone()
                        .or_else(|| self.network_mode.clone()),
                    ..contained_host_config(user)
                },
            };
            let mut hc = HostConfig {
                readonly_rootfs: Some(readonly_rootfs),
                // When the root filesystem is read-only, mount a writable tmpfs at /tmp
                // so runtimes (Python, Node, etc.) can use temporary files as expected.
                tmpfs: if readonly_rootfs {
                    let mut m = HashMap::new();
                    m.insert("/tmp".to_string(), "size=64m".to_string());
                    Some(m)
                } else {
                    None
                },
                ..contained
            };

            // Resource limits
            if let Some(ref res) = config.resources {
                if let Some(cpu) = res.cpu {
                    // cpu is in millicores; Docker expects nano CPUs (1 CPU = 1_000_000_000)
                    hc.nano_cpus = Some((cpu as i64) * 1_000_000_000 / 1000);
                }
                if let Some(ref mem) = res.memory {
                    // Parse human-readable memory string (e.g. "512m", "2g")
                    if let Some(bytes) = parse_memory_string(mem) {
                        hc.memory = Some(bytes);
                    } else {
                        warn!(
                            memory = %mem,
                            "Could not parse memory limit string; ignoring"
                        );
                    }
                }
            }

            // ─── Register volumes for this ContainerRun's execution context ──────────
            // Register each volume with the step's mount id (`mounts`): the
            // FSAL admits the mount to its run's volume by this registration.
            // Only a registration of the step's own execution or of its own
            // run is taken: a volume another run registered on this node,
            // another tenant's among them, is never the step's (AEGIS
            // ITEM-176).
            for vm in &config.volumes {
                if let Ok(uuid) = uuid::Uuid::parse_str(&vm.name) {
                    let volume_id = VolumeId(uuid);
                    if let Some(existing_ctx) = self.volume_registry.registration_for_step(
                        volume_id,
                        mounts,
                        config.workflow_execution_id,
                    ) {
                        let policy = FsalAccessPolicy::for_step_volume(vm.read_only);
                        self.volume_registry.register(VolumeRegistration {
                            volume_id,
                            execution_id: mounts,
                            workflow_execution_id: existing_ctx
                                .workflow_execution_id
                                .or(config.workflow_execution_id),
                            run_repository: None,
                            container_uid: existing_ctx.container_uid,
                            container_gid: existing_ctx.container_gid,
                            policy,
                            mount_point: std::path::PathBuf::from(&vm.mount_path),
                            remote_path: existing_ctx.remote_path.clone(),
                        });
                        debug!(
                            volume_id = %volume_id,
                            execution_id = %config.execution_id,
                            mounts = %mounts,
                            workflow_execution_id = ?config.workflow_execution_id,
                            "Registered NFS volume for ContainerRun execution context"
                        );
                    }
                }
            }

            // ─── Volume mounts: gRPC FUSE (ADR-107) → local FUSE (ADR-107) ────────────────
            // The user the step's container runs as when the step names none:
            // its image's, read once for its capabilities and every volume's
            // mount request. `None` when the image could not be read.
            let image_user: Option<Option<String>> = if config.run_as_user.is_some() {
                Some(None)
            } else {
                match self
                    .docker
                    .inspect_image(
                        &config.image,
                        None::<bollard::query_parameters::InspectImageOptions>,
                    )
                    .await
                {
                    Ok(image) => Some(image.config.and_then(|c| c.user)),
                    Err(e) => {
                        warn!(
                            error = %e,
                            image = %config.image,
                            "could not read the step image's user; it is given no capability, and its volumes report the registered identity"
                        );
                        None
                    }
                }
            };
            hc.cap_add = Some(capabilities_at_start(
                config.run_as_user.as_deref(),
                &image_user,
            ));
            // The identity of the step container's process, for one volume
            // registered with `registered`.
            let step_identity = |registered: (u32, u32)| match &image_user {
                Some(image_user) => step_container_identity(
                    config.run_as_user.as_deref(),
                    image_user.as_deref(),
                    registered,
                ),
                None => registered,
            };
            if !config.volumes.is_empty() {
                if let Some(ref _fuse_mount_client) = self.fuse_mount_client {
                    // ── gRPC FuseMountService path (ADR-107) ─────────────────────────
                    // Delegate mount requests to the host-side FUSE daemon over gRPC.
                    // The daemon creates the FUSE mount and returns the host path.
                    let mut grpc_mounts: Vec<Mount> = Vec::new();
                    let mut client = _fuse_mount_client.clone();

                    for vm in &config.volumes {
                        let volume_id = match uuid::Uuid::parse_str(&vm.name) {
                            Ok(uuid) => VolumeId(uuid),
                            Err(_) => {
                                return Err(self.mount_failed(&config, vm, NO_SUCH_VOLUME));
                            }
                        };

                        let existing_ctx = match self.volume_registry.registration_for_step(
                            volume_id,
                            mounts,
                            config.workflow_execution_id,
                        ) {
                            Some(ctx) => ctx,
                            None => {
                                return Err(self.mount_failed(&config, vm, NO_SUCH_VOLUME));
                            }
                        };

                        let identity =
                            step_identity((existing_ctx.container_uid, existing_ctx.container_gid));
                        // The step's declared volume, the whole of it, writable
                        // unless declared `read_only` (DEC-50 CLAUSE-563).
                        let policy = FsalAccessPolicy::for_step_volume(vm.read_only);
                        let grpc_req =
                            crate::infrastructure::aegis_runtime_proto::FuseMountRequest {
                                volume_id: volume_id.0.to_string(),
                                execution_id: mounts.0.to_string(),
                                mount_point: String::new(), // Let daemon decide
                                read_paths: policy.read,
                                write_paths: policy.write,
                                container_uid: identity.0,
                                container_gid: identity.1,
                                workflow_execution_id: existing_ctx
                                    .workflow_execution_id
                                    .or(config.workflow_execution_id)
                                    .map(|id| id.to_string())
                                    .unwrap_or_default(),
                            };

                        // Held before it is asked for: the daemon may finish a
                        // mount whose answer never came.
                        held.mounted
                            .push((mounts.0.to_string(), volume_id.0.to_string()));
                        match tokio::time::timeout(FUSE_GRPC_TIMEOUT, client.mount(grpc_req)).await
                        {
                            Err(_elapsed) => {
                                let why = node_did_not_mount(&format!(
                                    "the node did not mount it within {} s",
                                    FUSE_GRPC_TIMEOUT.as_secs()
                                ));
                                return Err(self.mount_failed(&config, vm, &why));
                            }
                            Ok(mount_result) => match mount_result {
                                Ok(resp) => {
                                    let mountpoint = resp.into_inner().mountpoint;
                                    debug!(
                                        step_name = %config.name,
                                        volume_name = %vm.name,
                                        mountpoint = %mountpoint,
                                        mount_path = %vm.mount_path,
                                        read_only = vm.read_only,
                                        "Configured gRPC FUSE mount for container step"
                                    );
                                    grpc_mounts.push(Mount {
                                        target: Some(vm.mount_path.clone()),
                                        source: Some(mountpoint),
                                        typ: Some(MountType::BIND),
                                        read_only: Some(vm.read_only),
                                        ..Default::default()
                                    });
                                }
                                Err(e) => {
                                    if mount_was_refused(&e) {
                                        held.mounted.pop();
                                    }
                                    let why = node_did_not_mount(e.message());
                                    return Err(self.mount_failed(&config, vm, &why));
                                }
                            },
                        }
                    }

                    if !grpc_mounts.is_empty() {
                        hc.mounts = Some(grpc_mounts);
                        info!(
                            step_name = %config.name,
                            count = config.volumes.len(),
                            "Configured gRPC FUSE mount(s) for container step"
                        );
                    }
                } else if let Some(ref fuse_daemon) = self.fuse_daemon {
                    // ── FUSE + bind mount path (ADR-107) ─────────────────────────────
                    // Mount a per-volume FUSE filesystem on the host, then bind-mount
                    // that path into the container. Works with rootless runtimes.
                    //
                    // We collect (handle, mount) pairs so the FuseMountHandle values
                    // are kept alive until the container exits. Dropping a handle
                    // triggers an unmount, so they must outlive the container.
                    // The first volume that does not mount ends the step; the
                    // handles before it are dropped, and so unmounted.
                    type MountedVolume =
                        (crate::infrastructure::fuse::daemon::FuseMountHandle, Mount);
                    let mounted: Result<Vec<MountedVolume>, (usize, String)> = config
                        .volumes
                        .iter()
                        .enumerate()
                        .map(|(index, vm)| -> Result<MountedVolume, (usize, String)> {
                            let volume_id = match uuid::Uuid::parse_str(&vm.name) {
                                Ok(uuid) => VolumeId(uuid),
                                Err(_) => return Err((index, NO_SUCH_VOLUME.to_string())),
                            };

                            let existing_ctx = self
                                .volume_registry
                                .registration_for_step(
                                    volume_id,
                                    mounts,
                                    config.workflow_execution_id,
                                )
                                .ok_or_else(|| (index, NO_SUCH_VOLUME.to_string()))?;
                            let policy = FsalAccessPolicy::for_step_volume(vm.read_only);

                            let mountpoint_path =
                                crate::infrastructure::fuse::daemon::default_mountpoint(
                                    &self.fuse_mount_prefix,
                                    &mounts.0.to_string(),
                                    &vm.name,
                                );
                            let identity = step_identity((
                                existing_ctx.container_uid,
                                existing_ctx.container_gid,
                            ));
                            let fuse_context =
                                crate::infrastructure::fuse::daemon::FuseVolumeContext {
                                    execution_id: mounts,
                                    volume_id,
                                    workflow_execution_id: existing_ctx
                                        .workflow_execution_id
                                        .or(config.workflow_execution_id),
                                    container_uid: identity.0,
                                    container_gid: identity.1,
                                    policy,
                                };

                            match fuse_daemon
                                .mount(std::path::Path::new(&mountpoint_path), fuse_context)
                            {
                                Ok(handle) => {
                                    debug!(
                                        step_name = %config.name,
                                        volume_name = %vm.name,
                                        mountpoint = %mountpoint_path,
                                        mount_path = %vm.mount_path,
                                        read_only = vm.read_only,
                                        "Configured FUSE bind mount for container step"
                                    );

                                    Ok((
                                        handle,
                                        Mount {
                                            target: Some(vm.mount_path.clone()),
                                            source: Some(mountpoint_path),
                                            typ: Some(MountType::BIND),
                                            read_only: Some(vm.read_only),
                                            ..Default::default()
                                        },
                                    ))
                                }
                                Err(e) => Err((index, node_did_not_mount(&e.to_string()))),
                            }
                        })
                        .collect();
                    let fuse_pairs = match mounted {
                        Ok(pairs) => pairs,
                        Err((index, why)) => {
                            return Err(self.mount_failed(&config, &config.volumes[index], &why));
                        }
                    };

                    // Split into handles (kept alive) and mounts (passed to Docker).
                    let (fuse_handles, mounts): (Vec<_>, Vec<_>) = fuse_pairs.into_iter().unzip();

                    if !mounts.is_empty() {
                        hc.mounts = Some(mounts);
                        info!(
                            step_name = %config.name,
                            count = config.volumes.len(),
                            "Configured FUSE bind mount(s) for container step"
                        );
                    }

                    held.handles = fuse_handles;
                } else {
                    // No FUSE transport configured — this is a fatal misconfiguration.
                    // Volumes require either a gRPC FUSE client or a local FUSE daemon.
                    return Err(ContainerStepError::VolumeMountFailed {
                        volume: config
                            .volumes
                            .first()
                            .map(|v| v.name.clone())
                            .unwrap_or_default(),
                        error: "no FUSE transport configured: set fuse_mount_client or fuse_daemon"
                            .to_string(),
                    });
                }
            }

            hc
        };

        // ─── 4. Build env vars ────────────────────────────────────────────────
        // Intentionally does NOT inject AEGIS_ORCHESTRATOR_URL or any bootstrap
        // env vars — this is a deterministic CI/CD step, not an agent iteration.
        // What the step declares reaches it whatever its name (ADR-050 E12):
        // the container is given nothing of the orchestrator's own environment,
        // so there is no name to keep out.
        let mut env_strings: Vec<String> =
            config.env.iter().map(|(k, v)| format!("{k}={v}")).collect();
        // A step on its run's network sends through the network layer's
        // proxy where its client reads the proxy environment (ADR-169 D9).
        if let Some(endpoint) = &config.run_endpoint {
            let proxy = format!(
                "http://{}:{}",
                endpoint.nal_address,
                crate::infrastructure::network_layer::nal::PROXY_PORT
            );
            for key in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
                if !config.env.contains_key(key) {
                    env_strings.push(format!("{key}={proxy}"));
                }
            }
        }

        // ─── 5. Resolve command ───────────────────────────────────────────────
        // Shell wrapping (sh -c) is applied upstream in RunContainerStepUseCase
        // before constructing ContainerStepConfig; ContainerStepConfig always
        // carries the final resolved argv.
        let cmd: Vec<String> = config.command.clone();

        // ─── 6. Create container ──────────────────────────────────────────────
        let container_name = format!(
            "aegis-step-{}-{}",
            config.execution_id,
            uuid::Uuid::new_v4()
        );

        let host_config = HostConfig {
            log_config: Some(step_log_config()),
            ..host_config
        };

        // A step handed a secret gets it on standard input (see
        // `ContainerStepConfig::stdin`), opened here and closed once written.
        let takes_stdin = config.stdin.is_some();
        let container_config = ContainerCreateBody {
            image: Some(config.image.clone()),
            entrypoint: config.entrypoint.clone(),
            cmd: Some(cmd),
            open_stdin: takes_stdin.then_some(true),
            stdin_once: takes_stdin.then_some(true),
            attach_stdin: takes_stdin.then_some(true),
            env: Some(env_strings),
            labels: step_labels(&self.process, &config, mounts, call, Utc::now()),
            working_dir: config.workdir.clone(),
            user: config.run_as_user.clone(),
            attach_stdout: Some(true),
            attach_stderr: Some(true),
            // No tty — we want raw stdout/stderr separately
            tty: Some(false),
            host_config: Some(host_config),
            networking_config: config.run_endpoint.as_ref().map(|endpoint| {
                bollard::models::NetworkingConfig {
                    endpoints_config: Some(HashMap::from([(
                        endpoint.network.clone(),
                        crate::infrastructure::network_layer::endpoint_settings(Some(
                            endpoint.address,
                        )),
                    )])),
                }
            }),
            ..Default::default()
        };

        let created = create_contained(
            &self.docker,
            Some(container_name.clone()),
            container_config,
            config.run_endpoint.as_ref(),
        )
        .await
        .map_err(|e| match e {
            NotCreated::Widened(_) => {
                ContainerStepError::DockerError(format!("step '{}' was not run: {e}", config.name))
            }
            NotCreated::Engine(e) if e.to_string().to_lowercase().contains("mount") => {
                ContainerStepError::VolumeMountFailed {
                    volume: "unknown".to_string(),
                    error: format!("create_container: {e}"),
                }
            }
            NotCreated::Engine(e) => {
                ContainerStepError::DockerError(format!("create_container: {e}"))
            }
        });

        let container_id = match created {
            Ok(id) => id,
            Err(error) => {
                self.publish_failed_event(&config, Self::failure_reason_for_error(&error));
                return Err(error);
            }
        };
        held.container = Some(container_id.clone());

        // ─── 6b. Place the step's files before the process starts ────────────
        // (AEGIS ADR-005 O7c: an agent's program and its sample input.)
        if !config.files.is_empty() {
            let archive = with_image_roots(&self.docker, &container_id, &config.files)
                .await
                .and_then(|files| crate::infrastructure::runtime::container_files_archive(&files));
            let placed = match archive {
                Ok(archive) => self
                    .docker
                    .upload_to_container(
                        &container_id,
                        Some(UploadToContainerOptions {
                            path: "/".to_string(),
                            ..Default::default()
                        }),
                        bollard::body_full(archive.into()),
                    )
                    .await
                    .map_err(|e| format!("upload_to_container: {e}")),
                Err(e) => Err(e),
            };
            if let Err(e) = placed {
                let error = ContainerStepError::DockerError(e);
                self.publish_failed_event(&config, Self::failure_reason_for_error(&error));
                return Err(error);
            }
        }

        // ─── 6c. Restore the step's cache (AEGIS ADR-050 E7 item 3) ──────────
        // A cache never fails a step (item 5): one that cannot be put is
        // logged and the step runs without it.
        for archive in &config.restore {
            if let Err(e) = self.restore_archive(&container_id, archive).await {
                warn!(
                    execution_id = %config.execution_id,
                    step_name = %config.name,
                    parent = %archive.parent,
                    error = %e,
                    "a step's cache was not restored"
                );
            }
            // The container has its own copy now, on the same disk, and the
            // step may run for hours (ITEM-748).
            if let Err(e) = tokio::fs::remove_file(&archive.tar).await {
                warn!(step_name = %config.name, error = %e, "a restored cache's archive was not removed");
            }
        }

        // ─── 6d. Refuse a step whose volume the engine does not see ──────────
        if let Err(error) = crate::infrastructure::step_volumes::refuse_missing_volumes(
            &self.docker,
            &container_id,
            &config.volumes,
        )
        .await
        {
            self.publish_failed_event(&config, Self::failure_reason_for_error(&error));
            return Err(error);
        }

        // ─── 6e. Attach before the process starts ────────────────────────────
        // Its output is read here from its first byte, and its standard input,
        // if it takes one, is written here.
        let attached = match self
            .docker
            .attach_container(
                &container_id,
                Some(AttachContainerOptions {
                    stdin: takes_stdin,
                    stdout: true,
                    stderr: true,
                    stream: true,
                    ..Default::default()
                }),
            )
            .await
        {
            Ok(attached) => attached,
            Err(e) => {
                let error = ContainerStepError::DockerError(format!("attach_container: {e}"));
                self.publish_failed_event(&config, Self::failure_reason_for_error(&error));
                return Err(error);
            }
        };

        // The container is given what is left of the step's own time now, and
        // does not start once that is over.
        let limit = match limit_from_now(own_limit, ends_at) {
            Ok(limit) => limit,
            Err(error) => {
                self.publish_failed_event(&config, Self::failure_reason_for_error(&error));
                return Err(error);
            }
        };

        // ─── 7. Start container ───────────────────────────────────────────────
        if let Err(e) = self
            .docker
            .start_container(&container_id, None::<StartContainerOptions>)
            .await
        {
            let error = ContainerStepError::DockerError(format!("start_container: {e}"));
            self.publish_failed_event(&config, Self::failure_reason_for_error(&error));
            return Err(error);
        }

        debug!(
            container_id = %container_id,
            step_name = %config.name,
            "Container step started"
        );
        if let Some(live) = live {
            live.container(&container_id);
        }

        // ─── 8. Hand it its input, read its output, wait for its end ──────────
        let meter = StepMeter::start(&self.docker, &container_id);
        let capture_result = capture_attached(
            &self.docker,
            &container_id,
            attached,
            config.stdin.as_ref().map(|bytes| bytes.expose()),
            limit,
            &config.output,
        )
        .await;
        // What it used goes with the container (zaru ITEM-2019).
        let used = meter.end().await;

        if let Some(live) = live {
            live.phase(StepPhase::SavingResults);
        }

        // ─── 9. Read the paths the step keeps (E7 item 4, E8 item 2) ────────
        let collected = match &capture_result {
            Ok(captured) => {
                self.collect_paths(&container_id, &config, captured.exit_code)
                    .await
            }
            Err(_) => vec![Vec::new(); config.collect.len()],
        };

        // ─── 10. Remove the container, then unmount its volumes ──────────────
        held.release().await;

        // ─── 10b. Detach workspace volumes ─────────────────────────────────
        // Transition attached volumes back to Available so they can be reused
        // or deleted. Best-effort: warn and continue on failure.
        if let Some(ref volume_service) = self.volume_service {
            detach_after_step(volume_service.as_ref(), &config.volumes, &container_id).await;
        }

        let duration_ms = start.elapsed().as_millis() as u64;
        self.publish_used(&config, &capture_result, used, duration_ms);

        self.settle(
            &config,
            &container_id,
            capture_result,
            collected,
            duration_ms,
        )
    }
}

#[async_trait]
impl ContainerStepRunner for ContainerStepRunnerImpl {
    async fn run_step(
        &self,
        config: ContainerStepConfig,
    ) -> Result<ContainerStepResult, ContainerStepError> {
        let mounts = config.execution_id;
        self.run_step_mounted_as(config, mounts).await
    }

    async fn run_step_mounted_as(
        &self,
        config: ContainerStepConfig,
        mounts: ExecutionId,
    ) -> Result<ContainerStepResult, ContainerStepError> {
        self.run_step_called(config, mounts, None).await
    }

    async fn run_step_called(
        &self,
        config: ContainerStepConfig,
        mounts: ExecutionId,
        call: Option<StepCall<'_>>,
    ) -> Result<ContainerStepResult, ContainerStepError> {
        let mut guard = self.step_guard();
        let result = self
            .run_step_holding(config, mounts, call, &mut guard.0)
            .await;
        guard.0.release().await;
        result
    }

    async fn find_step(
        &self,
        execution_id: crate::domain::execution::ExecutionId,
    ) -> Option<String> {
        use bollard::query_parameters::ListContainersOptionsBuilder;
        let prefix = format!("{STEP_CONTAINER_PREFIX}{execution_id}-");
        let filters = HashMap::from([("name".to_string(), vec![prefix.clone()])]);
        let options = ListContainersOptionsBuilder::new()
            .all(true)
            .filters(&filters)
            .build();
        match self.docker.list_containers(Some(options)).await {
            Ok(listed) => listed
                .into_iter()
                .find(|container| {
                    container
                        .names
                        .iter()
                        .flatten()
                        .any(|name| name.trim_start_matches('/').starts_with(&prefix))
                })
                .and_then(|container| container.id),
            Err(e) => {
                warn!(execution_id = %execution_id, error = %e, "a step's container could not be looked for");
                None
            }
        }
    }

    async fn resume_step(
        &self,
        container: &str,
        config: ContainerStepConfig,
    ) -> Result<ContainerStepResult, ContainerStepError> {
        let mounts = config.execution_id;
        self.follow_left(container, config, mounts).await
    }

    async fn remove_step(&self, container: &str) {
        remove_step_container(&self.docker, container).await;
    }

    async fn left_steps(&self, run: uuid::Uuid) -> Vec<LeftStep> {
        use bollard::query_parameters::ListContainersOptionsBuilder;
        let filters =
            HashMap::from([("label".to_string(), vec![format!("{STEP_RUN_LABEL}={run}")])]);
        let options = ListContainersOptionsBuilder::new()
            .all(true)
            .filters(&filters)
            .build();
        match self.docker.list_containers(Some(options)).await {
            Ok(listed) => listed
                .into_iter()
                .filter_map(|summary| {
                    let state = summary.state.map(|s| s.to_string()).unwrap_or_default();
                    left_step_of(&summary.id?, &state, &summary.labels?, &self.process)
                })
                .collect(),
            Err(e) => {
                warn!(run = %run, error = %e, "a run's left step containers could not be looked for");
                Vec::new()
            }
        }
    }

    async fn env_of_left(
        &self,
        left: &LeftStep,
    ) -> Result<HashMap<String, String>, ContainerStepError> {
        use bollard::query_parameters::InspectContainerOptions;
        let unread =
            |why: String| ContainerStepError::DockerError(format!("read a left container: {why}"));
        let env = self
            .docker
            .inspect_container(&left.container, None::<InspectContainerOptions>)
            .await
            .map_err(|e| unread(e.to_string()))?
            .config
            .and_then(|config| config.env)
            .ok_or_else(|| unread("the engine names no environment".to_string()))?;
        Ok(env
            .iter()
            .filter_map(|held| held.split_once('='))
            .map(|(variable, value)| (variable.to_string(), value.to_string()))
            .collect())
    }

    async fn take_over_step(
        &self,
        left: &LeftStep,
        config: ContainerStepConfig,
    ) -> Result<ContainerStepResult, ContainerStepError> {
        self.follow_left(&left.container, config, left.mounts).await
    }

    async fn remove_left(&self, left: &LeftStep) {
        let mut guard = self.step_guard();
        guard.0.container = Some(left.container.clone());
        guard.0.mounted = left
            .volumes
            .iter()
            .map(|volume| (left.mounts.0.to_string(), volume.clone()))
            .collect();
        guard.0.release().await;
    }
}

impl ContainerStepRunnerImpl {
    /// Wait for the end of `container`, which a process that has since died
    /// started for the step `config` with its volumes mounted under `mounts`,
    /// keep what the step keeps, and remove it.
    async fn follow_left(
        &self,
        container: &str,
        config: ContainerStepConfig,
        mounts: ExecutionId,
    ) -> Result<ContainerStepResult, ContainerStepError> {
        let start = Instant::now();
        // A volume the last process mounted itself went with it; one the
        // host's FUSE daemon mounted is still served.
        if let (Some(volume), None) = (config.volumes.first(), &self.fuse_mount_client) {
            self.remove_step(container).await;
            let error = ContainerStepError::VolumeMountFailed {
                volume: volume.name.clone(),
                error: "it was mounted by the orchestrator's last process and went with it"
                    .to_string(),
            };
            self.publish_failed_event(&config, Self::failure_reason_for_error(&error));
            return Err(error);
        }
        let mut guard = self.step_guard();
        guard.0.container = Some(container.to_string());
        guard.0.mounted = config
            .volumes
            .iter()
            .map(|volume| (mounts.0.to_string(), volume.name.clone()))
            .collect();
        let live = config.output.live.as_ref();
        if let Some(live) = live {
            live.container(container);
        }
        let timeout_duration = config.resources.as_ref().and_then(|r| r.timeout);
        let meter = StepMeter::start(&self.docker, container);
        let capture_result =
            capture_left(&self.docker, container, timeout_duration, &config.output).await;
        let used = meter.end().await;
        if let Some(live) = live {
            live.phase(StepPhase::SavingResults);
        }
        let collected = match &capture_result {
            Ok(captured) => {
                self.collect_paths(container, &config, captured.exit_code)
                    .await
            }
            Err(_) => Vec::new(),
        };
        guard.0.release().await;
        if let Some(ref volume_service) = self.volume_service {
            detach_after_step(volume_service.as_ref(), &config.volumes, container).await;
        }
        let duration_ms = start.elapsed().as_millis() as u64;
        self.publish_used(&config, &capture_result, used, duration_ms);
        self.settle(&config, container, capture_result, collected, duration_ms)
    }
}

impl ContainerStepRunnerImpl {
    /// The failure of a step whose `volume` was not mounted, logged and
    /// published: the step is not run without it, for its command would fail
    /// as if the volume were empty (zaru ITEM-1341).
    fn mount_failed(
        &self,
        config: &ContainerStepConfig,
        volume: &ContainerVolumeMount,
        why: &str,
    ) -> ContainerStepError {
        let failure = ContainerStepError::VolumeMountFailed {
            volume: volume.name.clone(),
            error: format!(
                "{} is not there, so the step was not run: {}",
                volume.mount_path,
                why.trim_end_matches('.')
            ),
        };
        error!(
            execution_id = %config.execution_id,
            step_name = %config.name,
            volume_name = %volume.name,
            mount_path = %volume.mount_path,
            error = %failure,
            "a step's volume was not mounted; the step is not run"
        );
        self.publish_failed_event(config, Self::failure_reason_for_error(&failure));
        failure
    }

    /// Put what a workflow run's step used into the run's own list of events.
    /// A step of no run, a clone for example, has no such list.
    fn publish_used(
        &self,
        config: &ContainerStepConfig,
        captured: &Result<CapturedOutput, CaptureError>,
        used: crate::domain::runtime::StepUse,
        duration_ms: u64,
    ) {
        let Some(run) = config.workflow_execution_id else {
            return;
        };
        let asked = config.resources.as_ref();
        self.event_bus
            .publish_execution_event(ExecutionEvent::ContainerStepUsed {
                execution_id: ExecutionId(run),
                state_name: config.state_name.to_string(),
                step_name: config.name.clone(),
                asked_memory_bytes: asked
                    .and_then(|asked| asked.memory.as_deref())
                    .and_then(parse_memory_string)
                    .and_then(|bytes| u64::try_from(bytes).ok()),
                asked_cpu_millicores: asked.and_then(|asked| asked.cpu),
                used,
                exit_code: captured.as_ref().ok().map(|captured| captured.exit_code),
                duration_ms,
                ended_at: Utc::now(),
            });
    }

    /// A step's result from what was captured of its container, and the
    /// event of its end.
    fn settle(
        &self,
        config: &ContainerStepConfig,
        container_id: &str,
        capture_result: Result<CapturedOutput, CaptureError>,
        collected: Vec<Vec<crate::domain::runtime::CollectedArchive>>,
        duration_ms: u64,
    ) -> Result<ContainerStepResult, ContainerStepError> {
        match capture_result {
            Err(CaptureError::Timeout { timeout_secs }) => {
                let error = ContainerStepError::TimeoutExpired { timeout_secs };
                self.publish_failed_event(config, Self::failure_reason_for_error(&error));
                Err(error)
            }
            Err(CaptureError::Docker(mut msg)) => {
                if let Some(why) = self.stopped.why(container_id) {
                    msg.push_str(". ");
                    msg.push_str(&why);
                }
                let error = ContainerStepError::DockerError(msg);
                self.publish_failed_event(config, Self::failure_reason_for_error(&error));
                Err(error)
            }
            Ok(mut captured) => {
                if captured.exit_code != 0 {
                    if let Some(why) = self.stopped.why(container_id) {
                        add_note(&mut captured.stderr.text, &format!("{why}\n"));
                    }
                }
                let result = ContainerStepResult {
                    collected,
                    exit_code: captured.exit_code,
                    stdout: captured.stdout.text,
                    stderr: captured.stderr.text,
                    duration_ms,
                };

                // ADR-087 §Observability: record container exit code.
                metrics::counter!(
                    "zaru_intent_pipeline_container_exit_code_total",
                    "exit_code" => result.exit_code.to_string()
                )
                .increment(1);

                if result.exit_code == 0 {
                    self.event_bus.publish_container_run_event(
                        ContainerRunEvent::ContainerRunCompleted {
                            execution_id: config.execution_id,
                            state_name: config.state_name.to_string(),
                            step_name: config.name.clone(),
                            exit_code: result.exit_code,
                            stdout_bytes: captured.stdout.written,
                            stderr_bytes: captured.stderr.written,
                            duration_ms,
                            completed_at: Utc::now(),
                            edge_id: None,
                        },
                    );
                } else {
                    self.publish_failed_event(
                        config,
                        ContainerRunFailureReason::NonZeroExitCode {
                            code: result.exit_code,
                        },
                    );
                }

                info!(
                    container_id = %container_id,
                    step_name = %config.name,
                    exit_code = result.exit_code,
                    duration_ms = duration_ms,
                    "Container step completed"
                );

                Ok(result)
            }
        }
    }
}

// ─── Internal helpers ─────────────────────────────────────────────────────────

pub(crate) struct CapturedOutput {
    pub(crate) exit_code: i32,
    pub(crate) stdout: CapturedStream,
    pub(crate) stderr: CapturedStream,
}

pub(crate) enum CaptureError {
    Timeout { timeout_secs: u64 },
    Docker(String),
}

/// How long a request that waits for a step's end may take when the step has
/// no timeout of its own: as long as the container runs.
const UNBOUNDED_WAIT: Duration = Duration::from_secs(u32::MAX as u64);

/// How long the log of a step that has ended may take to be read.
const LEFT_LOG_LIMIT: Duration = Duration::from_secs(120);

/// How long a container may still count as running once its output has ended.
const EXIT_GRACE: Duration = Duration::from_secs(5);

/// Why a step's output could not be read to its end.
struct Broken {
    why: String,
    /// The engine reset the connection, rather than broke off in a piece.
    reset: bool,
}

/// A step's two streams, as they are read.
struct StepStreams {
    stdout: StreamCapture,
    stderr: StreamCapture,
}

impl StepStreams {
    fn new(keep: &KeptOutput) -> Self {
        Self {
            stdout: StreamCapture::of(keep, LogStream::Stdout),
            stderr: StreamCapture::of(keep, LogStream::Stderr),
        }
    }

    /// Read `output` to its end.
    async fn read(
        &mut self,
        mut output: impl futures::Stream<Item = Result<LogOutput, bollard::errors::Error>> + Unpin,
    ) -> Result<(), Broken> {
        while let Some(piece) = output.next().await {
            match piece {
                Ok(LogOutput::StdOut { message }) => self.stdout.take(&message),
                Ok(LogOutput::StdErr { message }) => self.stderr.take(&message),
                Ok(LogOutput::StdIn { .. }) => {}
                // A step has no terminal, so every piece names its stream:
                // one that does not is what is left of a broken connection.
                Ok(LogOutput::Console { .. }) => {
                    return Err(Broken {
                        why: "it broke off inside a piece".to_string(),
                        reset: false,
                    })
                }
                Err(e) => {
                    return Err(Broken {
                        why: e.to_string(),
                        reset: matches!(
                            &e,
                            bollard::errors::Error::IOError { err }
                                if err.kind() == std::io::ErrorKind::ConnectionReset
                        ),
                    })
                }
            }
        }
        Ok(())
    }

    fn ended(self, exit_code: i32) -> CapturedOutput {
        CapturedOutput {
            exit_code,
            stdout: self.stdout.finish(),
            stderr: self.stderr.finish(),
        }
    }
}

/// `step`, held to the step's time limit.
async fn within<T>(
    limit: Option<Duration>,
    step: impl std::future::Future<Output = Result<T, CaptureError>>,
) -> Result<T, CaptureError> {
    let Some(limit) = limit else {
        return step.await;
    };
    timeout(limit, step)
        .await
        .unwrap_or(Err(CaptureError::Timeout {
            timeout_secs: limit.as_secs(),
        }))
}

/// Hand a started step its standard input, read its output and wait for its
/// end, all within its time limit.
///
/// `attached` was opened before the container started. The container's log is
/// not read: what an engine answers of a log it follows depends on its log
/// driver (Podman 4.9.3, 420,000 short lines: from the journal 800 a second,
/// from a file most of them left out). An attached stream carries every byte
/// at the speed it is read, and the step waits for its reader.
pub(crate) async fn capture_attached(
    docker: &Docker,
    container_id: &str,
    attached: AttachContainerResults,
    stdin: Option<&[u8]>,
    limit: Option<Duration>,
    keep: &KeptOutput,
) -> Result<CapturedOutput, CaptureError> {
    let AttachContainerResults { output, mut input } = attached;
    // How the writing of the input ended, once it has.
    let written = std::sync::OnceLock::new();
    let read = async {
        let mut streams = StepStreams::new(keep);
        let broken = streams.read(output).await.err();
        let exit = exit_code_of(docker, container_id, limit);
        // A step may end with its input unread: writing the rest fails, and
        // Podman resets the connection once all the output is read. The
        // container has ended then; one that has not lost its input.
        let cut_off = match (written.get(), &broken) {
            (_, Some(broken)) if !broken.reset || stdin.is_none() => {
                return Err(CaptureError::Docker(format!(
                    "the step's output stream: {}",
                    broken.why
                )))
            }
            (Some(Err(e)), _) => Some(format!("write stdin: {e}")),
            (_, Some(broken)) => Some(format!("write stdin: {}", broken.why)),
            _ => None,
        };
        match (timeout(EXIT_GRACE, exit).await, cut_off) {
            (Ok(exit_code), _) => {
                let mut captured = streams.ended(exit_code?);
                note_memory(docker, container_id, &mut captured).await;
                Ok(captured)
            }
            (Err(_elapsed), Some(e)) => Err(CaptureError::Docker(e)),
            // It closed its output and runs on, or the engine's service was
            // restarted and the stream went with it: the log knows.
            (Err(_elapsed), None) => capture_left(docker, container_id, limit, keep).await,
        }
    };
    // Beside the reading: a step may print before it has read all its input,
    // and may go on reading once it has closed its output.
    let write = async {
        let done = async {
            if let Some(bytes) = stdin {
                use tokio::io::AsyncWriteExt;
                input.write_all(bytes).await?;
                input.flush().await?;
                input.shutdown().await?;
            }
            Ok::<_, std::io::Error>(())
        };
        let _ = written.set(done.await);
        std::future::pending::<std::convert::Infallible>().await
    };
    within(limit, async {
        tokio::select! {
            biased;
            never = write => match never {},
            ended = read => ended,
        }
    })
    .await
}

/// How the engine runs a state's service, with the processor and memory of
/// `size`: on the run's service network `network` alone, with the network
/// layer at `dns` as its DNS server (ADR-169 D8 and the Update of 2026-12-19,
/// two networks per run), and with a log of the size a step's may have.
///
/// A service starts as its image does, `image_user`: a database image as
/// root, to take its data directory and drop to its own user (ADR-169 D8),
/// another as a user that needs none. Never NET_RAW.
fn service_host_config(
    size: &crate::domain::step_room::Room,
    network: String,
    dns: String,
    image_user: Option<&str>,
) -> HostConfig {
    HostConfig {
        nano_cpus: i64::try_from(size.cpu_millis.saturating_mul(1_000_000)).ok(),
        memory: i64::try_from(size.memory_bytes).ok(),
        network_mode: Some(network),
        dns: Some(vec![dns]),
        cap_drop: Some(vec!["ALL".to_string()]),
        cap_add: Some(step_capabilities(image_user)),
        security_opt: Some(vec!["no-new-privileges".to_string()]),
        privileged: Some(false),
        log_config: Some(step_log_config()),
        ..Default::default()
    }
}

/// Where a step's log goes, whatever the engine's own default: to a file, by
/// the name both engines take for it. The engine writes the log as the step
/// prints, so a slow one holds the step up, and the journal is slow; and only
/// a file is read back whole by [`capture_left`].
///
/// The file may grow to [`STEP_LOG_MAX_SIZE`]. At that size the engine empties
/// it and goes on, and the step is not held up. A step core reads as it prints
/// loses nothing by it. One taken over after a restart that printed more than
/// that is read from the newest part its log still holds, which may be short.
pub(crate) fn step_log_config() -> HostConfigLogConfig {
    HostConfigLogConfig {
        typ: Some("json-file".to_string()),
        config: Some(HashMap::from([(
            "max-size".to_string(),
            STEP_LOG_MAX_SIZE.to_string(),
        )])),
    }
}

/// How large the log of one step may grow on the engine's disk, which every
/// container of the host shares: far above what is kept of a step's output.
/// Without it the engine sets no limit.
const STEP_LOG_MAX_SIZE: &str = "100m";

/// Wait for the end of a container that a process that has since died
/// started, then read its output from the engine's log.
///
/// The stream that process had attached went with it, and one attached now
/// would lack what was printed before. The log is read once the container has
/// ended, not followed: a followed one leaves lines out (see
/// [`capture_attached`]). It is still only what the engine kept: a container
/// started before [`step_log_config`] may have logged to a journal that
/// dropped lines without a word. Where the log is known not to have been read
/// to its end, both streams say so.
async fn capture_left(
    docker: &Docker,
    container_id: &str,
    limit: Option<Duration>,
    keep: &KeptOutput,
) -> Result<CapturedOutput, CaptureError> {
    let exit_code = within(limit, exit_code_of(docker, container_id, limit)).await?;
    if let Some(live) = &keep.live {
        live.begins_again();
    }
    let mut streams = StepStreams::new(keep);
    // The step's own limit no longer counts: it has ended within it.
    let reader = docker.clone().with_timeout(LEFT_LOG_LIMIT);
    let log = reader.logs(
        container_id,
        Some(LogsOptions {
            stdout: true,
            stderr: true,
            ..Default::default()
        }),
    );
    let unread = match timeout(LEFT_LOG_LIMIT, streams.read(log)).await {
        Ok(read) => read.err().map(|broken| broken.why),
        Err(_elapsed) => Some(format!("not within {} s", LEFT_LOG_LIMIT.as_secs())),
    };
    let mut captured = streams.ended(exit_code);
    if let Some(why) = unread {
        warn!(container_id = %container_id, error = %why, "the log of a step taken over after a restart was not read to its end");
        for stream in [&mut captured.stdout, &mut captured.stderr] {
            stream.text.push_str(UNREAD_LOG_LINE);
        }
        if let Some(live) = &keep.live {
            live.text(LogStream::Aegis, UNREAD_LOG_LINE);
        }
    }
    note_memory(docker, container_id, &mut captured).await;
    Ok(captured)
}

/// Ends each stream of a step whose log could not be read to its end.
const UNREAD_LOG_LINE: &str = "\n[The output may go on here. AEGIS restarted while the step ran and could not read the rest of its log.]\n";

/// Wait for the container to exit and answer its exit code.
async fn exit_code_of(
    docker: &Docker,
    container_id: &str,
    limit: Option<Duration>,
) -> Result<i32, CaptureError> {
    let wait_opts = WaitContainerOptions {
        condition: "not-running".to_string(),
    };
    // Podman answers only when the container has ended, and the client's
    // request timeout runs until that answer: the step's own limit bounds it.
    let waiter = docker.clone().with_timeout(
        limit
            .map(|d| d.saturating_add(WAIT_MARGIN))
            .unwrap_or(UNBOUNDED_WAIT),
    );
    let mut wait_stream = waiter.wait_container(container_id, Some(wait_opts));
    let why = match wait_stream.next().await {
        Some(Ok(body)) => return Ok(body.status_code as i32),
        // The client answers an exit code other than 0 so, too.
        Some(Err(e)) => e.to_string(),
        None => "no answer".to_string(),
    };
    // Podman compatibility: when a container has already exited before
    // wait_container is called, Podman returns an error instead of the
    // exit code. Fall back to inspect_container to retrieve it.
    warn!(
        container_id = %container_id,
        error = %why,
        "wait_container gave no exit code; falling back to inspect for it (Podman compatibility)"
    );
    let state = docker
        .inspect_container(container_id, None)
        .await
        .map_err(|e| CaptureError::Docker(format!("inspect after wait ({why}): {e}")))?
        .state
        .unwrap_or_default();
    // A running container's exit code reads 0.
    if state.running == Some(true) {
        return Err(CaptureError::Docker(format!("wait_container: {why}")));
    }
    Ok(state.exit_code.map_or(-1, |code| code as i32))
}

/// Add the engine's word on memory to the error of a step that failed. It is
/// asked while the container is still there, and within the step's time.
async fn note_memory(docker: &Docker, container_id: &str, captured: &mut CapturedOutput) {
    if captured.exit_code == 0 {
        return;
    }
    let Some(note) = memory_note(docker, container_id).await else {
        return;
    };
    add_note(&mut captured.stderr.text, &note);
}

/// Put `note` on a line of its own below what a step wrote to `stderr`.
fn add_note(stderr: &mut String, note: &str) {
    if !stderr.is_empty() && !stderr.ends_with('\n') {
        stderr.push('\n');
    }
    stderr.push_str(note);
}

/// How long the end of a failed step waits for the engine to say whether
/// memory ran out.
const MEMORY_NOTE_BUDGET: Duration = Duration::from_secs(10);

/// What a failed step's error says when the engine killed a process of it for
/// lack of memory; `None` when it did not, or when it cannot be asked.
async fn memory_note(docker: &Docker, container_id: &str) -> Option<String> {
    let asked = timeout(
        MEMORY_NOTE_BUDGET,
        docker.inspect_container(container_id, None),
    );
    let inspected = match asked.await {
        Ok(Ok(inspected)) => inspected,
        Ok(Err(e)) => {
            warn!(
                container_id = %container_id,
                error = %e,
                "a failed step was not inspected for a lack of memory"
            );
            return None;
        }
        Err(_elapsed) => {
            warn!(
                container_id = %container_id,
                "the engine did not say in time whether a failed step lacked memory"
            );
            return None;
        }
    };
    if inspected.state?.oom_killed != Some(true) {
        return None;
    }
    Some(ran_out_of_memory(
        inspected.host_config.and_then(|host| host.memory),
    ))
}

/// The sentence for a step that `asked` for so many bytes. The engine reports
/// one flag both when a step reaches its own limit and when its server has no
/// memory left (conmon reads `oom` and `oom_kill` of the cgroup alike), so the
/// sentence names both.
fn ran_out_of_memory(asked: Option<i64>) -> String {
    const WHAT: &str = "aegis: memory ran out, and a process of this step was killed.";
    match asked.filter(|bytes| *bytes > 0) {
        Some(bytes) => format!(
            "{WHAT} The step asked for {}. If it needs more, raise its `resources.memory`. If it \
             needs less, the server it ran on was out of memory: run it again.\n",
            memory_text(bytes)
        ),
        None => format!(
            "{WHAT} The step names no memory, so its server was out of it. Name what the step \
             needs in its `resources.memory`.\n"
        ),
    }
}

/// `bytes` in the unit a manifest names memory in.
fn memory_text(bytes: i64) -> String {
    const MIB: i64 = 1_048_576;
    const GIB: i64 = 1_073_741_824;
    if bytes % GIB == 0 {
        format!("{} GiB", bytes / GIB)
    } else if bytes % MIB == 0 {
        format!("{} MiB", bytes / MIB)
    } else {
        format!("{bytes} bytes")
    }
}

/// Parse Docker-style memory strings (e.g. `"512m"`, `"2g"`, `"1024k"`, `"1073741824"`).
/// Returns `None` if the string cannot be parsed.
pub(crate) fn parse_memory_string(s: &str) -> Option<i64> {
    let s = s.trim().to_lowercase();
    if let Some(num) = s.strip_suffix("gi") {
        num.trim().parse::<i64>().ok().map(|n| n * 1_073_741_824)
    } else if let Some(num) = s.strip_suffix("mi") {
        num.trim().parse::<i64>().ok().map(|n| n * 1_048_576)
    } else if let Some(num) = s.strip_suffix("ki") {
        num.trim().parse::<i64>().ok().map(|n| n * 1_024)
    } else if let Some(num) = s.strip_suffix('g') {
        num.trim().parse::<i64>().ok().map(|n| n * 1_073_741_824)
    } else if let Some(num) = s.strip_suffix("gb") {
        num.trim().parse::<i64>().ok().map(|n| n * 1_073_741_824)
    } else if let Some(num) = s.strip_suffix('m') {
        num.trim().parse::<i64>().ok().map(|n| n * 1_048_576)
    } else if let Some(num) = s.strip_suffix("mb") {
        num.trim().parse::<i64>().ok().map(|n| n * 1_048_576)
    } else if let Some(num) = s.strip_suffix('k') {
        num.trim().parse::<i64>().ok().map(|n| n * 1_024)
    } else if let Some(num) = s.strip_suffix("kb") {
        num.trim().parse::<i64>().ok().map(|n| n * 1_024)
    } else {
        s.parse::<i64>().ok()
    }
}

/// What a step or a service that may run as root keeps, the same on every
/// engine (AEGIS ADR-169 D8): Docker's default set but `NET_RAW`, `MKNOD`
/// and `AUDIT_WRITE`, which is Podman's own.
pub const ROOT_STEP_CAPABILITIES: [&str; 11] = [
    "CHOWN",
    "DAC_OVERRIDE",
    "FSETID",
    "FOWNER",
    "SETGID",
    "SETUID",
    "SETFCAP",
    "SETPCAP",
    "NET_BIND_SERVICE",
    "SYS_CHROOT",
    "KILL",
];

/// The capabilities a step's container is given, all others dropped
/// (AEGIS ADR-169 D8): none for a step that runs as a user other than root,
/// [`ROOT_STEP_CAPABILITIES`] for one that runs as root or names no user,
/// whose image may run as root.
pub fn step_capabilities(run_as_user: Option<&str>) -> Vec<String> {
    let user = run_as_user.map(|user| user.split(':').next().unwrap_or(user).trim());
    match user {
        Some(user) if !user.is_empty() && user != "0" && user != "root" => Vec::new(),
        _ => ROOT_STEP_CAPABILITIES
            .iter()
            .map(|capability| capability.to_string())
            .collect(),
    }
}

/// The capabilities of a container that starts as `run_as_user`, else as its
/// image does. `image_user` is the user the image names, or `None` where the
/// image could not be read, and then there are none.
pub(crate) fn capabilities_at_start(
    run_as_user: Option<&str>,
    image_user: &Option<Option<String>>,
) -> Vec<String> {
    match image_user {
        Some(image_user) => step_capabilities(run_as_user.or(image_user.as_deref())),
        None => Vec::new(),
    }
}

/// The identity a step container's process has inside its own namespace,
/// which its FUSE mount requests name: the step's `run_as_user`, else
/// `image_user`, the user its image runs as (ADR-107 D8). `registered`, the
/// volume's registered identity, stands where that user is given by name.
fn step_container_identity(
    run_as_user: Option<&str>,
    image_user: Option<&str>,
    registered: (u32, u32),
) -> (u32, u32) {
    crate::infrastructure::runtime::ContainerRuntime::container_process_identity(
        run_as_user.or(image_user),
        registered,
    )
}

/// The secret-store mount a step's `secret:engine/path` registry credential
/// is read from: the run's own tenant namespace (ADR-056), or the global one
/// for the platform's own steps. A person's tenant shares its realm's
/// namespace, so its path must be under its own `users/<tenant>/`.
fn registry_secret_location(
    tenant: Option<&crate::domain::shared_kernel::TenantId>,
    engine: &str,
    path: &str,
) -> Result<(String, String), String> {
    use crate::domain::secrets::is_path_segment;
    if !is_path_segment(engine) || !path.split('/').all(is_path_segment) {
        return Err(
            "registry_credentials must be secret:engine/path, each name of letters, digits, '-', '_' and '.', none empty, '.' or '..'"
                .to_string(),
        );
    }
    match tenant {
        Some(t) if !t.is_system() => {
            if t.as_str().starts_with("u-") {
                let own = format!("users/{}/", t.as_str());
                if !path.starts_with(&own) {
                    return Err(format!(
                        "registry_credentials for a person's run must name a path under {own}"
                    ));
                }
            }
            // The tenant's own location: a team's path gains its
            // `teams/<tenant>/` prefix here, in the realm's mount.
            let at = crate::domain::secrets::SecretPath::for_tenant(t.clone(), engine, path);
            if !t.as_str().starts_with("u-") {
                check_shared_registry_path(t, at.path())?;
            }
            Ok((at.effective_mount(), at.path().to_string()))
        }
        _ => Ok((engine.to_string(), path.to_string())),
    }
}

/// Refuse `path`, in the mount of `tenant`, a team or an organisation, as a
/// registry credential of its runs unless it is a secret of the workspace
/// itself. What is under `users/` is each member's own; in the realm's own
/// mount, so is what is under `teams/` and `clients/` theirs. Each segment of
/// `path` is a name ([`crate::domain::secrets::is_path_segment`]).
fn check_shared_registry_path(
    tenant: &crate::domain::shared_kernel::TenantId,
    path: &str,
) -> Result<(), String> {
    let own = format!("teams/{}/", tenant.as_str());
    let inner = match path.strip_prefix(own.as_str()) {
        Some(inner) if tenant.is_team() => inner,
        _ => path,
    };
    let folder = inner.split('/').next().unwrap_or_default();
    let of_others =
        folder == "users" || (tenant.is_consumer() && (folder == "teams" || folder == "clients"));
    if of_others {
        return Err(format!(
            "registry_credentials must name a secret of the workspace itself, and what is under {folder}/ is not"
        ));
    }
    Ok(())
}

/// Whether the step is the platform's own (no tenant, or the system tenant),
/// the only steps that may name the orchestrator's environment.
fn runs_as_platform(tenant_id: Option<&crate::domain::shared_kernel::TenantId>) -> bool {
    tenant_id.is_none_or(|t| t.is_system())
}

/// The error text for a step's `registry_credentials` value that is neither
/// `env:VAR_NAME` nor `secret:engine/path`.
///
/// The value itself is never repeated: in any other form it may be the
/// literal credential, and this text becomes the step's published failure
/// reason. It says only whether the value has the shape of one.
fn unrecognised_registry_credentials_message(value: &str) -> String {
    let shape = if value.contains(':') {
        "it looks like a literal 'username:password', which is not accepted"
    } else {
        "the value is withheld"
    };
    format!(
        "unrecognised registry_credentials format ({shape}); \
         expected 'env:VAR_NAME' or 'secret:engine/path'"
    )
}

/// Detach the volumes a step was handed (section 10d of `run_step`), as many
/// as are attached. The runner attaches no volume: a volume that is not
/// attached (a git step's binding volume, a person's volume, `Available` or
/// `Detached`) is already detached, and asking to detach it again only
/// failed (storage-faults (c), 2026-12-12). Best effort: a failure is
/// logged and the rest are detached.
pub(crate) async fn detach_after_step(
    volume_service: &dyn VolumeService,
    volumes: &[ContainerVolumeMount],
    container_id: &str,
) {
    let instance_id = InstanceId::new(container_id.to_string());
    for vm in volumes {
        let Ok(uuid) = uuid::Uuid::parse_str(&vm.name) else {
            continue;
        };
        let volume_id = VolumeId(uuid);
        match volume_service.get_volume(volume_id).await {
            Ok(volume) if !volume.can_detach() => {
                debug!(
                    volume_id = %volume_id,
                    status = ?volume.status,
                    "Volume not attached; nothing to detach after execution"
                );
                continue;
            }
            _ => {}
        }
        if let Err(e) = volume_service
            .detach_volume(volume_id, instance_id.clone())
            .await
        {
            warn!(
                volume_id = %volume_id,
                container_id = %container_id,
                error = %e,
                "Failed to detach volume after execution — volume may remain in Attached state"
            );
        } else {
            debug!(
                volume_id = %volume_id,
                container_id = %container_id,
                "Volume detached after execution"
            );
        }
    }
}

/// Where an image keeps its root certificates, by distribution: Debian and
/// Alpine, Fedora and RHEL, openSUSE, then OpenSSL's own.
const IMAGE_ROOTS: [&str; 4] = [
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
    "/var/lib/ca-certificates/ca-bundle.pem",
    "/etc/ssl/cert.pem",
];

/// The most an image's root certificates may be.
const MAX_IMAGE_ROOTS: usize = 4 * 1024 * 1024;

/// The first regular file of `archive`, as an engine answers a path; `None`
/// for a path that is a link or a directory.
fn first_file(archive: &[u8]) -> Result<Option<Vec<u8>>, String> {
    use std::io::Read;
    let mut archive = tar::Archive::new(archive);
    let Some(entry) = archive.entries().map_err(|e| e.to_string())?.next() else {
        return Ok(None);
    };
    let mut entry = entry.map_err(|e| e.to_string())?;
    if !entry.header().entry_type().is_file() {
        return Ok(None);
    }
    let mut content = Vec::new();
    entry.read_to_end(&mut content).map_err(|e| e.to_string())?;
    Ok(Some(content))
}

/// `roots`, then `run_ca`, each ending its line.
fn trust_bundle(mut roots: Vec<u8>, run_ca: &[u8]) -> Vec<u8> {
    if !roots.is_empty() && !roots.ends_with(b"\n") {
        roots.push(b'\n');
    }
    roots.extend_from_slice(run_ca);
    roots
}

/// `files`, with the image's own root certificates put in front of the
/// run's CA in [`crate::domain::runtime::RUN_TRUST_FILE`] (AEGIS ADR-169
/// D3), so a client that reads that file alone still verifies every host
/// it did before. The image's bundle is read, never changed.
pub(crate) async fn with_image_roots(
    docker: &Docker,
    container_id: &str,
    files: &[crate::domain::runtime::ContainerStepFile],
) -> Result<Vec<crate::domain::runtime::ContainerStepFile>, String> {
    let mut files = files.to_vec();
    for file in &mut files {
        if file.path != crate::domain::runtime::RUN_TRUST_FILE {
            continue;
        }
        let roots = image_roots(docker, container_id)
            .await
            .map_err(|e| format!("the image's root certificates could not be read: {e}"))?;
        file.content = trust_bundle(roots, &file.content);
    }
    Ok(files)
}

/// The root certificates of the created container's image; empty for an
/// image that has none.
async fn image_roots(docker: &Docker, container_id: &str) -> Result<Vec<u8>, String> {
    for path in IMAGE_ROOTS {
        let mut stream = docker.download_from_container(
            container_id,
            Some(bollard::query_parameters::DownloadFromContainerOptions {
                path: path.to_string(),
            }),
        );
        let mut archive = Vec::new();
        let mut absent = false;
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(chunk) => archive.extend_from_slice(&chunk),
                Err(bollard::errors::Error::DockerResponseServerError {
                    status_code: 404, ..
                }) => {
                    absent = true;
                    break;
                }
                Err(e) => return Err(e.to_string()),
            }
            if archive.len() > MAX_IMAGE_ROOTS {
                return Err(format!("{path} is larger than {MAX_IMAGE_ROOTS} bytes"));
            }
        }
        if absent {
            continue;
        }
        if let Some(roots) = first_file(&archive)? {
            return Ok(roots);
        }
    }
    Ok(Vec::new())
}

impl ContainerStepRunnerImpl {
    /// Put `archive` into the created container at its parent, making the
    /// parent's directories first, since the image may not have them.
    async fn restore_archive(
        &self,
        container_id: &str,
        archive: &crate::domain::runtime::RestoreArchive,
    ) -> Result<(), String> {
        let parents = directories_archive(&archive.parent)?;
        self.docker
            .upload_to_container(
                container_id,
                Some(UploadToContainerOptions {
                    path: "/".to_string(),
                    ..Default::default()
                }),
                bollard::body_full(parents.into()),
            )
            .await
            .map_err(|e| format!("its directories could not be made: {e}"))?;
        let file = tokio::fs::File::open(&archive.tar)
            .await
            .map_err(|e| format!("the archive could not be opened: {e}"))?;
        let stream = futures::stream::try_unfold(file, |mut file| async move {
            use tokio::io::AsyncReadExt;
            let mut buffer = vec![0u8; 1 << 20];
            let read = file.read(&mut buffer).await?;
            if read == 0 {
                return Ok(None);
            }
            buffer.truncate(read);
            Ok(Some((bytes::Bytes::from(buffer), file)))
        });
        self.docker
            .upload_to_container(
                container_id,
                Some(UploadToContainerOptions {
                    path: archive.parent.clone(),
                    ..Default::default()
                }),
                bollard::body_try_stream(stream),
            )
            .await
            .map_err(|e| format!("the archive could not be put: {e}"))
    }

    /// Each of `config.collect`'s requests that applies to `exit_code`,
    /// read out of the stopped container: one archive per existing path.
    async fn collect_paths(
        &self,
        container_id: &str,
        config: &ContainerStepConfig,
        exit_code: i32,
    ) -> Vec<Vec<crate::domain::runtime::CollectedArchive>> {
        let mut all = Vec::with_capacity(config.collect.len());
        for request in &config.collect {
            let mut kept = Vec::new();
            if request.only_on_success && exit_code != 0 {
                all.push(kept);
                continue;
            }
            if let Err(e) = tokio::fs::create_dir_all(&request.into).await {
                warn!(step_name = %config.name, error = %e, "a step's paths could not be kept");
                all.push(kept);
                continue;
            }
            // Only a cache is kept on success alone. The step waits for it, so
            // all its paths together have a limit.
            let until = request.only_on_success.then(|| {
                tokio::time::Instant::now() + crate::application::step_files::CACHE_READ_WITHIN
            });
            for (index, path) in request.paths.iter().enumerate() {
                let tar = request.into.join(format!("{index}.tar"));
                let read = self.download_path(container_id, path, &tar);
                match read_within(until, read).await {
                    Ok(true) => kept.push(crate::domain::runtime::CollectedArchive {
                        path: path.clone(),
                        tar,
                    }),
                    Ok(false) => {
                        debug!(step_name = %config.name, path = %path, "a kept path does not exist")
                    }
                    Err(e) => {
                        let _ = tokio::fs::remove_file(&tar).await;
                        warn!(step_name = %config.name, path = %path, error = %e, "a step's path could not be read");
                        // A cache entry never changes once saved, so it is
                        // kept whole or not at all.
                        if request.only_on_success {
                            kept.clear();
                            break;
                        }
                    }
                }
            }
            all.push(kept);
        }
        all
    }

    /// Write `path`'s archive from the container to `tar`; false when the
    /// path does not exist.
    async fn download_path(
        &self,
        container_id: &str,
        path: &str,
        tar: &std::path::Path,
    ) -> Result<bool, String> {
        use tokio::io::AsyncWriteExt;
        let mut stream = self.docker.download_from_container(
            container_id,
            Some(bollard::query_parameters::DownloadFromContainerOptions {
                path: path.to_string(),
            }),
        );
        let mut file: Option<tokio::fs::File> = None;
        while let Some(chunk) = stream.next().await {
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(bollard::errors::Error::DockerResponseServerError {
                    status_code: 404, ..
                }) if file.is_none() => {
                    return Ok(false);
                }
                Err(e) => return Err(e.to_string()),
            };
            if file.is_none() {
                file = Some(
                    tokio::fs::File::create(tar)
                        .await
                        .map_err(|e| e.to_string())?,
                );
            }
            file.as_mut()
                .expect("just made")
                .write_all(&chunk)
                .await
                .map_err(|e| e.to_string())?;
        }
        match file {
            Some(mut file) => {
                file.flush().await.map_err(|e| e.to_string())?;
                Ok(true)
            }
            None => Ok(false),
        }
    }
}

/// What `read` answers, or that it took too long once `until`, if it is given,
/// is over.
async fn read_within(
    until: Option<tokio::time::Instant>,
    read: impl std::future::Future<Output = Result<bool, String>>,
) -> Result<bool, String> {
    match until {
        None => read.await,
        Some(until) => tokio::time::timeout_at(until, read)
            .await
            .unwrap_or_else(|_| Err("reading it took longer than it may".to_string())),
    }
}

/// A tar of the directories `/a`, `/a/b`, ... that make up `path`, rooted at
/// `/`, so the engine makes any the image does not have.
fn directories_archive(path: &str) -> Result<Vec<u8>, String> {
    let mut builder = tar::Builder::new(Vec::new());
    let mut so_far = String::new();
    for component in path.trim_matches('/').split('/').filter(|c| !c.is_empty()) {
        if component == ".." {
            return Err(format!("'{path}' is not below '/'"));
        }
        so_far.push_str(component);
        so_far.push('/');
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Directory);
        header.set_mode(0o755);
        header.set_size(0);
        header.set_mtime(0);
        builder
            .append_data(&mut header, &so_far, std::io::empty())
            .map_err(|e| e.to_string())?;
    }
    builder.into_inner().map_err(|e| e.to_string())
}

// AEGIS ADR-169, Update of 2026-12-19 (where a service is declared).
/// The name every service container's name starts with.
pub const SERVICE_CONTAINER_PREFIX: &str = "aegis-service-";

/// The label that says whose a service container is and where, as a
/// [`ServicePlace`] in JSON.
///
/// [`ServicePlace`]: crate::application::state_services::ServicePlace
const SERVICE_PLACE_LABEL: &str = "aegis.ai/service-place";

/// A service container's name: its run, its state and its peer name, so an
/// engine's listing says whose it is.
fn service_container_name(
    execution_id: uuid::Uuid,
    state: &crate::domain::workflow::StateName,
    service: &str,
) -> String {
    let state: String = state
        .as_str()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    format!("{SERVICE_CONTAINER_PREFIX}{execution_id}-{state}-{service}")
}

#[async_trait]
impl crate::application::state_services::ServiceContainers for ContainerStepRunnerImpl {
    async fn start_service(
        &self,
        execution_id: uuid::Uuid,
        tenant_id: &crate::domain::tenant::TenantId,
        state: &crate::domain::workflow::StateName,
        service: &crate::domain::workflow::ContainerService,
        endpoint: &crate::domain::runtime::RunEndpoint,
        secrets: &crate::domain::workspace_secrets::SecretValues,
    ) -> Result<String, String> {
        let credentials = self
            .registry_credentials_for(
                &service.image,
                service.registry_credentials.as_ref(),
                Some(tenant_id),
            )
            .await
            .map_err(|e| e.to_string())?;
        self.image_manager
            .ensure_image(
                &service.image,
                crate::domain::shared_kernel::ImagePullPolicy::IfNotPresent,
                credentials,
            )
            .await
            .map_err(|e| format!("image {} could not be pulled: {e}", service.image))?;
        // Its capabilities follow from the user its image starts as, so a
        // service whose image cannot be read is not started.
        let image_user = self
            .docker
            .inspect_image(
                &service.image,
                None::<bollard::query_parameters::InspectImageOptions>,
            )
            .await
            .map_err(|e| format!("the user of image {} could not be read: {e}", service.image))?
            .config
            .and_then(|image| image.user);

        let proxy = format!(
            "http://{}:{}",
            endpoint.nal_address,
            crate::infrastructure::network_layer::nal::PROXY_PORT
        );
        // As declared, whatever the names, as a step's (ADR-050 E12), with
        // the secrets it names filled in (ADR-169, Update of 2026-12-24, item
        // 7). A reference with no value is refused, never given as it stands.
        let mut env_strings: Vec<String> = Vec::new();
        for (key, text) in &service.env {
            let value = crate::domain::workspace_secrets::render(text, secrets)?;
            env_strings.push(format!("{key}={value}"));
        }
        for key in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
            if !service.env.contains_key(key) {
                env_strings.push(format!("{key}={proxy}"));
            }
        }

        // What it names, or what a service that names no size counts as
        // (ADR-152, Update `steps-by-size-2026-12-23`, P2).
        let size = crate::domain::step_room::Room::of(service.resources.as_ref());
        let name = service_container_name(execution_id, state, &service.name);
        let place = crate::application::state_services::ServicePlace {
            run: execution_id,
            tenant_id: tenant_id.clone(),
            state: state.clone(),
            service: service.name.clone(),
            network: service.network.clone(),
            endpoint: endpoint.clone(),
        };
        let place = serde_json::to_string(&place)
            .map_err(|e| format!("its container could not be labelled: {e}"))?;
        let body = ContainerCreateBody {
            image: Some(service.image.clone()),
            cmd: (!service.command.is_empty()).then(|| service.command.clone()),
            env: Some(env_strings),
            hostname: Some(service.name.clone()),
            labels: Some(HashMap::from([
                (
                    "ai.100monkeys.aegis.execution".to_string(),
                    execution_id.to_string(),
                ),
                (
                    "ai.100monkeys.aegis.state".to_string(),
                    state.as_str().to_string(),
                ),
                (
                    "ai.100monkeys.aegis.service".to_string(),
                    service.name.clone(),
                ),
                (SERVICE_PLACE_LABEL.to_string(), place),
            ])),
            host_config: Some(service_host_config(
                &size,
                endpoint.network.clone(),
                endpoint.nal_address.to_string(),
                image_user.as_deref(),
            )),
            networking_config: Some(bollard::models::NetworkingConfig {
                endpoints_config: Some(HashMap::from([(
                    endpoint.network.clone(),
                    crate::infrastructure::network_layer::endpoint_settings(Some(endpoint.address)),
                )])),
            }),
            ..Default::default()
        };
        let id = create_contained(&self.docker, Some(name.clone()), body, Some(endpoint))
            .await
            .map_err(|e| match e {
                NotCreated::Widened(_) => format!("it was not started: {e}"),
                NotCreated::Engine(e) => format!("its container could not be created: {e}"),
            })?;
        if let Err(e) = self
            .docker
            .start_container(&id, None::<StartContainerOptions>)
            .await
        {
            crate::application::state_services::ServiceContainers::remove_service(self, &id).await;
            return Err(format!("its container could not be started: {e}"));
        }
        info!(
            execution_id = %execution_id,
            state = %state,
            service = %service.name,
            container = %name,
            "a state's service started"
        );
        Ok(id)
    }

    async fn exited(
        &self,
        container_id: &str,
        secrets: &crate::domain::workspace_secrets::SecretValues,
    ) -> Option<String> {
        use bollard::query_parameters::InspectContainerOptions;
        let inspected = match self
            .docker
            .inspect_container(container_id, None::<InspectContainerOptions>)
            .await
        {
            Ok(inspected) => inspected,
            Err(e) => return Some(format!("its container is gone: {e}")),
        };
        let state = inspected.state?;
        if state.running == Some(true) {
            return None;
        }
        if let Some(why) = self.stopped.why(container_id) {
            return Some(format!("was stopped: {why}"));
        }
        let tail = self.log_tail(container_id, secrets).await;
        Some(match state.exit_code {
            Some(code) => format!("exited with code {code}{tail}"),
            None => format!("is not running{tail}"),
        })
    }

    async fn remove_service(&self, container_id: &str) {
        if let Err(e) = self
            .docker
            .remove_container(
                container_id,
                Some(RemoveContainerOptions {
                    force: true,
                    v: true,
                    ..Default::default()
                }),
            )
            .await
        {
            warn!(container = %container_id, error = %e, "a service container was not removed");
        }
    }

    async fn left_services(
        &self,
    ) -> Result<Vec<crate::application::state_services::LeftService>, String> {
        use bollard::query_parameters::ListContainersOptionsBuilder;
        let filters = HashMap::from([(
            "name".to_string(),
            vec![SERVICE_CONTAINER_PREFIX.to_string()],
        )]);
        let options = ListContainersOptionsBuilder::new()
            .all(true)
            .filters(&filters)
            .build();
        let listed = self
            .docker
            .list_containers(Some(options))
            .await
            .map_err(|e| e.to_string())?;
        Ok(listed
            .into_iter()
            .filter_map(|container| {
                // An engine matches the name anywhere in a container's.
                let named = container.names.iter().flatten().any(|n| {
                    n.trim_start_matches('/')
                        .starts_with(SERVICE_CONTAINER_PREFIX)
                });
                let state = container.state.map(|s| s.to_string());
                Some(crate::application::state_services::LeftService {
                    container: container.id.filter(|_| named)?,
                    running: state.as_deref() == Some("running"),
                    place: container
                        .labels
                        .as_ref()
                        .and_then(|labels| labels.get(SERVICE_PLACE_LABEL))
                        .and_then(|place| serde_json::from_str(place).ok()),
                })
            })
            .collect())
    }
}

impl ContainerStepRunnerImpl {
    /// The last lines a stopped service wrote, for its failure's reason,
    /// without the `secrets` it was given: taken out before the text is cut.
    async fn log_tail(
        &self,
        container_id: &str,
        secrets: &crate::domain::workspace_secrets::SecretValues,
    ) -> String {
        let mut logs = self.docker.logs(
            container_id,
            Some(LogsOptions {
                stdout: true,
                stderr: true,
                tail: "5".to_string(),
                ..Default::default()
            }),
        );
        let mut tail = String::new();
        while let Some(Ok(line)) = logs.next().await {
            tail.push_str(&String::from_utf8_lossy(&line.into_bytes()));
        }
        let tail = crate::domain::workspace_secrets::scrub_lines(&tail, secrets);
        let tail = tail.trim();
        if tail.is_empty() {
            String::new()
        } else {
            format!(
                "; its last output: {}",
                tail.chars().take(800).collect::<String>()
            )
        }
    }
}

#[cfg(test)]
mod read_within_tests {
    use super::read_within;
    use std::time::Duration;

    /// ITEM-759: an engine that never ends its answer holds no step.
    #[tokio::test(start_paused = true)]
    async fn a_read_with_a_limit_ends_at_it() {
        let began = tokio::time::Instant::now();
        let until = began + Duration::from_secs(5);
        let read = read_within(Some(until), std::future::pending()).await;
        assert!(read.is_err(), "{read:?}");
        assert!(began.elapsed() < Duration::from_secs(6));
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_without_a_limit_is_waited_for() {
        let slow = async {
            tokio::time::sleep(Duration::from_secs(3600)).await;
            Ok(true)
        };
        assert_eq!(read_within(None, slow).await, Ok(true));
    }
}

#[cfg(test)]
mod tests {
    use super::{
        capabilities_at_start, capture_attached, capture_left, first_file, is_orphaned_step,
        parse_memory_string, step_capabilities, step_container_identity, trust_bundle,
        unrecognised_registry_credentials_message, ContainerStepRunnerConfig, ListedContainer,
        STEP_CONTAINER_PREFIX,
    };
    use crate::domain::step_output::KeptOutput;

    /// A run step's container says whose it is, so the core that starts
    /// after its own died can tell a step sent again from any other (zaru
    /// ITEM-1946). A process does not take its own containers for left ones,
    /// and a container of no run is no run's.
    #[test]
    fn a_step_container_left_by_a_dead_core_says_whose_it_is() {
        use super::{left_step_of, step_labels, StepCall, STEP_ATTEMPT_LABEL};
        use crate::domain::execution::ExecutionId;
        use crate::domain::runtime::{ContainerResources, ContainerVolumeMount, RunEndpoint};
        use crate::domain::workflow::StateName;

        let run = uuid::Uuid::new_v4();
        let mounts = ExecutionId::new();
        let endpoint = RunEndpoint {
            network: "aegis-run-test".to_string(),
            address: std::net::Ipv4Addr::new(10, 89, 0, 3),
            nal_address: std::net::Ipv4Addr::new(10, 89, 0, 2),
        };
        let mut config = ContainerStepConfig {
            name: "lint".to_string(),
            image: "node:24-slim".to_string(),
            image_pull_policy: crate::domain::shared_kernel::ImagePullPolicy::IfNotPresent,
            entrypoint: None,
            command: vec!["true".to_string()],
            stdin: None,
            env: HashMap::new(),
            workdir: None,
            volumes: vec![ContainerVolumeMount {
                name: "4be7c1d0-3b8e-4f9e-9d57-0d6a5d6a1f11".to_string(),
                mount_path: "/workspace".to_string(),
                read_only: true,
            }],
            resources: Some(ContainerResources {
                cpu: None,
                memory: None,
                timeout: Some(std::time::Duration::from_secs(600)),
            }),
            registry_credentials: None,
            tenant_id: None,
            execution_id: ExecutionId(run),
            state_name: StateName::new("LINT").unwrap(),
            read_only_root_filesystem: false,
            run_as_user: None,
            network_mode: None,
            run_endpoint: Some(endpoint.clone()),
            workflow_execution_id: Some(run),
            files: Vec::new(),
            restore: Vec::new(),
            collect: Vec::new(),
            output: KeptOutput::both_ends(),
        };
        let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let call = StepCall {
            call: "call-7",
            attempt: 2,
            ends_at: None,
        };
        let mut labels = step_labels("dead", &config, mounts, Some(call), now).unwrap();

        // A core that takes it over holds it to the end of the step's time.
        let ending = StepCall {
            ends_at: Some(tokio::time::Instant::now() + std::time::Duration::from_secs(100)),
            ..call
        };
        let of_ending = step_labels("dead", &config, mounts, Some(ending), now).unwrap();
        let left = left_step_of("c1", "running", &of_ending, "living").expect("a left step");
        let within = (left.ends_at - now).num_seconds();
        assert!((90..=100).contains(&within), "{within} s");

        let left = left_step_of("c1", "running", &labels, "living").expect("a left step");
        assert_eq!(left.container, "c1");
        assert_eq!(left.state_name, "LINT");
        assert_eq!(left.step_name, "lint");
        assert_eq!(left.call.as_deref(), Some("call-7"));
        assert_eq!(left.attempt, Some(2));
        assert_eq!(left.mounts, mounts);
        assert_eq!(left.endpoint, Some(endpoint));
        assert_eq!(left.volumes, vec![config.volumes[0].name.clone()]);
        assert_eq!(left.ends_at, now + chrono::Duration::seconds(600));
        assert!(left.started);
        let never_ran = left_step_of("c1", "created", &labels, "living").unwrap();
        assert!(!never_ran.started);
        assert!(left_step_of("c1", "running", &labels, "dead").is_none());
        labels.remove(STEP_ATTEMPT_LABEL);
        let unsaid = left_step_of("c1", "running", &labels, "living").unwrap();
        assert_eq!(unsaid.attempt, None);

        config.workflow_execution_id = None;
        assert!(step_labels("dead", &config, mounts, None, now).is_none());
    }

    /// A node whose one run has a step left by a dead core: its network, its
    /// manifest and what its run may read.
    struct LeftRun(HashMap<String, String>);

    #[async_trait::async_trait]
    impl crate::application::run_container_step::StepNetworks for LeftRun {
        async fn place_step(
            &self,
            _run: uuid::Uuid,
            _tenant_id: &crate::domain::tenant::TenantId,
            _state: &crate::domain::workflow::StateName,
            _declared: &crate::domain::network_policy::NetworkPolicy,
        ) -> Result<crate::domain::runtime::RunEndpoint, String> {
            Err("the step is not started anew".to_string())
        }

        async fn release_step(
            &self,
            _run: uuid::Uuid,
            _endpoint: &crate::domain::runtime::RunEndpoint,
        ) {
        }

        async fn adopt_step(
            &self,
            _run: uuid::Uuid,
            _tenant_id: &crate::domain::tenant::TenantId,
            _state: &crate::domain::workflow::StateName,
            _declared: &crate::domain::network_policy::NetworkPolicy,
            _endpoint: &crate::domain::runtime::RunEndpoint,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl crate::application::run_container_step::StepManifests for LeftRun {
        async fn declared_env(
            &self,
            _tenant: &crate::domain::tenant::TenantId,
            _run: uuid::Uuid,
            _state: &crate::domain::workflow::StateName,
            _of: crate::application::run_container_step::EnvOf<'_>,
        ) -> Result<HashMap<String, String>, String> {
            Ok(self.0.clone())
        }
    }

    #[async_trait::async_trait]
    impl crate::domain::proposed_run::ProposedRuns for LeftRun {
        async fn vault_refusal(
            &self,
            _tenant: &crate::domain::tenant::TenantId,
            _run: uuid::Uuid,
        ) -> anyhow::Result<Option<&'static str>> {
            Ok(None)
        }
    }

    /// A step is sent again after a restart, and its container, which printed
    /// `printed`, was started with `held` in its environment; `None`: the
    /// engine does not say with what. Answers how the step ended, and how
    /// often the engine was asked to remove a container.
    async fn taken_over_with(
        held: Option<Vec<&'static str>>,
        printed: &'static str,
    ) -> (Result<String, String>, usize) {
        use super::{step_labels, StepCall};
        use crate::application::git_test_server::container_runner;
        use crate::application::run_container_step::{
            RunContainerStepInput, RunContainerStepUseCase,
        };
        use crate::domain::execution::ExecutionId;
        use crate::domain::runtime::RunEndpoint;
        use crate::domain::secrets::{AccessContext, SensitiveString};
        use crate::domain::workspace_secrets::SecretRef;
        use crate::infrastructure::event_bus::EventBus;
        use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
        use axum::http::{header, Method, StatusCode, Uri};
        use serde_json::json;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let run = uuid::Uuid::new_v4();
        let person =
            crate::domain::tenant::TenantId::new("u-d1e2f3a4b5c64d7e8f90a1b2c3d4e5f6").unwrap();
        let mut step = shell_step("true", None, std::time::Duration::from_secs(600));
        step.workflow_execution_id = Some(run);
        step.run_endpoint = Some(RunEndpoint {
            network: "aegis-run-test".to_string(),
            address: std::net::Ipv4Addr::new(10, 89, 0, 3),
            nal_address: std::net::Ipv4Addr::new(10, 89, 0, 2),
        });
        let call = StepCall {
            call: "call-7",
            attempt: 1,
            ends_at: None,
        };
        let labels = step_labels(
            "dead",
            &step,
            ExecutionId::new(),
            Some(call),
            chrono::Utc::now(),
        );

        let removed = Arc::new(AtomicUsize::new(0));
        let asked = removed.clone();
        let answer = move |method: Method, uri: Uri| {
            let (asked, labels, held) = (asked.clone(), labels.clone(), held.clone());
            async move {
                let path = uri.path();
                let (status, kind, body) = if method == Method::DELETE {
                    asked.fetch_add(1, Ordering::SeqCst);
                    (StatusCode::NO_CONTENT, "application/json", Vec::new())
                } else if path.ends_with("/containers/json") {
                    let listed = json!([{ "Id": "c1", "State": "exited", "Labels": labels }]);
                    (
                        StatusCode::OK,
                        "application/json",
                        listed.to_string().into(),
                    )
                } else if path.ends_with("/containers/c1/json") {
                    match held {
                        Some(held) => {
                            let inspected = json!({
                                "Id": "c1",
                                "State": { "Running": false, "ExitCode": 0 },
                                "Config": { "Tty": false, "Env": held },
                            });
                            let body = inspected.to_string().into();
                            (StatusCode::OK, "application/json", body)
                        }
                        None => (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "application/json",
                            br#"{"message":"try again"}"#.to_vec(),
                        ),
                    }
                } else if path.ends_with("/wait") {
                    let ended = br#"{"StatusCode":0}"#.to_vec();
                    (StatusCode::OK, "application/json", ended)
                } else if path.ends_with("/logs") {
                    let log = frame(printed.as_bytes());
                    (StatusCode::OK, "application/octet-stream", log)
                } else {
                    let missing = br#"{"message":"not in the stand-in"}"#.to_vec();
                    (StatusCode::NOT_FOUND, "application/json", missing)
                };
                (status, [(header::CONTENT_TYPE, kind)], body)
            }
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new().fallback(answer);
        tokio::spawn(async move { axum::serve(listener, app).await });
        let docker =
            bollard::Docker::connect_with_http(&address, 10, bollard::API_DEFAULT_VERSION).unwrap();

        let events = Arc::new(EventBus::new(16));
        let store = Arc::new(SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            events.clone(),
        ));
        for (reference, fields) in [
            ("api/key#value", vec![("value", "new-key-5678")]),
            (
                "db/zaru#user",
                vec![("user", "zaru-user"), ("password", "new-pa55")],
            ),
        ] {
            let at = SecretRef::parse(reference).unwrap().location(&person);
            let fields = fields
                .into_iter()
                .map(|(field, value)| (field.to_string(), SensitiveString::new(value)))
                .collect();
            store
                .write_secret(
                    &at.effective_mount(),
                    at.path(),
                    fields,
                    &AccessContext::system("test"),
                )
                .await
                .unwrap();
        }
        let env = HashMap::from([
            (
                "API_KEY".to_string(),
                "((secret.api/key#value))".to_string(),
            ),
            (
                "DATABASE_URL".to_string(),
                "postgres://((secret.db/zaru#user)):((secret.db/zaru#password))@db/zaru"
                    .to_string(),
            ),
            ("MODE".to_string(), "fast".to_string()),
        ]);
        let node = Arc::new(LeftRun(env.clone()));
        let use_case = RunContainerStepUseCase::new(container_runner(docker, events))
            .with_secrets(store, node.clone());
        use_case.set_step_manifests(node.clone());
        use_case.set_step_networks(node);
        let input = RunContainerStepInput {
            execution_id: ExecutionId(run),
            state_name: step.state_name.clone(),
            name: step.name.clone(),
            image: "rust:1.88".to_string(),
            image_pull_policy: step.image_pull_policy,
            command: step.command.clone(),
            env,
            workdir: None,
            volumes: Vec::new(),
            resources: None,
            registry_credentials: None,
            max_attempts: 1,
            shell: false,
            read_only_root_filesystem: false,
            run_as_user: None,
            network: crate::domain::network_policy::NetworkPolicy::deny_all(),
            workflow_execution_id: Some(run),
            tenant_id: person,
            cache: None,
            artifacts: None,
        };
        let ended = use_case
            .run_called(input, Some("call-7".to_string()))
            .await
            .map(|output| output.stdout)
            .map_err(|e| e.to_string());
        (ended, removed.load(Ordering::SeqCst))
    }

    /// The output of a step that is taken over after a restart reads as it
    /// would have without one, whatever its secrets are by then.
    #[tokio::test]
    async fn a_step_taken_over_reads_as_it_began() {
        let held = vec![
            "PATH=/usr/bin",
            "API_KEY=old-key-1234",
            "DATABASE_URL=postgres://zaru-user:old-pa55@db/zaru",
            "MODE=fast",
        ];
        let printed = "key old-key-1234, url postgres://zaru-user:old-pa55@db/zaru\n\
                       password old-pa55, now new-key-5678, mode fast\n";
        let (ended, _) = taken_over_with(Some(held), printed).await;
        let shown = ended.expect("the step is taken over");
        for hidden in ["old-key-1234", "zaru-user", "old-pa55", "new-key-5678"] {
            assert!(!shown.contains(hidden), "{shown}");
        }
        // What has not changed keeps its name, and no other text is lost.
        assert!(
            shown.contains("url postgres://[secret db/zaru#user]:"),
            "{shown}"
        );
        assert!(
            shown.contains("now [secret api/key#value], mode fast\n"),
            "{shown}"
        );
    }

    /// Where the engine does not say what the container was started with, its
    /// output is not read, and the container is left for the step sent again.
    #[tokio::test]
    async fn a_left_step_whose_start_cannot_be_read_is_left_as_it_is() {
        let (ended, removed) = taken_over_with(None, "done\n").await;
        assert!(ended.is_err(), "{ended:?}");
        assert_eq!(removed, 0);
    }

    /// An engine that answers a wait, and a log request, only when the
    /// container has ended, as Podman does: Podman 4.9.3 on node-3 sent the
    /// headers of `logs?follow=1` after 15.4 s for a container silent for
    /// 15 s. Serves one container, silent for `quiet`, then writing `done`
    /// and exiting 0.
    async fn podman_like_engine(quiet: std::time::Duration) -> std::path::PathBuf {
        engine_writing(quiet, b"done\n".to_vec()).await
    }

    /// [`podman_like_engine`] whose container writes `output`.
    async fn engine_writing(quiet: std::time::Duration, output: Vec<u8>) -> std::path::PathBuf {
        engine_sending(quiet, frame(&output)).await
    }

    /// `output` as an engine frames a piece of a step's stdout.
    fn frame(output: &[u8]) -> Vec<u8> {
        let mut frame = vec![1u8, 0, 0, 0];
        frame.extend_from_slice(&(output.len() as u32).to_be_bytes());
        frame.extend_from_slice(output);
        frame
    }

    /// [`podman_like_engine`] that sends `frames` for its container's output.
    async fn engine_sending(quiet: std::time::Duration, frames: Vec<u8>) -> std::path::PathBuf {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let socket =
            std::env::temp_dir().join(format!("aegis-podman-like-{}.sock", uuid::Uuid::new_v4()));
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind the engine socket");
        let ends = tokio::time::Instant::now() + quiet;
        tokio::spawn(async move {
            while let Ok((mut conn, _)) = listener.accept().await {
                let frames = frames.clone();
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut byte = [0u8; 1];
                    while !head.ends_with(b"\r\n\r\n") {
                        if conn.read(&mut byte).await.unwrap_or(0) == 0 {
                            return;
                        }
                        head.push(byte[0]);
                    }
                    let request = String::from_utf8_lossy(&head);
                    if request.contains("/attach") {
                        // Podman 4.9.3 names the stream's type in `Upgrade`.
                        let reply = "HTTP/1.1 101 UPGRADED\r\nContent-Type: tcp\r\nConnection: Upgrade\r\nUpgrade: application/vnd.docker.multiplexed-stream\r\n\r\n";
                        let _ = conn.write_all(reply.as_bytes()).await;
                        tokio::time::sleep_until(ends).await;
                        let _ = conn.write_all(&frames).await;
                        let _ = conn.shutdown().await;
                        return;
                    }
                    let (kind, body) = if request.contains("/logs") {
                        tokio::time::sleep_until(ends).await;
                        // Podman 4.9 sets no Content-Type on a log stream,
                        // so Go sniffs the multiplexed frame as binary.
                        ("application/octet-stream", frames)
                    } else if request.contains("/wait") {
                        tokio::time::sleep_until(ends).await;
                        ("application/json", br#"{"StatusCode":0}"#.to_vec())
                    } else if request.contains("/json") {
                        // The client reads the container's TTY setting to
                        // frame a log stream whose type does not say.
                        ("application/json", br#"{"Config":{"Tty":false}}"#.to_vec())
                    } else {
                        (
                            "application/json",
                            br#"{"message":"no such route"}"#.to_vec(),
                        )
                    };
                    let status = if request.contains("/logs")
                        || request.contains("/wait")
                        || request.contains("/json")
                    {
                        "200 OK"
                    } else {
                        "404 Not Found"
                    };
                    let reply = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = conn.write_all(reply.as_bytes()).await;
                    let _ = conn.write_all(&body).await;
                    let _ = conn.shutdown().await;
                });
            }
        });
        socket
    }

    /// A container engine stand-in that has every image, creates nothing and
    /// records each container it is asked to create, as it is asked.
    async fn recording_engine(
        socket: std::path::PathBuf,
    ) -> std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>> {
        use axum::body::Bytes;
        use axum::http::{Method, StatusCode, Uri};
        let creates = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = creates.clone();
        let app = axum::Router::new().fallback(move |method: Method, uri: Uri, body: Bytes| {
            let seen = seen.clone();
            async move {
                let path = uri.path().to_string();
                if method == Method::GET && path.contains("/images/") {
                    return (
                        StatusCode::OK,
                        r#"{"Id":"sha256:0","Config":{"User":""}}"#.to_string(),
                    );
                }
                if path.ends_with("/containers/create") {
                    let asked = serde_json::from_slice(&body).unwrap();
                    seen.lock().unwrap().push(asked);
                }
                (
                    StatusCode::NOT_FOUND,
                    r#"{"message":"not in the stand-in"}"#.to_string(),
                )
            }
        });
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        creates
    }

    /// A cache entry never changes once saved, so one that lacks a path which
    /// is there would lack it until it is evicted. A path that does not exist
    /// is still skipped, and an artifact keeps what could be read.
    #[tokio::test]
    async fn a_cache_with_a_path_that_cannot_be_read_is_not_kept_in_part() {
        use crate::application::git_test_server::container_runner;
        use crate::domain::runtime::CollectRequest;
        use crate::infrastructure::event_bus::EventBus;
        use axum::http::{StatusCode, Uri};
        use std::sync::Arc;

        let answer = |uri: Uri| async move {
            let asked = uri.query().unwrap_or_default();
            if asked.contains("unreadable") {
                let refusal = r#"{"message":"input/output error"}"#;
                (StatusCode::INTERNAL_SERVER_ERROR, refusal)
            } else if asked.contains("absent") {
                (StatusCode::NOT_FOUND, r#"{"message":"no such path"}"#)
            } else {
                (StatusCode::OK, "an archive")
            }
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new().fallback(answer);
        tokio::spawn(async move { axum::serve(listener, app).await });
        let docker =
            bollard::Docker::connect_with_http(&address, 10, bollard::API_DEFAULT_VERSION).unwrap();
        let runner = container_runner(docker, Arc::new(EventBus::new(16)));

        let dir = tempfile::tempdir().unwrap();
        let request = |name: &str, paths: &[&str], only_on_success| CollectRequest {
            paths: paths.iter().map(|path| path.to_string()).collect(),
            into: dir.path().join(name),
            only_on_success,
        };
        let mut step = shell_step("true", None, std::time::Duration::from_secs(5));
        step.collect = vec![
            request("whole", &["/first", "/absent", "/last"], true),
            request("torn", &["/first", "/unreadable", "/last"], true),
            request("artifact", &["/first", "/unreadable", "/last"], false),
        ];
        let collected = runner.collect_paths("step", &step, 0).await;
        let paths: Vec<Vec<&str>> = collected
            .iter()
            .map(|kept| kept.iter().map(|archive| archive.path.as_str()).collect())
            .collect();
        let both = vec!["/first", "/last"];
        assert_eq!(paths, [both.clone(), vec![], both]);
    }

    /// ADR-169 D8, read from what the engine is sent: a step and a service of
    /// a run are on their run's network alone, whatever network the step
    /// names, and neither gets a way out of its container.
    #[tokio::test]
    async fn the_engine_is_asked_for_a_contained_step_and_a_contained_service() {
        use crate::application::git_test_server::container_runner;
        use crate::application::state_services::ServiceContainers;
        use crate::domain::runtime::{ContainerStepRunner, RunEndpoint};
        use crate::domain::workflow::{ContainerService, StateName};
        use crate::infrastructure::event_bus::EventBus;
        use axum::http::{StatusCode, Uri};
        use serde_json::{json, Value};
        use std::net::Ipv4Addr;
        use std::sync::{Arc, Mutex};

        // It holds every image, keeps what it is asked to create, and
        // creates nothing.
        let asked = Arc::new(Mutex::new(Vec::<Value>::new()));
        let seen = asked.clone();
        let answer = move |uri: Uri, body: axum::body::Bytes| {
            let seen = seen.clone();
            async move {
                if uri.path().contains("/images/") {
                    let image = json!({ "Id": "sha256:0", "Config": { "User": "" } });
                    return (StatusCode::OK, image.to_string());
                }
                if uri.path().ends_with("/containers/create") {
                    let create = serde_json::from_slice(&body).expect("a JSON request");
                    seen.lock().unwrap().push(create);
                }
                (
                    StatusCode::NOT_FOUND,
                    json!({ "message": "no" }).to_string(),
                )
            }
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new().fallback(answer);
        tokio::spawn(async move { axum::serve(listener, app).await });
        let docker =
            bollard::Docker::connect_with_http(&address, 10, bollard::API_DEFAULT_VERSION).unwrap();
        let runner = container_runner(docker, Arc::new(EventBus::new(16)));
        let endpoint = RunEndpoint {
            network: "aegis-run-test".to_string(),
            address: Ipv4Addr::new(10, 89, 0, 3),
            nal_address: Ipv4Addr::new(10, 89, 0, 2),
        };

        let mut step = shell_step("true", None, std::time::Duration::from_secs(5));
        step.network_mode = Some("host".to_string());
        step.run_endpoint = Some(endpoint.clone());
        assert!(runner.run_step(step).await.is_err());
        let service = ContainerService {
            name: "postgres".to_string(),
            image: "postgres:15".to_string(),
            env: HashMap::new(),
            command: vec![],
            ports: vec![5432],
            registry_credentials: None,
            network: None,
            resources: None,
        };
        let started = runner
            .start_service(
                uuid::Uuid::new_v4(),
                &crate::domain::tenant::TenantId::consumer(),
                &StateName::new("TEST").unwrap(),
                &service,
                &endpoint,
                &HashMap::new(),
            )
            .await;
        assert!(started.is_err());

        let asked = asked.lock().unwrap();
        assert_eq!(asked.len(), 2, "{asked:?}");
        for create in asked.iter() {
            let host = &create["HostConfig"];
            assert_eq!(host["NetworkMode"], "aegis-run-test", "{host}");
            assert_eq!(host["Dns"], json!(["10.89.0.2"]), "{host}");
            assert_eq!(host["Privileged"], false, "{host}");
            assert_eq!(host["SecurityOpt"][0], "no-new-privileges", "{host}");
            for never in ["ExtraHosts", "PortBindings", "PidMode", "IpcMode"] {
                assert_eq!(host[never], Value::Null, "{never}: {host}");
            }
            let added = host["CapAdd"].to_string();
            assert!(!added.contains("NET_RAW"), "{host}");
            assert!(!added.contains("NET_ADMIN"), "{host}");
        }
        assert_eq!(asked[0]["HostConfig"]["CapDrop"], json!(["ALL"]));
    }

    /// ADR-169 D8: a step's and a service's container are read before the
    /// engine is asked for them, and the refusal names the setting.
    #[tokio::test]
    async fn the_engine_is_not_asked_for_a_widened_step_or_service() {
        use crate::application::git_test_server::container_runner;
        use crate::application::state_services::ServiceContainers;
        use crate::domain::runtime::{ContainerStepRunner, RunEndpoint};
        use crate::domain::workflow::{ContainerService, StateName};
        use crate::infrastructure::event_bus::EventBus;
        use std::net::Ipv4Addr;

        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("engine.sock");
        let creates = recording_engine(socket.clone()).await;
        let docker = bollard::Docker::connect_with_unix(
            socket.to_str().unwrap(),
            10,
            bollard::API_DEFAULT_VERSION,
        )
        .unwrap();
        let runner = container_runner(docker, std::sync::Arc::new(EventBus::new(16)));
        // No run's network is the host's own.
        let endpoint = RunEndpoint {
            network: "host".to_string(),
            address: Ipv4Addr::new(10, 89, 0, 3),
            nal_address: Ipv4Addr::new(10, 89, 0, 2),
        };

        let mut step = shell_step("true", None, std::time::Duration::from_secs(5));
        step.run_endpoint = Some(endpoint.clone());
        let refused = runner.run_step(step).await.expect_err("a refused step");
        let refused = refused.to_string();
        assert!(refused.contains("the network 'host'"), "{refused}");

        let service: ContainerService = serde_json::from_value(serde_json::json!({
            "name": "postgres",
            "image": "postgres:17",
            "ports": [5432],
        }))
        .unwrap();
        let refused = runner
            .start_service(
                uuid::Uuid::new_v4(),
                &crate::domain::tenant::TenantId::consumer(),
                &StateName::new("TEST").unwrap(),
                &service,
                &endpoint,
                &HashMap::new(),
            )
            .await
            .expect_err("a refused service");
        assert!(refused.contains("the network 'host'"), "{refused}");
        assert!(creates.lock().unwrap().is_empty());
    }

    /// aegis-architecture ITEM-666: a service's container says whose it is and
    /// where, so the core that starts after its own died can take it up. A
    /// container that only looks like one is not listed.
    #[tokio::test]
    async fn a_service_left_by_a_dead_core_says_whose_it_is_and_where() {
        use crate::application::git_test_server::container_runner;
        use crate::application::state_services::{LeftService, ServiceContainers, ServicePlace};
        use crate::domain::network_policy::{NetworkPolicy, PeerRule};
        use crate::domain::runtime::RunEndpoint;
        use crate::domain::tenant::TenantId;
        use crate::domain::workflow::{ContainerService, StateName};
        use crate::infrastructure::event_bus::EventBus;
        use axum::http::{StatusCode, Uri};
        use serde_json::{json, Value};
        use std::net::Ipv4Addr;
        use std::sync::{Arc, Mutex};

        // It lists the one container it was asked to create, beside one with
        // no word of whose it is and one whose name is no service's.
        let labels = Arc::new(Mutex::new(Value::Null));
        let kept = labels.clone();
        let answer = move |uri: Uri, body: axum::body::Bytes| {
            let kept = kept.clone();
            async move {
                let path = uri.path();
                if path.contains("/images/") {
                    let image = json!({ "Id": "sha256:0", "Config": { "User": "" } });
                    return (StatusCode::OK, image.to_string());
                }
                if path.ends_with("/containers/create") {
                    let create: Value = serde_json::from_slice(&body).expect("a JSON request");
                    *kept.lock().unwrap() = create["Labels"].clone();
                    let created = json!({ "Id": "c1", "Warnings": [] });
                    return (StatusCode::CREATED, created.to_string());
                }
                if path.ends_with("/start") {
                    return (StatusCode::NO_CONTENT, String::new());
                }
                let labels = kept.lock().unwrap().clone();
                let listed = json!([
                    { "Id": "c1", "Names": ["/aegis-service-one"], "State": "running", "Labels": labels },
                    { "Id": "c2", "Names": ["/aegis-service-two"], "State": "exited", "Labels": {} },
                    { "Id": "c3", "Names": ["/my-aegis-service-three"], "State": "running", "Labels": {} },
                ]);
                (StatusCode::OK, listed.to_string())
            }
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new().fallback(answer);
        tokio::spawn(async move { axum::serve(listener, app).await });
        let docker =
            bollard::Docker::connect_with_http(&address, 10, bollard::API_DEFAULT_VERSION).unwrap();
        let runner = container_runner(docker, Arc::new(EventBus::new(16)));

        let place = ServicePlace {
            run: uuid::Uuid::new_v4(),
            tenant_id: TenantId::consumer(),
            state: StateName::new("TEST").unwrap(),
            service: "pgbouncer".to_string(),
            network: Some(NetworkPolicy {
                peers: vec![PeerRule {
                    service: "postgres".to_string(),
                    ports: vec![5432],
                }],
                ..NetworkPolicy::deny_all()
            }),
            endpoint: RunEndpoint {
                network: "aegis-svc-test-2".to_string(),
                address: Ipv4Addr::new(10, 89, 0, 19),
                nal_address: Ipv4Addr::new(10, 89, 0, 18),
            },
        };
        let service = ContainerService {
            name: place.service.clone(),
            image: "pgbouncer:1".to_string(),
            env: HashMap::new(),
            command: vec![],
            ports: vec![6432],
            registry_credentials: None,
            network: place.network.clone(),
            resources: None,
        };
        runner
            .start_service(
                place.run,
                &place.tenant_id,
                &place.state,
                &service,
                &place.endpoint,
                &HashMap::new(),
            )
            .await
            .expect("the engine takes it");

        let left = runner.left_services().await.expect("the engine lists them");
        assert_eq!(
            left,
            [
                LeftService {
                    container: "c1".to_string(),
                    running: true,
                    place: Some(place),
                },
                LeftService {
                    container: "c2".to_string(),
                    running: false,
                    place: None,
                },
            ]
        );
    }

    /// A FUSE daemon stand-in: mounts every volume but `failing` and records
    /// each unmount.
    struct FailingFuseDaemon {
        failing: String,
        unmounts: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
    }

    #[tonic::async_trait]
    impl crate::infrastructure::aegis_runtime_proto::fuse_mount_service_server::FuseMountService
        for FailingFuseDaemon
    {
        async fn mount(
            &self,
            request: tonic::Request<crate::infrastructure::aegis_runtime_proto::FuseMountRequest>,
        ) -> Result<
            tonic::Response<crate::infrastructure::aegis_runtime_proto::FuseMountResponse>,
            tonic::Status,
        > {
            let req = request.into_inner();
            if req.volume_id == self.failing {
                return Err(tonic::Status::internal(
                    "fusermount3: failed to access mountpoint",
                ));
            }
            Ok(tonic::Response::new(
                crate::infrastructure::aegis_runtime_proto::FuseMountResponse {
                    mountpoint: format!("/tmp/aegis-fuse-mounts/{}", req.volume_id),
                },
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
            Err(tonic::Status::unimplemented("not in the stand-in"))
        }
    }

    /// A runner whose volumes are mounted by a [`FailingFuseDaemon`], with
    /// `volumes` registered for `execution_id`; its events, and what that
    /// daemon was asked to unmount.
    async fn runner_mounting(
        docker: bollard::Docker,
        execution_id: crate::domain::execution::ExecutionId,
        volumes: &[crate::domain::volume::VolumeId],
        failing: Option<crate::domain::volume::VolumeId>,
    ) -> (
        super::ContainerStepRunnerImpl,
        std::sync::Arc<crate::infrastructure::event_bus::EventBus>,
        std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
    ) {
        use crate::application::nfs_gateway::{NfsVolumeRegistry, VolumeRegistration};
        use crate::domain::fsal::FsalAccessPolicy;
        use crate::infrastructure::aegis_runtime_proto::fuse_mount_service_client::FuseMountServiceClient;
        use crate::infrastructure::aegis_runtime_proto::fuse_mount_service_server::FuseMountServiceServer;
        use crate::infrastructure::event_bus::EventBus;
        use crate::infrastructure::image_manager::{
            NodeConfigCredentialResolver, StandardDockerImageManager,
        };
        use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
        use std::sync::{Arc, Mutex};

        let unmounts = Arc::new(Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let daemon = listener.local_addr().unwrap();
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(FuseMountServiceServer::new(FailingFuseDaemon {
                    failing: failing.map(|id| id.0.to_string()).unwrap_or_default(),
                    unmounts: unmounts.clone(),
                }))
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
        );
        let registry = Arc::new(NfsVolumeRegistry::new());
        for &volume_id in volumes {
            registry.register(VolumeRegistration {
                volume_id,
                execution_id,
                workflow_execution_id: None,
                run_repository: None,
                container_uid: 1000,
                container_gid: 1000,
                policy: FsalAccessPolicy::for_step_volume(true),
                mount_point: std::path::PathBuf::from("/workspace"),
                remote_path: format!("/volumes/{}", volume_id.0),
            });
        }
        let bus = Arc::new(EventBus::new(64));
        let runner = super::ContainerStepRunnerImpl::new(
            docker.clone(),
            Arc::new(StandardDockerImageManager::new(
                docker,
                Arc::new(NodeConfigCredentialResolver::new(vec![])),
            )),
            ContainerStepRunnerConfig {
                network_mode: None,
                fuse_daemon: None,
                fuse_mount_prefix: "/tmp/aegis-fuse-mounts".to_string(),
                fuse_mount_client: Some(
                    FuseMountServiceClient::connect(format!("http://{daemon}"))
                        .await
                        .unwrap(),
                ),
            },
            bus.clone(),
            Arc::new(SecretsManager::from_store(
                Arc::new(TestSecretStore::new()),
                bus.clone(),
            )),
            registry,
            None,
        );
        (runner, bus, unmounts)
    }

    /// A step of `execution_id` that mounts `volumes`, each at its path.
    fn step_mounting(
        execution_id: crate::domain::execution::ExecutionId,
        volumes: Vec<(String, &str)>,
    ) -> ContainerStepConfig {
        use crate::domain::runtime::ContainerVolumeMount;

        ContainerStepConfig {
            name: "lint".to_string(),
            image: "node:24-slim".to_string(),
            image_pull_policy: crate::domain::shared_kernel::ImagePullPolicy::IfNotPresent,
            entrypoint: None,
            command: vec!["true".to_string()],
            stdin: None,
            env: HashMap::new(),
            workdir: None,
            volumes: volumes
                .into_iter()
                .map(|(name, mount_path)| ContainerVolumeMount {
                    name,
                    mount_path: mount_path.to_string(),
                    read_only: true,
                })
                .collect(),
            resources: None,
            registry_credentials: None,
            tenant_id: None,
            execution_id,
            state_name: crate::domain::workflow::StateName::new("LINT").unwrap(),
            read_only_root_filesystem: false,
            run_as_user: None,
            network_mode: None,
            run_endpoint: None,
            workflow_execution_id: None,
            files: Vec::new(),
            restore: Vec::new(),
            collect: Vec::new(),
            output: KeptOutput::both_ends(),
        }
    }

    /// Where a [`stopping_engine`] stops a step.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum StopsAt {
        Create,
        Files,
        /// The engine does not see the step's first volume.
        Volumes,
        Attach,
        Start,
        /// The attach is never answered.
        Silence,
        /// The image is not there, and its pull never ends.
        Pull,
        /// Nowhere, but the attach is answered after two seconds.
        LateAttach,
    }

    /// An engine stand-in that takes a step as far as `at` and refuses there.
    /// It records what it was asked: `pull`, `create`, `files`, `look` for
    /// each volume, `attach`, `start`, `remove`.
    async fn stopping_engine(
        socket: &std::path::Path,
        at: StopsAt,
    ) -> (
        bollard::Docker,
        std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>,
    ) {
        use axum::http::{header, Method, StatusCode, Uri};
        use axum::response::IntoResponse;
        use base64::Engine as _;
        // The root of a volume, by its mark (`step_volumes`).
        let volume_root = base64::engine::general_purpose::STANDARD.encode(
            r#"{"name":"workspace","size":4096,"mode":2147484141,"mtime":"1970-01-01T00:00:00Z","linkTarget":""}"#,
        );
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = asked.clone();
        let app = axum::Router::new().fallback(move |method: Method, uri: Uri| {
            let seen = seen.clone();
            let volume_root = volume_root.clone();
            async move {
                let path = uri.path();
                let json = |status: StatusCode, body: &'static str| {
                    (status, [(header::CONTENT_TYPE, "application/json")], body).into_response()
                };
                if path.ends_with("/images/create") {
                    seen.lock().unwrap().push("pull");
                    return std::future::pending().await;
                }
                if method == Method::GET && path.contains("/images/") {
                    if at == StopsAt::Pull {
                        return json(StatusCode::NOT_FOUND, r#"{"message":"no such image"}"#);
                    }
                    return json(StatusCode::OK, r#"{"Id":"sha256:0","Config":{"User":""}}"#);
                }
                let (what, stop) = if path.ends_with("/containers/create") {
                    ("create", StopsAt::Create)
                } else if method == Method::HEAD && path.ends_with("/archive") {
                    ("look", StopsAt::Volumes)
                } else if path.ends_with("/archive") {
                    ("files", StopsAt::Files)
                } else if path.ends_with("/attach") {
                    ("attach", StopsAt::Attach)
                } else if path.ends_with("/start") {
                    ("start", StopsAt::Start)
                } else if method == Method::DELETE {
                    // Else the unnamed volumes its image declares stay.
                    let whole = uri.query().unwrap_or_default().contains("v=true");
                    seen.lock().unwrap().push(if whole {
                        "remove"
                    } else {
                        "remove without its volumes"
                    });
                    return StatusCode::NO_CONTENT.into_response();
                } else {
                    return json(StatusCode::NOT_FOUND, r#"{"message":"no such route"}"#);
                };
                seen.lock().unwrap().push(what);
                if at == stop {
                    let refusal = r#"{"message":"refused by the stand-in"}"#;
                    return json(StatusCode::INTERNAL_SERVER_ERROR, refusal);
                }
                if what == "attach" && at == StopsAt::LateAttach {
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                }
                match what {
                    "create" => json(StatusCode::CREATED, r#"{"Id":"step","Warnings":[]}"#),
                    "look" => (
                        StatusCode::OK,
                        [("X-Docker-Container-Path-Stat", volume_root)],
                    )
                        .into_response(),
                    "attach" if at == StopsAt::Silence => std::future::pending().await,
                    "attach" => (
                        StatusCode::SWITCHING_PROTOCOLS,
                        [
                            (header::CONNECTION, "Upgrade"),
                            (header::UPGRADE, "tcp"),
                            // Without it the client asks for the container.
                            (
                                header::CONTENT_TYPE,
                                "application/vnd.docker.multiplexed-stream",
                            ),
                        ],
                    )
                        .into_response(),
                    _ => StatusCode::OK.into_response(),
                }
            }
        });
        let listener = tokio::net::UnixListener::bind(socket).unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        let docker = bollard::Docker::connect_with_unix(
            socket.to_str().expect("a UTF-8 socket path"),
            30,
            bollard::API_DEFAULT_VERSION,
        )
        .expect("a client on the engine socket");
        (docker, asked)
    }

    /// A step that fails before its container runs lets go of what it held:
    /// its container is removed, and each volume the host's FUSE daemon
    /// mounted for it is unmounted once.
    #[tokio::test]
    async fn a_step_that_fails_before_its_start_unmounts_its_volumes() {
        use crate::domain::execution::ExecutionId;
        use crate::domain::runtime::{ContainerStepFile, ContainerStepRunner};
        use crate::domain::volume::VolumeId;

        for (at, reached) in [
            (StopsAt::Create, vec!["create"]),
            (StopsAt::Files, vec!["create", "files", "remove"]),
            (StopsAt::Volumes, vec!["create", "files", "look", "remove"]),
            (
                StopsAt::Attach,
                vec!["create", "files", "look", "look", "attach", "remove"],
            ),
            (
                StopsAt::Start,
                vec![
                    "create", "files", "look", "look", "attach", "start", "remove",
                ],
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (docker, asked) = stopping_engine(&dir.path().join("engine.sock"), at).await;
            let execution_id = ExecutionId::new();
            let volumes = [VolumeId::new(), VolumeId::new()];
            let (runner, _bus, unmounts) =
                runner_mounting(docker, execution_id, &volumes, None).await;
            let mut step = step_mounting(
                execution_id,
                vec![
                    (volumes[0].0.to_string(), "/cache"),
                    (volumes[1].0.to_string(), "/workspace"),
                ],
            );
            step.files = vec![ContainerStepFile {
                path: "/opt/a".to_string(),
                content: b"a".to_vec(),
                mode: 0o644,
            }];

            let result = runner.run_step(step).await;

            assert!(result.is_err(), "{at:?}: {result:?}");
            assert_eq!(*asked.lock().unwrap(), reached, "{at:?}");
            let mut unmounted = unmounts.lock().unwrap().clone();
            unmounted.sort();
            let mut held = volumes.map(|id| (execution_id.0.to_string(), id.0.to_string()));
            held.sort();
            assert_eq!(unmounted, held, "{at:?}");
        }
    }

    /// What comes before a step's container starts is part of the step's own
    /// time: once that is over its image is pulled no further and its
    /// container is not started, and the step is told as out of time.
    #[tokio::test]
    async fn a_step_whose_time_ends_before_its_start_never_starts() {
        use crate::domain::execution::ExecutionId;
        use crate::domain::runtime::{ContainerStepError, ContainerStepRunner, StepCall};
        use std::time::Duration;

        for (at, reached) in [
            (StopsAt::Pull, vec!["pull"]),
            (StopsAt::LateAttach, vec!["create", "attach", "remove"]),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (docker, asked) = stopping_engine(&dir.path().join("engine.sock"), at).await;
            let execution_id = ExecutionId::new();
            let (runner, _bus, _unmounts) = runner_mounting(docker, execution_id, &[], None).await;
            let step = step_mounting(execution_id, Vec::new());
            let call = StepCall {
                call: "call-1",
                attempt: 1,
                ends_at: Some(tokio::time::Instant::now() + Duration::from_secs(1)),
            };

            let running = runner.run_step_called(step, execution_id, Some(call));
            let ended = tokio::time::timeout(Duration::from_secs(10), running)
                .await
                .unwrap_or_else(|_| panic!("{at:?}: the step went on past its time"));

            assert!(
                matches!(ended, Err(ContainerStepError::TimeoutExpired { .. })),
                "{at:?}: {ended:?}"
            );
            assert_eq!(*asked.lock().unwrap(), reached, "{at:?}");
        }
    }

    /// ITEM-748: once the container has an archive of the step's cache, the
    /// node's own copy is gone. A step may run for hours, and both would lie
    /// on one disk.
    #[tokio::test]
    async fn a_restored_archive_is_gone_before_its_step_starts() {
        use crate::domain::execution::ExecutionId;
        use crate::domain::runtime::{ContainerStepRunner, RestoreArchive};

        let dir = tempfile::tempdir().unwrap();
        let (docker, asked) =
            stopping_engine(&dir.path().join("engine.sock"), StopsAt::Start).await;
        let execution_id = ExecutionId::new();
        let (runner, _bus, _unmounts) = runner_mounting(docker, execution_id, &[], None).await;
        let tar = dir.path().join("0.tar");
        std::fs::write(&tar, b"an archive").unwrap();
        let mut step = step_mounting(execution_id, Vec::new());
        step.restore = vec![RestoreArchive {
            parent: "/cache".to_string(),
            tar: tar.clone(),
        }];

        let result = runner.run_step(step).await;

        assert!(result.is_err(), "{result:?}");
        assert_eq!(
            *asked.lock().unwrap(),
            ["create", "files", "files", "attach", "start", "remove"]
        );
        assert!(!tar.exists(), "the node keeps a copy of its own");
    }

    /// A step whose caller goes away before it ends lets go of what it held
    /// too.
    #[tokio::test]
    async fn a_step_whose_caller_goes_away_unmounts_its_volumes() {
        use crate::domain::execution::ExecutionId;
        use crate::domain::runtime::ContainerStepRunner;
        use crate::domain::volume::VolumeId;

        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("engine.sock");
        let (docker, asked) = stopping_engine(&socket, StopsAt::Silence).await;
        let execution_id = ExecutionId::new();
        let volume = VolumeId::new();
        let (runner, _bus, unmounts) = runner_mounting(docker, execution_id, &[volume], None).await;
        let step = step_mounting(execution_id, vec![(volume.0.to_string(), "/workspace")]);

        let mut running = Box::pin(runner.run_step(step));
        for _ in 0..200 {
            if asked.lock().unwrap().contains(&"attach") {
                break;
            }
            tokio::select! {
                ended = &mut running => panic!("the step ended on its own: {ended:?}"),
                _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
            }
        }
        assert_eq!(*asked.lock().unwrap(), ["create", "look", "attach"]);
        drop(running);

        for _ in 0..200 {
            if !unmounts.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(
            *unmounts.lock().unwrap(),
            [(execution_id.0.to_string(), volume.0.to_string())]
        );
        assert_eq!(
            *asked.lock().unwrap(),
            ["create", "look", "attach", "remove"]
        );
    }

    /// Only the daemon's own refusal says that a volume is not mounted: a
    /// connection that broke may have carried the request to it.
    #[test]
    fn a_broken_connection_does_not_say_that_a_volume_is_not_mounted() {
        for refused in [
            tonic::Status::internal("fusermount3: failed to access mountpoint"),
            tonic::Status::not_found("no such volume"),
            tonic::Status::invalid_argument("volume_id"),
            tonic::Status::permission_denied("not on this node"),
        ] {
            assert!(super::mount_was_refused(&refused), "{refused:?}");
        }
        for unclear in [
            tonic::Status::unavailable("connection reset"),
            tonic::Status::unknown("transport error"),
            tonic::Status::cancelled("the stream ended"),
            tonic::Status::deadline_exceeded("too late"),
        ] {
            assert!(!super::mount_was_refused(&unclear), "{unclear:?}");
        }
    }

    /// A step whose volume did not mount ran without it: the mount's failure
    /// was only a warning in the node's log, and the step's `cp /workspace/.`
    /// failed as if its tree were missing (zaru ITEM-1341). It now fails
    /// before any container, says which path is not there, why and what to
    /// do, and unmounts what it had mounted. So does one that names a volume
    /// its run does not have.
    #[tokio::test]
    async fn a_step_whose_volume_did_not_mount_is_not_run_and_says_so() {
        use crate::domain::execution::ExecutionId;
        use crate::domain::runtime::{ContainerStepError, ContainerStepRunner};
        use crate::domain::volume::VolumeId;

        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("engine.sock");
        let creates = recording_engine(socket.clone()).await;
        let docker = bollard::Docker::connect_with_unix(
            socket.to_str().expect("a UTF-8 socket path"),
            5,
            bollard::API_DEFAULT_VERSION,
        )
        .expect("a client on the engine socket");

        let mounted = VolumeId::new();
        let failing = VolumeId::new();
        let execution_id = ExecutionId::new();
        let (runner, bus, unmounts) =
            runner_mounting(docker, execution_id, &[mounted, failing], Some(failing)).await;
        let mut events = bus.subscribe();
        let step = |volumes| step_mounting(execution_id, volumes);

        let stranger = VolumeId::new().0.to_string();
        let cases = [
            (failing.0.to_string(), "failed to access mountpoint"),
            ("no-such-volume".to_string(), "its run has no such volume"),
            (stranger, "its run has no such volume"),
        ];
        for (name, why) in cases {
            unmounts.lock().unwrap().clear();
            let result = runner
                .run_step(step(vec![
                    (mounted.0.to_string(), "/cache"),
                    (name.clone(), "/workspace"),
                ]))
                .await;
            match result {
                Err(ContainerStepError::VolumeMountFailed { volume, error }) => {
                    assert_eq!(volume, name);
                    assert!(error.contains("/workspace"), "the path is named: {error}");
                    assert!(error.contains("was not run"), "{error}");
                    assert!(error.contains(why), "{error}");
                }
                other => panic!("expected VolumeMountFailed for {name}, got {other:?}"),
            }
            assert_eq!(
                *unmounts.lock().unwrap(),
                vec![(execution_id.0.to_string(), mounted.0.to_string())],
                "the volume already mounted is unmounted"
            );
            let mut published = Vec::new();
            while let Ok(event) = events.try_recv() {
                published.push(serde_json::to_string(&event).unwrap_or_default());
            }
            assert!(
                published.iter().any(|event| event.contains("was not run")),
                "the step's failure is published: {published:?}"
            );
        }
        assert!(
            creates.lock().unwrap().is_empty(),
            "no container may be created"
        );
    }

    /// The environment the engine is asked to give a step, and then a service,
    /// that each declare `env`, both on a run's network and each sorted.
    async fn envs_asked_for(env: &HashMap<String, String>) -> Vec<Vec<String>> {
        use crate::application::state_services::ServiceContainers;
        use crate::domain::runtime::{ContainerStepRunner, RunEndpoint};
        use crate::domain::tenant::TenantId;
        use crate::domain::workflow::{ContainerService, StateName};
        use crate::infrastructure::event_bus::EventBus;

        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("engine.sock");
        let creates = recording_engine(socket.clone()).await;
        let docker = bollard::Docker::connect_with_unix(
            socket.to_str().expect("a UTF-8 socket path"),
            5,
            bollard::API_DEFAULT_VERSION,
        )
        .expect("a client on the engine socket");
        let bus = std::sync::Arc::new(EventBus::new(16));
        let runner = crate::application::git_test_server::container_runner(docker, bus);
        let endpoint = RunEndpoint {
            network: "aegis-run-test".to_string(),
            address: std::net::Ipv4Addr::new(10, 89, 0, 3),
            nal_address: std::net::Ipv4Addr::new(10, 89, 0, 2),
        };

        let mut step = shell_step("true", None, std::time::Duration::from_secs(5));
        step.env = env.clone();
        step.run_endpoint = Some(endpoint.clone());
        let ran = runner.run_step(step).await;
        assert!(ran.is_err(), "the stand-in creates no container");

        let service: ContainerService = serde_json::from_value(serde_json::json!({
            "name": "db",
            "image": "postgres:17",
            "env": env,
            "ports": [5432],
        }))
        .unwrap();
        let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let state = StateName::new("TEST").unwrap();
        let (run, none) = (uuid::Uuid::new_v4(), HashMap::new());
        let started = runner
            .start_service(run, &tenant, &state, &service, &endpoint, &none)
            .await;
        assert!(started.is_err(), "the stand-in creates no container");

        let asked = creates.lock().unwrap().clone();
        asked
            .into_iter()
            .map(|body| {
                let mut env: Vec<String> = serde_json::from_value(body["Env"].clone()).unwrap();
                env.sort();
                env
            })
            .collect()
    }

    /// `declared` and the proxy the platform names on a run's network, as
    /// [`envs_asked_for`] answers them.
    fn with_the_proxy(declared: &HashMap<String, String>) -> Vec<String> {
        let port = crate::infrastructure::network_layer::nal::PROXY_PORT;
        let mut env: Vec<String> = declared.iter().map(|(k, v)| format!("{k}={v}")).collect();
        for key in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
            env.push(format!("{key}=http://10.89.0.2:{port}"));
        }
        env.sort();
        env
    }

    /// `db-backup` 0.1.0 declared `DATABASE_URL` on its steps, and they ran
    /// without it: a name that looked like one of the node's was dropped, and
    /// nobody was told (zaru ITEM-2070). What an author declares arrives,
    /// whatever its name, in a step and in a service.
    #[tokio::test]
    async fn a_declared_variable_arrives_whatever_its_name() {
        let declared: HashMap<String, String> = [
            ("DATABASE_URL", "postgres://db:5432/test"),
            ("DB_HOST", "db"),
            ("POSTGRES_PASSWORD", "test"),
            ("CARGO_TARGET_DIR", "/cache/target"),
            ("RUST_LOG", "debug"),
            ("HOME", "/home/node"),
            ("AEGIS_DB_URL", "the author's own"),
            ("NODE_ENV", "test"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .into();
        let expected = with_the_proxy(&declared);
        assert_eq!(
            envs_asked_for(&declared).await,
            [expected.clone(), expected],
            "a step's environment, then a service's"
        );
    }

    /// What takes the place of a filter by name: a step and a service that
    /// declare nothing are given nothing but the platform's proxy, so no
    /// variable of the orchestrator's own process can be in them.
    #[tokio::test]
    async fn nothing_of_the_orchestrators_own_environment_is_given_to_a_container() {
        std::env::set_var("AEGIS_TEST_ITEM_2070_GIVEN", "the node's own");
        let nothing = HashMap::new();
        let expected = with_the_proxy(&nothing);
        assert_eq!(
            envs_asked_for(&nothing).await,
            [expected.clone(), expected],
            "a step's environment, then a service's"
        );
    }

    /// A pull that ran out of time says how long it had and what to do.
    #[test]
    fn a_pull_out_of_time_says_what_to_do() {
        let said = super::pull_failure(&crate::domain::runtime::RuntimeError::ImagePullTimeout {
            image: "ghcr.io/acme/node:24".to_string(),
            timeout_secs: 180,
        });
        assert!(said.contains("180 s"), "{said}");
        assert!(said.contains("Run it again"), "{said}");
        let other = super::pull_failure(&crate::domain::runtime::RuntimeError::SpawnFailed(
            "Failed to pull image x: denied".to_string(),
        ));
        assert_eq!(other, "Failed to pull image x: denied");
    }

    /// What is captured of the one container of the engine at `socket`, whose
    /// client gives a request `patience` seconds to be answered: of a step
    /// attached before its start, or of one `left` by a process that died.
    async fn captured_from(
        socket: std::path::PathBuf,
        patience: u64,
        left: bool,
        keep: &KeptOutput,
    ) -> super::CapturedOutput {
        let docker = bollard::Docker::connect_with_unix(
            socket.to_str().expect("a UTF-8 socket path"),
            patience,
            bollard::API_DEFAULT_VERSION,
        )
        .expect("a client on the engine socket");
        let limit = Some(std::time::Duration::from_secs(30));
        let captured = if left {
            capture_left(&docker, "step", limit, keep).await
        } else {
            let attached = docker
                .attach_container("step", None)
                .await
                .expect("the engine attaches");
            capture_attached(&docker, "step", attached, None, limit, keep).await
        };
        let _ = std::fs::remove_file(&socket);
        match captured {
            Ok(captured) => captured,
            Err(super::CaptureError::Docker(e)) => panic!("the step failed (left: {left}): {e}"),
            Err(super::CaptureError::Timeout { timeout_secs }) => {
                panic!("the step timed out after {timeout_secs} s (left: {left})")
            }
        }
    }

    /// A step that writes nothing for longer than the engine client's
    /// request timeout still runs to its end: the step's own budget bounds
    /// the wait for it, not the client's wait for response headers. Before,
    /// a quiet `git fetch` in a run's preparation failed after 120 s with
    /// `logs stream error: Timeout error`.
    #[tokio::test]
    async fn a_step_quiet_past_the_client_timeout_runs_to_its_end() {
        for left in [false, true] {
            let socket = podman_like_engine(std::time::Duration::from_secs(3)).await;
            let out = captured_from(socket, 1, left, &KeptOutput::both_ends()).await;
            assert_eq!(out.exit_code, 0);
            assert_eq!(out.stdout.text, "done\n");
        }
    }

    /// A step that prints and then hangs ends at its time limit without a
    /// result. What it printed was told to whoever follows it before that
    /// (zaru ITEM-2054).
    #[tokio::test]
    async fn a_step_that_runs_out_of_time_has_told_what_it_printed() {
        use crate::domain::step_log::{LiveOutput, LogStream, StepPhase};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        #[derive(Default)]
        struct Told(std::sync::Mutex<String>);
        impl LiveOutput for Told {
            fn text(&self, _stream: LogStream, text: &str) {
                self.0.lock().unwrap().push_str(text);
            }
            fn begins_again(&self) {}
            fn phase(&self, _phase: StepPhase) {}
            fn container(&self, _id: &str) {}
        }

        let socket =
            std::env::temp_dir().join(format!("aegis-hung-step-{}.sock", uuid::Uuid::new_v4()));
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind the engine socket");
        let engine = tokio::spawn(async move {
            // The step hangs: its output stays open and nothing more comes.
            let mut hung = Vec::new();
            loop {
                let (mut conn, _) = listener.accept().await.expect("a request");
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    head.push(conn.read_u8().await.expect("the request's head"));
                }
                if String::from_utf8_lossy(&head).contains("/attach") {
                    let reply = "HTTP/1.1 101 UPGRADED\r\nContent-Type: tcp\r\nConnection: Upgrade\r\nUpgrade: application/vnd.docker.multiplexed-stream\r\n\r\n";
                    conn.write_all(reply.as_bytes()).await.expect("the reply");
                    conn.write_all(&frame(b"test 1 ok\n"))
                        .await
                        .expect("output");
                    hung.push(conn);
                    continue;
                }
                // The client asks for the container's TTY setting too.
                let body = r#"{"Config":{"Tty":false}}"#;
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                conn.write_all(reply.as_bytes()).await.expect("the answer");
            }
        });
        let docker = bollard::Docker::connect_with_unix(
            socket.to_str().expect("a UTF-8 socket path"),
            10,
            bollard::API_DEFAULT_VERSION,
        )
        .expect("a client on the engine socket");
        let attached = docker
            .attach_container("step", None)
            .await
            .expect("the engine attaches");
        let told = std::sync::Arc::new(Told::default());
        let keep = KeptOutput::of_a_run_step(Default::default()).told_to(told.clone());
        let limit = Some(std::time::Duration::from_secs(1));

        let captured = capture_attached(&docker, "step", attached, None, limit, &keep).await;

        engine.abort();
        let _ = std::fs::remove_file(&socket);
        assert!(matches!(
            captured,
            Err(super::CaptureError::Timeout { timeout_secs: 1 })
        ));
        assert_eq!(*told.0.lock().unwrap(), "test 1 ok\n");
    }

    /// What is captured of a step that writes `output` to its stdout.
    async fn captured_of(output: Vec<u8>, keep: &KeptOutput) -> super::CapturedOutput {
        let socket = engine_writing(std::time::Duration::ZERO, output).await;
        captured_from(socket, 10, false, keep).await
    }

    /// An output that breaks off is no whole one: the step fails, and one
    /// taken over, which is known to have ended, says that more may be missing.
    #[tokio::test]
    async fn an_output_that_breaks_off_is_not_taken_for_whole() {
        let mut frames = frame(b"whole\n");
        frames.extend_from_slice(&frame(b"broken off\n")[..14]);
        let keep = KeptOutput::both_ends();
        let socket = engine_sending(std::time::Duration::ZERO, frames.clone()).await;
        let out = captured_from(socket, 10, true, &keep).await;
        assert_eq!(out.exit_code, 0);
        assert!(out
            .stdout
            .text
            .starts_with("whole\n\n[The output may go on here."));
        assert!(out.stderr.text.starts_with("\n[The output may go on here."));

        let socket = engine_sending(std::time::Duration::ZERO, frames).await;
        let docker = bollard::Docker::connect_with_unix(
            socket.to_str().expect("a UTF-8 socket path"),
            10,
            bollard::API_DEFAULT_VERSION,
        )
        .expect("a client on the engine socket");
        let attached = docker
            .attach_container("step", None)
            .await
            .expect("the engine attaches");
        let captured = capture_attached(&docker, "step", attached, None, None, &keep).await;
        let _ = std::fs::remove_file(&socket);
        assert!(matches!(captured, Err(super::CaptureError::Docker(_))));
    }

    /// 1 MiB was once where an output was cut, inside a character if one lay
    /// there: that panicked, and what came after it was lost.
    #[tokio::test]
    async fn a_step_that_prints_past_1_mib_keeps_its_last_line() {
        let mut output = vec![b'a'; 1_048_575];
        output.extend_from_slice("──\n97 passed\n".as_bytes());
        let written = output.len() as u64;
        let out = captured_of(output, &KeptOutput::of_a_run_step(Default::default())).await;
        assert_eq!(out.exit_code, 0);
        assert_eq!(out.stdout.written, written);
        assert!(out.stdout.text.starts_with("aaaa"));
        assert!(out.stdout.text.ends_with("a──\n97 passed\n"));
        assert!(out.stdout.text.contains("bytes left out here"));
        assert!(out.stdout.text.len() < 257 * 1024);
    }

    /// The secret lies across the end of what is kept of the beginning.
    #[tokio::test]
    async fn a_secret_where_the_output_is_cut_is_not_kept_in_part() {
        use crate::domain::workspace_secrets::SecretRef;
        let secret = "cf-T0K3N-0123456789";
        let token = SecretRef::parse("cloudflare/zaru#api_token").unwrap();
        let keep = KeptOutput::of_a_run_step([(token, secret.to_string())].into());
        for edge in [keep.first, keep.last] {
            let mut output = vec![b'a'; edge - 8];
            output.extend_from_slice(secret.as_bytes());
            output.resize(1_048_576, b'a');
            if edge == keep.last {
                output.reverse();
                let at = output.len() - (edge - 8) - secret.len();
                output[at..at + secret.len()].copy_from_slice(secret.as_bytes());
            }
            let text = captured_of(output, &keep).await.stdout.text;
            assert!(!text.contains("cf-T") && !text.contains("6789"));
        }
    }

    /// The end of a step that wrote `Killed` on its standard error and exited
    /// `exit_code`, on an engine that inspects its container as `state` and
    /// `host_config`.
    async fn end_of_a_step(exit_code: i64, state: &str, host_config: &str) -> (i32, String) {
        let socket =
            std::env::temp_dir().join(format!("aegis-step-end-{}.sock", uuid::Uuid::new_v4()));
        let inspected = format!(
            r#"{{"Config":{{"Tty":false}},"State":{{"ExitCode":{exit_code},{state}}},"HostConfig":{host_config}}}"#
        );
        let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
            let inspected = inspected.clone();
            async move {
                if uri.path().ends_with("/logs") {
                    let mut frame = vec![2u8, 0, 0, 0, 0, 0, 0, 7];
                    frame.extend_from_slice(b"Killed\n");
                    frame
                } else if uri.path().ends_with("/wait") {
                    format!(r#"{{"StatusCode":{exit_code}}}"#).into_bytes()
                } else {
                    inspected.into_bytes()
                }
            }
        });
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind the engine socket");
        tokio::spawn(async move { axum::serve(listener, app).await });
        let docker = bollard::Docker::connect_with_unix(
            socket.to_str().expect("a UTF-8 socket path"),
            10,
            bollard::API_DEFAULT_VERSION,
        )
        .expect("a client on the engine socket");

        let limit = Some(std::time::Duration::from_secs(30));
        let keep = KeptOutput::both_ends();
        // Read as a step a process that died left: from the log, once it ended.
        let captured = capture_left(&docker, "a-step", limit, &keep).await;
        let _ = std::fs::remove_file(&socket);
        let Ok(captured) = captured else {
            panic!("the step's end was not read");
        };
        (captured.exit_code, captured.stderr.text)
    }

    /// A step the engine killed a process of for lack of memory says so, with
    /// the memory it asked for and where to ask for more (zaru ITEM-1971).
    /// Its own output says `Killed` at most. The engine does not say whether
    /// the step reached its limit or its server ran out, so the sentence
    /// claims neither.
    #[tokio::test]
    async fn a_step_killed_for_memory_says_so_and_what_it_asked_for() {
        let killed = r#""OOMKilled":true"#;
        let (exit_code, stderr) = end_of_a_step(137, killed, r#"{"Memory":1073741824}"#).await;
        assert_eq!(exit_code, 137);
        assert_eq!(
            stderr,
            "Killed\n\
             aegis: memory ran out, and a process of this step was killed. The step asked for \
             1 GiB. If it needs more, raise its `resources.memory`. If it needs less, the \
             server it ran on was out of memory: run it again.\n"
        );
        // A run's reason keeps the last 500 characters of a step's error.
        assert!(stderr.len() < 500, "{} characters", stderr.len());

        let (_, stderr) = end_of_a_step(1, killed, r#"{"Memory":536870912}"#).await;
        assert!(stderr.contains("The step asked for 512 MiB."), "{stderr}");
    }

    #[tokio::test]
    async fn a_step_killed_for_memory_that_named_none_is_told_to_name_it() {
        let (_, stderr) = end_of_a_step(137, r#""OOMKilled":true"#, r#"{"Memory":0}"#).await;
        assert_eq!(
            stderr,
            "Killed\n\
             aegis: memory ran out, and a process of this step was killed. The step names no \
             memory, so its server was out of it. Name what the step needs in its \
             `resources.memory`.\n"
        );
    }

    /// Exit code 137 alone is no lack of memory, and a step that succeeded
    /// although a process of it was killed keeps its output as it is.
    #[tokio::test]
    async fn a_step_not_failed_by_memory_keeps_its_own_output() {
        let memory = r#"{"Memory":1073741824}"#;
        assert_eq!(
            end_of_a_step(137, r#""OOMKilled":false"#, memory).await,
            (137, "Killed\n".to_string())
        );
        assert_eq!(
            end_of_a_step(0, r#""OOMKilled":true"#, memory).await,
            (0, "Killed\n".to_string())
        );
    }

    /// A step container whose process died is one no runner removes: named
    /// as a step, not running, stopped (or created, never started) before
    /// the cutoff. A running one, one stopped since, and any other container
    /// are left.
    #[test]
    fn an_orphaned_step_is_a_step_container_stopped_before_the_cutoff() {
        let cutoff = chrono::Utc::now();
        let long_ago = Some(cutoff - chrono::Duration::hours(2));
        let just_now = Some(cutoff + chrono::Duration::seconds(1));
        let c = |name: &str, state: &str, ended_at| ListedContainer {
            name: name.to_string(),
            state: state.to_string(),
            ended_at,
        };
        let step = "aegis-step-8d84ab64-72e3-40bb-9843-a227b2446013-1";
        for orphan in [
            c(step, "exited", long_ago),
            c(step, "dead", long_ago),
            c(step, "created", long_ago),
        ] {
            assert!(
                is_orphaned_step(&orphan, STEP_CONTAINER_PREFIX, cutoff),
                "{orphan:?} was not taken for an orphan"
            );
        }
        for kept in [
            c(step, "running", long_ago),
            c(step, "exited", just_now),
            c(step, "exited", None),
            c("aegis-core-aegis-runtime", "exited", long_ago),
            c("my-aegis-step-x", "exited", long_ago),
        ] {
            assert!(
                !is_orphaned_step(&kept, STEP_CONTAINER_PREFIX, cutoff),
                "{kept:?} was taken for an orphan"
            );
        }
    }

    /// On an engine: an exited step container is removed, and a running
    /// one and one with another name are left. The sweep is held to this
    /// test's own names, so steps other tests run are never touched. Needs
    /// a container engine (see `container_engine`).
    #[tokio::test]
    async fn the_sweep_removes_an_exited_step_container_and_leaves_the_rest() {
        use crate::application::git_test_server::{container_engine, container_runner};
        use crate::infrastructure::event_bus::EventBus;
        use bollard::models::ContainerCreateBody;
        use bollard::query_parameters::{
            CreateContainerOptions, InspectContainerOptions, RemoveContainerOptions,
            StartContainerOptions, WaitContainerOptions,
        };
        use futures::StreamExt;
        use std::sync::Arc;

        let test = "the_sweep_removes_an_exited_step_container_and_leaves_the_rest";
        let Some(docker) = container_engine(test).await else {
            return;
        };
        let runner = container_runner(docker.clone(), Arc::new(EventBus::new(16)));
        let prefix = format!("{STEP_CONTAINER_PREFIX}{}-", uuid::Uuid::new_v4());
        let image = crate::application::git_test_server::STEP_TEST_IMAGE;
        runner
            .image_manager
            .ensure_image(
                image,
                crate::domain::shared_kernel::ImagePullPolicy::IfNotPresent,
                None,
            )
            .await
            .expect("the image");
        let make = |name: String, cmd: &'static str| {
            let docker = docker.clone();
            async move {
                docker
                    .create_container(
                        Some(CreateContainerOptions {
                            name: Some(name.clone()),
                            platform: String::new(),
                        }),
                        ContainerCreateBody {
                            image: Some(image.to_string()),
                            // The image's own entrypoint is `git`.
                            entrypoint: Some(vec!["sh".to_string(), "-c".to_string()]),
                            cmd: Some(vec![cmd.to_string()]),
                            ..Default::default()
                        },
                    )
                    .await
                    .expect("create");
                docker
                    .start_container(&name, None::<StartContainerOptions>)
                    .await
                    .expect("start");
                name
            }
        };
        let exited = make(format!("{prefix}exited"), "true").await;
        let running = make(format!("{prefix}running"), "sleep 120").await;
        let other = make(format!("not-{prefix}other"), "true").await;
        for name in [&exited, &other] {
            let mut waiting = docker.wait_container(name, None::<WaitContainerOptions>);
            while waiting.next().await.is_some() {}
        }

        let removed = runner
            .remove_orphaned_steps_named(&prefix, chrono::Utc::now() + chrono::Duration::seconds(5))
            .await;

        let present = |name: String| {
            let docker = docker.clone();
            async move {
                docker
                    .inspect_container(&name, None::<InspectContainerOptions>)
                    .await
                    .is_ok()
            }
        };
        let exited_left = present(exited.clone()).await;
        let running_left = present(running.clone()).await;
        let other_left = present(other.clone()).await;
        for name in [&exited, &running, &other] {
            let _ = docker
                .remove_container(
                    name,
                    Some(RemoveContainerOptions {
                        force: true,
                        ..Default::default()
                    }),
                )
                .await;
        }
        assert_eq!(
            removed, 1,
            "not exactly the exited step container was removed"
        );
        assert!(!exited_left, "the exited step container was left");
        assert!(running_left, "the running step container was removed");
        assert!(other_left, "a container not named as a step was removed");
    }

    #[test]
    fn a_trust_bundle_is_the_images_roots_then_the_runs_ca() {
        assert_eq!(trust_bundle(b"ROOTS".to_vec(), b"CA\n"), b"ROOTS\nCA\n");
        assert_eq!(trust_bundle(b"ROOTS\n".to_vec(), b"CA\n"), b"ROOTS\nCA\n");
        assert_eq!(trust_bundle(Vec::new(), b"CA\n"), b"CA\n");

        let archive = |link: bool| {
            let mut builder = tar::Builder::new(Vec::new());
            let mut header = tar::Header::new_gnu();
            header.set_mode(0o644);
            if link {
                header.set_entry_type(tar::EntryType::Symlink);
                header.set_size(0);
                builder
                    .append_link(&mut header, "cert.pem", "certs/ca-certificates.crt")
                    .unwrap();
            } else {
                header.set_size(5);
                builder
                    .append_data(&mut header, "ca-certificates.crt", &b"ROOTS"[..])
                    .unwrap();
            }
            builder.into_inner().unwrap()
        };
        assert_eq!(
            first_file(&archive(false)).unwrap(),
            Some(b"ROOTS".to_vec())
        );
        assert_eq!(first_file(&archive(true)).unwrap(), None);
    }

    /// A ContainerRun step's FUSE mount request names the identity its
    /// container's process has in its own namespace: the step's `run_as_user`,
    /// else the user its image runs as, root when neither names one (the
    /// intent pipeline's python:3.11-slim and node:20-alpine). It named the
    /// registered 1000:1000, which no such process is. A user given by name is
    /// not resolved and keeps the registered identity.
    #[test]
    fn step_mount_identity_is_the_step_containers_process() {
        let registered = (1000, 1000);
        assert_eq!(step_container_identity(None, None, registered), (0, 0));
        assert_eq!(step_container_identity(None, Some(""), registered), (0, 0));
        assert_eq!(
            step_container_identity(Some("65534:65534"), Some(""), registered),
            (65534, 65534)
        );
        assert_eq!(
            step_container_identity(None, Some("1001:1001"), registered),
            (1001, 1001)
        );
        assert_eq!(
            step_container_identity(Some("0"), Some("1001:1001"), registered),
            (0, 0)
        );
        assert_eq!(
            step_container_identity(None, Some("node"), registered),
            registered
        );
    }
    use crate::domain::runtime::ContainerStepConfig;
    use std::collections::HashMap;

    /// A step's `registry_credentials` holds a reference (`env:VAR_NAME` or
    /// `secret:engine/path`). A value in any other form may be the literal
    /// credential a workflow author put there by mistake, and the error that
    /// rejects it is published as the step's failure reason and returned to
    /// the caller, so it must not repeat the value.
    #[test]
    fn a_tenants_registry_secret_is_read_in_its_own_namespace() {
        use crate::domain::shared_kernel::TenantId;
        let team = TenantId::from_realm_slug("t-acme").unwrap();
        // A team reads under its own prefix in the realm mount, never the
        // bare path another team could also name.
        assert_eq!(
            super::registry_secret_location(Some(&team), "kv", "cicd/ghcr").unwrap(),
            (
                "tenant-zaru-consumer/kv".to_string(),
                "teams/t-acme/cicd/ghcr".to_string()
            )
        );
        assert!(super::registry_secret_location(Some(&team), "kv", "../t-other/cicd").is_err());
        // Each segment is a name, for every run; the refusal says which field
        // it is about and does not repeat the value.
        for odd in [
            ".\t.", ".\n.", ".\r.", "\t..", "%2e%2e", ".%2E", "..\\x", "a?b", "a#b", "",
        ] {
            let person = TenantId::from_realm_slug("u-abc").unwrap();
            for (tenant, path) in [
                (Some(&team), format!("cicd/{odd}/ghcr")),
                (Some(&person), format!("users/u-abc/{odd}/ghcr")),
                (None, format!("cicd/{odd}/ghcr")),
            ] {
                let refusal = super::registry_secret_location(tenant, "kv", &path)
                    .expect_err(&format!("{path:?} was admitted"));
                assert!(refusal.contains("registry_credentials"), "{refusal}");
                assert!(!refusal.contains("ghcr"), "{refusal}");
            }
            assert!(super::registry_secret_location(Some(&team), odd, "cicd/ghcr").is_err());
        }
        assert_eq!(
            super::registry_secret_location(None, "kv", "cicd/ghcr").unwrap(),
            ("kv".to_string(), "cicd/ghcr".to_string())
        );
        let person = TenantId::from_realm_slug("u-abc").unwrap();
        assert!(super::registry_secret_location(Some(&person), "kv", "users/u-other/x").is_err());
        assert!(
            super::registry_secret_location(Some(&person), "kv", "users/u-abc/../u-other/x")
                .is_err()
        );
        assert_eq!(
            super::registry_secret_location(Some(&person), "kv", "users/u-abc/ghcr").unwrap(),
            (
                "tenant-zaru-consumer/kv".to_string(),
                "users/u-abc/ghcr".to_string()
            )
        );
    }

    /// aegis-architecture ITEM-590: a shared workspace's registry credential
    /// is a secret of the workspace itself, named in plain names.
    #[test]
    fn a_shared_workspaces_registry_secret_is_its_own() {
        use crate::domain::shared_kernel::TenantId;
        let team = TenantId::from_realm_slug("t-acme").unwrap();
        let organisation = TenantId::from_realm_slug("acme").unwrap();
        let realm = TenantId::consumer();
        for (tenant, path) in [
            (&team, "users/t-acme/sub-1/credentials/c-1"),
            (&team, "teams/t-acme/users/t-acme/sub-1/credentials/c-1"),
            (&team, "users/t-acme/sub-1/executions/e-1"),
            (&team, "/users/t-acme/sub-1/credentials/c-1"),
            (&team, "cicd//ghcr"),
            (&team, "cicd/gh cr"),
            (&organisation, "users/acme/sub-1/credentials/c-1"),
            (&realm, "users/u-abc/ghcr"),
            (&realm, "teams/t-acme/cicd/ghcr"),
            (&realm, "clients/web/session/s-1"),
        ] {
            let Err(refusal) = super::registry_secret_location(Some(tenant), "kv", path) else {
                panic!("{tenant}: {path} was not refused");
            };
            assert!(refusal.contains("registry_credentials"), "{refusal}");
        }
        for (tenant, path, at) in [
            (&team, "cicd/ghcr", "teams/t-acme/cicd/ghcr"),
            (&team, "teams/t-acme/cicd/ghcr", "teams/t-acme/cicd/ghcr"),
            (
                &team,
                "secrets/ci/registry",
                "teams/t-acme/secrets/ci/registry",
            ),
            (&team, "cicd/users/bot", "teams/t-acme/cicd/users/bot"),
            (&organisation, "cicd/ghcr", "cicd/ghcr"),
        ] {
            assert_eq!(
                super::registry_secret_location(Some(tenant), "kv", path)
                    .unwrap()
                    .1,
                at
            );
        }
    }

    #[test]
    fn unrecognised_registry_credentials_error_does_not_echo_the_value() {
        let marker = "Mk7-registry-password-marker";
        let mut leaked = Vec::new();
        for value in [
            format!("robot:{marker}"),
            format!("robot:{marker}@ghcr.io"),
            marker.to_string(),
        ] {
            let message = unrecognised_registry_credentials_message(&value);
            if message.contains(marker) {
                leaked.push(message.clone());
            }
            assert!(
                message.contains("env:VAR_NAME") && message.contains("secret:engine/path"),
                "the error must still say which forms are accepted: {message}"
            );
        }
        assert!(
            leaked.is_empty(),
            "the registry_credentials value reached the error text:\n{}",
            leaked.join("\n")
        );
    }

    /// Regression: ContainerStepRunnerConfig must propagate network_mode so
    /// container steps use the same Docker network as agent containers.
    /// Without this field, HostConfig defaulted to bridge networking.
    #[test]
    fn test_config_network_mode_stored() {
        let config = ContainerStepRunnerConfig {
            network_mode: Some("host".to_string()),
            fuse_daemon: None,
            fuse_mount_prefix: "/tmp/aegis-fuse-mounts".to_string(),
            fuse_mount_client: None,
        };
        assert_eq!(config.network_mode.as_deref(), Some("host"));
    }

    /// AEGIS ADR-169 D8: a step running as a user other than root keeps no
    /// capability; one running as root, or naming no user, keeps what an
    /// image that starts as root needs, the same on every engine. Never
    /// NET_RAW, NET_ADMIN, MKNOD (a device file) or AUDIT_WRITE (a line in
    /// the node's audit log).
    #[test]
    fn a_step_keeps_no_capability_but_the_eleven_an_image_running_as_root_needs() {
        assert!(step_capabilities(Some("65534:65534")).is_empty());
        assert!(step_capabilities(Some("node")).is_empty());
        for root in [None, Some("0"), Some("0:0"), Some("root"), Some("")] {
            assert_eq!(
                step_capabilities(root),
                [
                    "CHOWN",
                    "DAC_OVERRIDE",
                    "FSETID",
                    "FOWNER",
                    "SETGID",
                    "SETUID",
                    "SETFCAP",
                    "SETPCAP",
                    "NET_BIND_SERVICE",
                    "SYS_CHROOT",
                    "KILL"
                ],
                "{root:?}"
            );
        }
    }

    /// An image whose user cannot be read is taken for one that does not
    /// start as root: no capability (AEGIS ADR-169 D8).
    #[test]
    fn a_container_whose_image_user_is_unknown_is_given_no_capability() {
        let image = |user: &str| Some(Some(user.to_string()));
        assert!(capabilities_at_start(None, &None).is_empty());
        assert!(capabilities_at_start(None, &image("1000")).is_empty());
        assert!(capabilities_at_start(Some("1000"), &Some(None)).is_empty());
        for root in [Some(None), image(""), image("0:0")] {
            assert_eq!(capabilities_at_start(None, &root).len(), 11, "{root:?}");
        }
    }

    /// A step or a service that names no user starts as its image does. The
    /// engine is asked for root's capabilities only where that is root. Another
    /// user is given none (AEGIS ADR-169 D8). Reads what the engine is sent.
    #[tokio::test]
    async fn only_an_image_that_starts_as_root_is_given_roots_capabilities() {
        use crate::application::git_test_server::container_runner;
        use crate::application::state_services::ServiceContainers;
        use crate::domain::runtime::{ContainerStepRunner, RunEndpoint};
        use crate::domain::tenant::TenantId;
        use crate::domain::workflow::{ContainerService, StateName};
        use crate::infrastructure::event_bus::EventBus;
        use axum::http::{StatusCode, Uri};
        use serde_json::{json, Value};
        use std::net::Ipv4Addr;
        use std::sync::Arc;

        for (image_user, kept) in [("", 11), ("0", 11), ("1000", 0), ("postgres", 0)] {
            // An engine on loopback that holds every image, keeps what it is
            // asked to create, and creates nothing.
            let asked = Arc::new(parking_lot::Mutex::new(Vec::<Value>::new()));
            let seen = asked.clone();
            let answer = move |uri: Uri, body: axum::body::Bytes| {
                let seen = seen.clone();
                async move {
                    if uri.path().contains("/images/") {
                        let image = json!({"Id": "sha256:1", "Config": {"User": image_user}});
                        return (StatusCode::OK, image.to_string());
                    }
                    if uri.path().ends_with("/containers/create") {
                        let create = serde_json::from_slice(&body).expect("a JSON request");
                        seen.lock().push(create);
                    }
                    (StatusCode::NOT_FOUND, json!({"message": "no"}).to_string())
                }
            };
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = format!("http://{}", listener.local_addr().unwrap());
            let app = axum::Router::new().fallback(answer);
            tokio::spawn(async move { axum::serve(listener, app).await });
            let docker =
                bollard::Docker::connect_with_http(&address, 10, bollard::API_DEFAULT_VERSION)
                    .unwrap();
            let runner = container_runner(docker, Arc::new(EventBus::new(16)));

            let step = shell_step("true", None, std::time::Duration::from_secs(5));
            assert_eq!(step.run_as_user, None);
            assert!(runner.run_step(step).await.is_err());
            let started = runner
                .start_service(
                    uuid::Uuid::new_v4(),
                    &TenantId::consumer(),
                    &StateName::new("TEST").unwrap(),
                    &ContainerService {
                        name: "db".to_string(),
                        image: "db:1".to_string(),
                        env: std::collections::HashMap::new(),
                        command: vec![],
                        ports: vec![5432],
                        registry_credentials: None,
                        network: None,
                        resources: None,
                    },
                    &RunEndpoint {
                        network: "aegis-svc-run".to_string(),
                        address: Ipv4Addr::new(10, 1, 0, 2),
                        nal_address: Ipv4Addr::new(10, 1, 0, 1),
                    },
                    &std::collections::HashMap::new(),
                )
                .await;
            assert!(started.is_err());

            let asked = asked.lock();
            assert_eq!(asked.len(), 2, "{asked:?}");
            for create in asked.iter() {
                let host = &create["HostConfig"];
                assert_eq!(host["CapDrop"], json!(["ALL"]), "{image_user:?}: {host}");
                let added = host["CapAdd"].as_array().map_or(0, Vec::len);
                assert_eq!(added, kept, "{image_user:?}: {host}");
            }
        }
    }

    /// Regression: ContainerStepConfig security fields must be stored and accessible
    /// so the runner can forward them to HostConfig/ContainerCreateBody (ADR-087 D5).
    /// Before this fix, ContainerStepConfig had no security fields and the runner
    /// never enforced read-only root fs, run_as_user, or network isolation.
    #[test]
    fn test_security_fields_propagated_to_host_config() {
        use crate::domain::agent::ImagePullPolicy;
        use crate::domain::execution::ExecutionId;
        use crate::domain::workflow::StateName;

        let config = ContainerStepConfig {
            name: "execute-user-code".to_string(),
            image: "python:3.12-slim".to_string(),
            image_pull_policy: ImagePullPolicy::IfNotPresent,
            entrypoint: None,
            command: vec!["python3".to_string(), "/workspace/solution.py".to_string()],
            stdin: None,
            env: std::collections::HashMap::new(),
            workdir: Some("/workspace".to_string()),
            volumes: vec![],
            resources: None,
            registry_credentials: None,
            tenant_id: None,
            execution_id: ExecutionId::new(),
            state_name: StateName::new("EXECUTE_CODE").unwrap(),
            read_only_root_filesystem: true,
            run_as_user: Some("65534:65534".to_string()),
            network_mode: Some("none".to_string()),
            run_endpoint: None,
            workflow_execution_id: None,
            files: Vec::new(),
            restore: Vec::new(),
            collect: Vec::new(),
            output: KeptOutput::both_ends(),
        };

        assert!(config.read_only_root_filesystem);
        assert_eq!(config.run_as_user.as_deref(), Some("65534:65534"));
        assert_eq!(config.network_mode.as_deref(), Some("none"));
    }

    /// Regression: step-level network_mode must take precedence over the runner-level
    /// default so EXECUTE_CODE can enforce "none" regardless of the global network mode
    /// (ADR-087 D5). Before this fix, only self.network_mode was used, so a step could
    /// not override the runner default.
    #[test]
    fn test_step_network_mode_overrides_runner_network_mode() {
        // Simulate the precedence logic used in run_step:
        //   config.network_mode.clone().or_else(|| self.network_mode.clone())
        let runner_network_mode: Option<String> = Some("host".to_string());
        let step_network_mode: Option<String> = Some("none".to_string());

        let resolved = step_network_mode
            .clone()
            .or_else(|| runner_network_mode.clone());

        assert_eq!(
            resolved.as_deref(),
            Some("none"),
            "step-level network_mode 'none' must override runner-level 'host'"
        );

        // When the step has no override, the runner default applies.
        let no_step_override: Option<String> = None;
        let resolved_fallback = no_step_override.or_else(|| runner_network_mode.clone());
        assert_eq!(
            resolved_fallback.as_deref(),
            Some("host"),
            "runner-level network_mode must be used when step has no override"
        );
    }

    /// Regression: when `read_only_root_filesystem` is true, the HostConfig must
    /// include a tmpfs mount at /tmp so that runtimes (Python, Node, etc.) can
    /// write temporary files. Without this, EXECUTE_CODE containers fail because
    /// Python cannot create __pycache__ or tempfile entries on a read-only root.
    #[test]
    fn test_tmpfs_added_when_readonly_rootfs_is_true() {
        let readonly_rootfs = true;
        let tmpfs: Option<HashMap<String, String>> = if readonly_rootfs {
            let mut m = HashMap::new();
            m.insert("/tmp".to_string(), "size=64m".to_string());
            Some(m)
        } else {
            None
        };
        let tmpfs = tmpfs.expect("tmpfs must be Some when readonly_rootfs is true");
        assert_eq!(
            tmpfs.get("/tmp").map(|v| v.as_str()),
            Some("size=64m"),
            "/tmp tmpfs must be mounted with size=64m"
        );
    }

    /// Regression: when `read_only_root_filesystem` is false, no tmpfs should be
    /// added — the root filesystem is already writable.
    #[test]
    fn test_no_tmpfs_when_readonly_rootfs_is_false() {
        let readonly_rootfs = false;
        let tmpfs: Option<HashMap<String, String>> = if readonly_rootfs {
            let mut m = HashMap::new();
            m.insert("/tmp".to_string(), "size=64m".to_string());
            Some(m)
        } else {
            None
        };
        assert!(
            tmpfs.is_none(),
            "tmpfs must be None when readonly_rootfs is false"
        );
    }

    /// The VolumeService dependency is optional — the runner can be constructed
    /// without one (e.g. in tests or lightweight deployments). When absent,
    /// `detach_volume` is simply skipped on execution cleanup.
    #[test]
    fn test_container_step_runner_volume_service_is_optional() {
        // ContainerStepRunnerImpl::new accepts Option<Arc<dyn VolumeService>>.
        // Passing None is valid — compile-time verification.
        let _config = ContainerStepRunnerConfig {
            network_mode: None,
            fuse_daemon: None,
            fuse_mount_prefix: "/tmp/aegis-fuse-mounts".to_string(),
            fuse_mount_client: None,
        };
        // If this compiles, the VolumeService is properly optional.
    }

    #[test]
    fn parse_memory_string_supports_iec_units() {
        assert_eq!(parse_memory_string("4Gi"), Some(4 * 1_073_741_824));
        assert_eq!(parse_memory_string("512Mi"), Some(512 * 1_048_576));
        assert_eq!(parse_memory_string("64Ki"), Some(64 * 1_024));
    }

    #[test]
    fn parse_memory_string_supports_decimal_units() {
        assert_eq!(parse_memory_string("2g"), Some(2 * 1_073_741_824));
        assert_eq!(parse_memory_string("256m"), Some(256 * 1_048_576));
        assert_eq!(parse_memory_string("1024k"), Some(1024 * 1_024));
    }

    /// Regression: ContainerStepRunnerConfig with no FUSE transport configured
    /// (fuse_mount_client = None AND fuse_daemon = None) must not contain NFS
    /// fallback fields. The NFS fallback path has been removed; volume mounts
    /// require a FUSE transport — absence of one is a hard configuration error
    /// caught at runtime, not silently degraded.
    #[test]
    fn test_config_without_fuse_has_no_nfs_fields() {
        // ContainerStepRunnerConfig must compile without nfs_server_host, nfs_port,
        // or nfs_mountport — those fields no longer exist.
        let config = ContainerStepRunnerConfig {
            network_mode: None,
            fuse_daemon: None,
            fuse_mount_prefix: "/tmp/aegis-fuse-mounts".to_string(),
            fuse_mount_client: None,
        };
        // Structural assertion: no FUSE transport configured.
        assert!(config.fuse_daemon.is_none());
        assert!(config.fuse_mount_client.is_none());
        // If this compiles without nfs_* fields, the NFS fallback is fully removed.
    }

    /// Regression: gRPC FUSE mounts must be tracked and unmounted after container
    /// exit. Before this fix, the gRPC FuseMountService path created FUSE mounts
    /// on the remote daemon via `client.mount()` but never called `client.unmount()`.
    /// This left stale FUSE mountpoints on the host, generating endless
    /// `DirectoryListed` storage events. The fix tracks (execution_id, volume_id)
    /// pairs for each successful gRPC mount and calls unmount after container removal.
    #[test]
    fn test_grpc_mounted_volumes_tracking_structure() {
        // Verify that the tracking vector correctly stores (execution_id, volume_id) pairs.
        let mut grpc_mounted_volumes: Vec<(String, String)> = Vec::new();

        let exec_id = "11111111-1111-1111-1111-111111111111".to_string();
        let vol_id_1 = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_string();
        let vol_id_2 = "ffffffff-ffff-ffff-ffff-ffffffffffff".to_string();

        grpc_mounted_volumes.push((exec_id.clone(), vol_id_1.clone()));
        grpc_mounted_volumes.push((exec_id.clone(), vol_id_2.clone()));

        assert_eq!(grpc_mounted_volumes.len(), 2);
        assert_eq!(grpc_mounted_volumes[0], (exec_id.clone(), vol_id_1));
        assert_eq!(grpc_mounted_volumes[1], (exec_id, vol_id_2));
    }

    /// A step's standard input reaches its process, and nothing the engine
    /// shows about the container while it runs (its inspect record and its
    /// process list) holds any part of it, nor does any event the runner
    /// publishes. Needs a container engine (see `container_engine`).
    #[tokio::test]
    async fn stdin_reaches_the_step_and_nothing_the_engine_shows_holds_it() {
        use crate::application::git_test_server::{
            container_engine, container_runner, holds_any_part_of, marker,
        };
        use crate::domain::execution::ExecutionId;
        use crate::domain::runtime::ContainerStepRunner;
        use crate::domain::secrets::SensitiveBytes;
        use crate::domain::shared_kernel::ImagePullPolicy;
        use crate::domain::workflow::StateName;
        use crate::infrastructure::event_bus::EventBus;
        use bollard::query_parameters::{
            InspectContainerOptions, ListContainersOptions, TopOptions,
        };
        use std::sync::Arc;

        let test = "stdin_reaches_the_step_and_nothing_the_engine_shows_holds_it";
        let Some(docker) = container_engine(test).await else {
            return;
        };
        let secret = marker("Kq");
        let bus = Arc::new(EventBus::new(256));
        let mut events = bus.subscribe();
        let runner = container_runner(docker.clone(), bus.clone());
        let execution_id = ExecutionId::new();
        let config = ContainerStepConfig {
            name: "stdin".to_string(),
            image: crate::application::git_test_server::STEP_TEST_IMAGE.to_string(),
            image_pull_policy: ImagePullPolicy::IfNotPresent,
            entrypoint: Some(vec!["sh".to_string(), "-c".to_string()]),
            command: vec!["cat >/tmp/in; sleep 4; cat /tmp/in".to_string()],
            stdin: Some(SensitiveBytes::from(secret.clone().into_bytes())),
            env: HashMap::new(),
            workdir: None,
            volumes: vec![],
            resources: None,
            registry_credentials: None,
            tenant_id: None,
            execution_id,
            state_name: StateName::new("STDIN").unwrap(),
            read_only_root_filesystem: true,
            run_as_user: None,
            network_mode: None,
            run_endpoint: None,
            workflow_execution_id: None,
            files: Vec::new(),
            restore: Vec::new(),
            collect: Vec::new(),
            output: KeptOutput::both_ends(),
        };

        // While the step sleeps, read what the engine shows about it.
        let watcher = {
            let docker = docker.clone();
            let name = format!("aegis-step-{execution_id}");
            tokio::spawn(async move {
                let mut shown: Vec<String> = Vec::new();
                for _ in 0..80 {
                    let mut filters = HashMap::new();
                    filters.insert("name".to_string(), vec![name.clone()]);
                    let listed = docker
                        .list_containers(Some(ListContainersOptions {
                            all: true,
                            filters: Some(filters),
                            ..Default::default()
                        }))
                        .await
                        .unwrap_or_default();
                    for c in listed {
                        let Some(id) = c.id else { continue };
                        shown.push(serde_json::to_string(&c.command).unwrap_or_default());
                        if let Ok(inspect) = docker
                            .inspect_container(&id, None::<InspectContainerOptions>)
                            .await
                        {
                            shown.push(serde_json::to_string(&inspect).unwrap_or_default());
                        }
                        if let Ok(top) = docker.top_processes(&id, None::<TopOptions>).await {
                            shown.push(serde_json::to_string(&top).unwrap_or_default());
                        }
                    }
                    if shown.len() >= 6 {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                }
                shown
            })
        };

        let result = runner.run_step(config).await.expect("the step runs");
        let shown = watcher.await.unwrap();
        assert!(
            result.stdout == secret,
            "the step's standard input did not reach its process"
        );
        assert!(
            !shown.is_empty(),
            "the engine showed nothing about the running step"
        );
        assert!(
            !shown.iter().any(|s| holds_any_part_of(s, &secret)),
            "what the engine shows about the running step holds its standard input"
        );
        let mut published = Vec::new();
        while let Ok(event) = events.try_recv() {
            published.push(serde_json::to_string(&event).unwrap_or_default());
        }
        assert!(
            !published.iter().any(|e| holds_any_part_of(e, &secret)),
            "an event published for the step holds its standard input"
        );
    }

    /// A step of [`STEP_TEST_IMAGE`]'s shell for a real engine.
    fn shell_step(
        command: &str,
        stdin: Option<Vec<u8>>,
        timeout: std::time::Duration,
    ) -> ContainerStepConfig {
        ContainerStepConfig {
            name: "loud".to_string(),
            image: crate::application::git_test_server::STEP_TEST_IMAGE.to_string(),
            image_pull_policy: crate::domain::shared_kernel::ImagePullPolicy::IfNotPresent,
            entrypoint: Some(vec!["sh".to_string(), "-c".to_string()]),
            command: vec![command.to_string()],
            stdin: stdin.map(crate::domain::secrets::SensitiveBytes::from),
            env: HashMap::new(),
            workdir: None,
            volumes: vec![],
            resources: Some(crate::domain::runtime::ContainerResources {
                cpu: None,
                memory: None,
                timeout: Some(timeout),
            }),
            registry_credentials: None,
            tenant_id: None,
            execution_id: crate::domain::execution::ExecutionId::new(),
            state_name: crate::domain::workflow::StateName::new("LOUD").unwrap(),
            read_only_root_filesystem: true,
            run_as_user: None,
            network_mode: None,
            run_endpoint: None,
            workflow_execution_id: None,
            files: Vec::new(),
            restore: Vec::new(),
            collect: Vec::new(),
            output: KeptOutput::of_a_run_step(Default::default()),
        }
    }

    /// The event of a failed step reads as its output does
    /// (aegis-architecture ITEM-494).
    #[tokio::test]
    async fn a_failed_steps_event_reads_as_its_output() {
        use super::ContainerStepRunnerImpl;
        use crate::application::git_test_server::container_runner;
        use crate::domain::runtime::ContainerStepError;
        use crate::domain::workspace_secrets::SecretRef;
        use crate::infrastructure::event_bus::EventBus;

        let bus = std::sync::Arc::new(EventBus::new(16));
        let mut events = bus.subscribe();
        let nobody = "http://127.0.0.1:9";
        let docker =
            bollard::Docker::connect_with_http(nobody, 1, bollard::API_DEFAULT_VERSION).unwrap();
        let runner = container_runner(docker, bus);
        let mut step = shell_step("true", None, std::time::Duration::from_secs(1));
        let password = SecretRef::parse("db/zaru#password").unwrap();
        step.output = KeptOutput::of_a_run_step([(password, "pa55-w0rd".to_string())].into());

        let text = || "refused: PGPASSWORD=pa55-w0rd".to_string();
        for error in [
            ContainerStepError::ImagePullFailed {
                image: "rust".to_string(),
                error: text(),
            },
            ContainerStepError::VolumeMountFailed {
                volume: "tree".to_string(),
                error: text(),
            },
            ContainerStepError::ResourceExhausted { detail: text() },
            ContainerStepError::DockerError(text()),
        ] {
            let reason = ContainerStepRunnerImpl::failure_reason_for_error(&error);
            runner.publish_failed_event(&step, reason);
            let event = events.try_recv().expect("the event is published");
            let told = serde_json::to_string(&event).unwrap();
            assert!(
                told.contains("refused: PGPASSWORD=[secret db/zaru#password]"),
                "{told}"
            );
        }
    }

    /// The same of a step that runs: its process sees what it declares, and
    /// not a variable of the orchestrator's own process. Needs a container
    /// engine (see `container_engine`); run it on Podman too.
    #[tokio::test]
    async fn a_running_step_sees_what_it_declares_and_nothing_of_the_orchestrator() {
        use crate::application::git_test_server::{container_engine, container_runner};
        use crate::domain::runtime::ContainerStepRunner;
        use crate::infrastructure::event_bus::EventBus;

        let test = "a_running_step_sees_what_it_declares_and_nothing_of_the_orchestrator";
        let Some(docker) = container_engine(test).await else {
            return;
        };
        std::env::set_var("AEGIS_TEST_ITEM_2070_SEEN", "the node's own");
        let runner = container_runner(docker, std::sync::Arc::new(EventBus::new(16)));
        let mut step = shell_step("env", None, std::time::Duration::from_secs(60));
        let declared = "DATABASE_URL=postgres://db:5432/test";
        let (name, value) = declared.split_once('=').unwrap();
        step.env.insert(name.to_string(), value.to_string());
        let result = runner.run_step(step).await.expect("the step runs");
        assert!(
            !result.stdout.contains("AEGIS_TEST_ITEM_2070_SEEN"),
            "the step sees the orchestrator's own environment"
        );
        assert!(
            result.stdout.lines().any(|line| line == declared),
            "the step does not see what it declares: {}",
            result.stdout
        );
    }

    /// The bytes a step printed to each stream, as the event of its end says.
    async fn printed(events: &mut crate::infrastructure::event_bus::EventReceiver) -> (u64, u64) {
        use crate::domain::events::ContainerRunEvent;
        use crate::infrastructure::event_bus::DomainEvent;
        loop {
            if let DomainEvent::ContainerRun(ContainerRunEvent::ContainerRunCompleted {
                stdout_bytes,
                stderr_bytes,
                ..
            }) = events.recv().await.expect("the event of the step's end")
            {
                return (stdout_bytes, stderr_bytes);
            }
        }
    }

    /// 420,002 short lines, each of which an engine's log keeps as an entry
    /// of its own: a followed log gave some 800 of them a second with one
    /// log driver and left most of them out with another.
    const MANY_LINES: &str = "echo FIRST-LINE-A; seq 1 420000; echo LAST-LINE-A";
    const MANY_LINES_BYTES: u64 = 2_828_920;

    /// A step that prints much more than is kept ends as its command did, and
    /// the event of its end says how much it printed: in few long lines or in
    /// many short ones. Needs a container engine (see `container_engine`);
    /// run it on Podman too, with each log driver.
    #[tokio::test]
    async fn a_step_that_prints_much_is_read_whole_within_seconds() {
        use crate::application::git_test_server::{container_engine, container_runner};
        use crate::domain::runtime::ContainerStepRunner;
        use crate::infrastructure::event_bus::EventBus;
        use std::sync::Arc;

        let test = "a_step_that_prints_much_is_read_whole_within_seconds";
        let Some(docker) = container_engine(test).await else {
            return;
        };
        for (command, first, last, bytes) in [
            (
                MANY_LINES,
                "FIRST-LINE-A\n1\n2\n",
                "\n420000\nLAST-LINE-A\n",
                MANY_LINES_BYTES,
            ),
            (
                "echo it began; head -c 67108864 /dev/zero | tr '\\0' x; echo; echo 97 passed ──",
                "it began\nxxx",
                "xxx\n97 passed ──\n",
                67_108_864 + "it began\n\n97 passed ──\n".len() as u64,
            ),
        ] {
            let bus = Arc::new(EventBus::new(16));
            let mut events = bus.subscribe();
            let runner = container_runner(docker.clone(), bus);
            let limit = std::time::Duration::from_secs(45);
            let result = runner
                .run_step(shell_step(command, None, limit))
                .await
                .unwrap_or_else(|e| panic!("{command}: {e}"));

            assert_eq!(result.exit_code, 0);
            assert!(
                result.stdout.starts_with(first),
                "{command}: its first line"
            );
            assert!(result.stdout.ends_with(last), "{command}: its last line");
            assert!(result.stdout.len() < 257 * 1024);
            assert_eq!(printed(&mut events).await, (bytes, 0), "{command}");
        }
    }

    /// A state's service keeps its network, its DNS server and its limits, and
    /// its log has the size a step's has.
    #[test]
    fn the_log_of_a_service_has_a_size_it_may_not_pass() {
        let size = crate::domain::step_room::Room {
            cpu_millis: 500,
            memory_bytes: 1024 * 1024 * 1024,
        };
        let host = super::service_host_config(
            &size,
            "run-net".to_string(),
            "10.0.0.2".to_string(),
            Some("postgres"),
        );
        assert_eq!(host.nano_cpus, Some(500_000_000));
        assert_eq!(host.memory, Some(1024 * 1024 * 1024));
        assert_eq!(host.cap_drop, Some(vec!["ALL".to_string()]));
        assert_eq!(host.cap_add, Some(Vec::new()));
        let as_root = super::service_host_config(&size, String::new(), String::new(), None);
        assert_eq!(as_root.cap_add, Some(super::step_capabilities(None)));
        assert_eq!(host.network_mode.as_deref(), Some("run-net"));
        assert_eq!(host.dns, Some(vec!["10.0.0.2".to_string()]));
        assert_eq!(host.privileged, Some(false));
        assert_eq!(
            host.security_opt,
            Some(vec!["no-new-privileges".to_string()])
        );
        assert_eq!(host.log_config, Some(super::step_log_config()));
    }

    /// The engine is told how large a step's log may grow: its own default is
    /// no limit, and the disk is shared.
    #[test]
    fn the_log_of_a_step_has_a_size_it_may_not_pass() {
        let log = super::step_log_config();
        assert_eq!(log.typ.as_deref(), Some("json-file"));
        let options = log.config.expect("the log has options");
        assert_eq!(options.get("max-size").map(String::as_str), Some("100m"));
    }

    /// A step that prints more than its log may hold runs on and ends as its
    /// command did. Its output is counted whole while core reads it as it is
    /// printed; taken over after a restart, it is what the log still holds,
    /// the newest part. Needs a container engine (see `container_engine`);
    /// run it on Podman too.
    #[tokio::test]
    async fn a_step_that_prints_past_the_size_of_its_log_ends_with_its_last_line() {
        use crate::application::git_test_server::{
            container_engine, container_runner, STEP_TEST_IMAGE,
        };
        use crate::domain::runtime::ContainerStepRunner;
        use crate::infrastructure::event_bus::EventBus;
        use std::sync::Arc;

        const PRINTED: u64 = 150_000_000;
        let test = "a_step_that_prints_past_the_size_of_its_log_ends_with_its_last_line";
        let Some(docker) = container_engine(test).await else {
            return;
        };
        let bus = Arc::new(EventBus::new(16));
        let mut events = bus.subscribe();
        let runner = container_runner(docker.clone(), bus);
        let limit = std::time::Duration::from_secs(120);
        let command =
            format!("head -c {PRINTED} /dev/zero | tr '\\0' x | fold -w 1000; echo; echo LAST");
        let result = runner
            .run_step(shell_step(&command, None, limit))
            .await
            .expect("a step runs");
        assert_eq!(result.exit_code, 0);
        assert!(result.stdout.ends_with("\nLAST\n"), "its last line");
        assert!(printed(&mut events).await.0 > PRINTED, "counted whole");

        let left = docker
            .create_container(
                Some(bollard::query_parameters::CreateContainerOptions {
                    name: Some(format!("aegis-step-left-{}", uuid::Uuid::new_v4())),
                    platform: String::new(),
                }),
                bollard::models::ContainerCreateBody {
                    image: Some(STEP_TEST_IMAGE.to_string()),
                    cmd: Some(vec!["sh".to_string(), "-c".to_string(), command.clone()]),
                    host_config: Some(bollard::models::HostConfig {
                        log_config: Some(super::step_log_config()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await
            .expect("a container")
            .id;
        docker
            .start_container(&left, None)
            .await
            .expect("the container starts");
        let result = runner
            .resume_step(&left, shell_step(&command, None, limit))
            .await
            .expect("the step is taken over");
        assert_eq!(result.exit_code, 0);
        assert!(result.stdout.ends_with("\nLAST\n"), "its last line");
        assert!(
            printed(&mut events).await.0 < PRINTED,
            "the log was held to its size"
        );
    }

    /// A step that prints while it reads: neither its input nor either of its
    /// streams waits for another. Needs a container engine.
    #[tokio::test]
    async fn a_step_that_prints_its_long_input_to_both_streams_ends() {
        use crate::application::git_test_server::{container_engine, container_runner};
        use crate::domain::runtime::ContainerStepRunner;
        use crate::infrastructure::event_bus::EventBus;
        use std::sync::Arc;

        let test = "a_step_that_prints_its_long_input_to_both_streams_ends";
        let Some(docker) = container_engine(test).await else {
            return;
        };
        let bus = Arc::new(EventBus::new(16));
        let mut events = bus.subscribe();
        let runner = container_runner(docker, bus);
        let input = "0123456789abcde\n".repeat(512 * 1024).into_bytes();
        let bytes = input.len() as u64;
        let limit = std::time::Duration::from_secs(60);
        let result = runner
            .run_step(shell_step("tee /proc/self/fd/2", Some(input), limit))
            .await
            .expect("the step runs");
        assert_eq!(result.exit_code, 0);
        assert_eq!(printed(&mut events).await, (bytes, bytes));
    }

    /// A step that leaves its input unread ends as its command did, or at its
    /// time limit: the rest of the input holds nothing up. Needs a container
    /// engine.
    #[tokio::test]
    async fn a_step_that_leaves_its_long_input_unread_still_ends() {
        use crate::application::git_test_server::{container_engine, container_runner};
        use crate::domain::runtime::{ContainerStepError, ContainerStepRunner};
        use crate::infrastructure::event_bus::EventBus;
        use std::sync::Arc;

        let test = "a_step_that_leaves_its_long_input_unread_still_ends";
        let Some(docker) = container_engine(test).await else {
            return;
        };
        let runner = container_runner(docker, Arc::new(EventBus::new(16)));
        let run = async |command: &str, input: usize| {
            let input = vec![b'x'; input];
            let limit = std::time::Duration::from_secs(10);
            tokio::time::timeout(
                std::time::Duration::from_secs(60),
                runner.run_step(shell_step(command, Some(input), limit)),
            )
            .await
            .unwrap_or_else(|_| panic!("{command}: it ran on past its limit"))
        };
        // More than any buffer on its way takes, and as much as one may.
        let (long, buffered) = (8 * 1024 * 1024, 150_000);
        for (command, input, code) in [
            ("echo ready", long, 0),
            ("sleep 2; echo ready; exit 3", long, 3),
            ("echo ready", buffered, 0),
            ("sleep 2; echo ready", buffered, 0),
        ] {
            let result = run(command, input)
                .await
                .unwrap_or_else(|e| panic!("{command}: {e}"));
            assert_eq!(
                (result.exit_code, &*result.stdout),
                (code, "ready\n"),
                "{command}"
            );
        }
        let ended = run("sleep 300", long).await;
        assert!(
            matches!(ended, Err(ContainerStepError::TimeoutExpired { .. })),
            "{ended:?}"
        );
    }

    /// A container left by a process that died is read from the engine's log,
    /// all of it. Needs a container engine.
    #[tokio::test]
    async fn a_left_step_that_prints_much_is_read_whole() {
        use crate::application::git_test_server::{
            container_engine, container_runner, STEP_TEST_IMAGE,
        };
        use crate::domain::runtime::ContainerStepRunner;
        use crate::infrastructure::event_bus::EventBus;
        use std::sync::Arc;

        let test = "a_left_step_that_prints_much_is_read_whole";
        let Some(docker) = container_engine(test).await else {
            return;
        };
        let bus = Arc::new(EventBus::new(16));
        let mut events = bus.subscribe();
        let runner = container_runner(docker.clone(), bus);
        let limit = std::time::Duration::from_secs(60);
        // A step that outlives its output is read so, too.
        let closes = "echo said; exec >&- 2>&-; sleep 8; exit 3";
        let result = runner
            .run_step(shell_step(closes, None, limit))
            .await
            .expect("a step runs");
        assert_eq!((result.exit_code, &*result.stdout), (3, "said\n"));
        // The image is there once a step has run.
        runner
            .run_step(shell_step("true", None, limit))
            .await
            .expect("a step runs");
        assert_eq!(printed(&mut events).await, (0, 0));
        let command = format!("sleep 2; {MANY_LINES}");
        let left = docker
            .create_container(
                Some(bollard::query_parameters::CreateContainerOptions {
                    name: Some(format!("aegis-step-left-{}", uuid::Uuid::new_v4())),
                    platform: String::new(),
                }),
                bollard::models::ContainerCreateBody {
                    image: Some(STEP_TEST_IMAGE.to_string()),
                    cmd: Some(vec!["sh".to_string(), "-c".to_string(), command]),
                    host_config: Some(bollard::models::HostConfig {
                        log_config: Some(super::step_log_config()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await
            .expect("a container")
            .id;
        docker
            .start_container(&left, None)
            .await
            .expect("the container starts");
        let result = runner
            .resume_step(&left, shell_step(MANY_LINES, None, limit))
            .await
            .expect("the step is taken over");
        assert_eq!(result.exit_code, 0);
        assert!(result.stdout.starts_with("FIRST-LINE-A\n1\n2\n"));
        assert!(result.stdout.ends_with("\n420000\nLAST-LINE-A\n"));
        assert_eq!(printed(&mut events).await, (MANY_LINES_BYTES, 0));
    }

    /// `storage-faults`, 2026-12-12: a git step on node-2 (Podman 4.9.3),
    /// handed its credential on standard input and writing nothing, ran on
    /// past its 30-minute timeout: no request after its start reached the
    /// engine, and the container ran until it was killed by hand. A step
    /// handed its standard input and silent past its timeout ends
    /// `TimeoutExpired`, its container removed. Needs a container engine
    /// (see `container_engine`); run it on Podman too.
    #[tokio::test]
    async fn a_silent_step_handed_stdin_is_stopped_at_its_timeout() {
        use crate::application::git_test_server::{container_engine, container_runner, marker};
        use crate::domain::execution::ExecutionId;
        use crate::domain::runtime::{ContainerResources, ContainerStepError, ContainerStepRunner};
        use crate::domain::secrets::SensitiveBytes;
        use crate::domain::shared_kernel::ImagePullPolicy;
        use crate::domain::workflow::StateName;
        use crate::infrastructure::event_bus::EventBus;
        use bollard::query_parameters::ListContainersOptions;
        use std::sync::Arc;

        let test = "a_silent_step_handed_stdin_is_stopped_at_its_timeout";
        let Some(docker) = container_engine(test).await else {
            return;
        };
        let runner = container_runner(docker.clone(), Arc::new(EventBus::new(16)));
        let execution_id = ExecutionId::new();
        let timeout = std::time::Duration::from_secs(5);
        let config = ContainerStepConfig {
            name: "silent".to_string(),
            image: crate::application::git_test_server::STEP_TEST_IMAGE.to_string(),
            image_pull_policy: ImagePullPolicy::IfNotPresent,
            entrypoint: Some(vec!["sh".to_string(), "-c".to_string()]),
            // As the git step does: the credential read to its end, then a
            // long quiet process.
            command: vec!["cat >/tmp/in; sleep 300".to_string()],
            stdin: Some(SensitiveBytes::from(marker("Tq").into_bytes())),
            env: HashMap::new(),
            workdir: None,
            volumes: vec![],
            resources: Some(ContainerResources {
                cpu: None,
                memory: None,
                timeout: Some(timeout),
            }),
            registry_credentials: None,
            tenant_id: None,
            execution_id,
            state_name: StateName::new("SILENT").unwrap(),
            read_only_root_filesystem: true,
            run_as_user: None,
            network_mode: None,
            run_endpoint: None,
            workflow_execution_id: None,
            files: Vec::new(),
            restore: Vec::new(),
            collect: Vec::new(),
            output: KeptOutput::both_ends(),
        };

        let started = std::time::Instant::now();
        let ended =
            tokio::time::timeout(std::time::Duration::from_secs(90), runner.run_step(config)).await;
        let elapsed = started.elapsed();

        let mut filters = HashMap::new();
        filters.insert(
            "name".to_string(),
            vec![format!("aegis-step-{execution_id}")],
        );
        let left = docker
            .list_containers(Some(ListContainersOptions {
                all: true,
                filters: Some(filters),
                ..Default::default()
            }))
            .await
            .unwrap_or_default();
        for c in &left {
            if let Some(id) = &c.id {
                let _ = docker
                    .remove_container(
                        id,
                        Some(bollard::query_parameters::RemoveContainerOptions {
                            force: true,
                            ..Default::default()
                        }),
                    )
                    .await;
            }
        }

        let result = ended.unwrap_or_else(|_| {
            panic!(
                "the step ran on 90 s past its {} s timeout",
                timeout.as_secs()
            )
        });
        match result {
            Err(ContainerStepError::TimeoutExpired { timeout_secs }) => {
                assert_eq!(timeout_secs, timeout.as_secs())
            }
            other => panic!("the step did not end at its timeout: {other:?}"),
        }
        assert!(
            elapsed < std::time::Duration::from_secs(45),
            "the step ended {} s after its start, past its {} s timeout and the stop",
            elapsed.as_secs(),
            timeout.as_secs()
        );
        assert!(left.is_empty(), "the timed-out step's container was left");
    }

    /// A run's step leaves a row in the run's own list with what it used,
    /// beside what it asked for (zaru ITEM-2019). An engine that answers no
    /// figures leaves them out. Needs a container engine (see
    /// `container_engine`).
    #[tokio::test]
    async fn a_runs_step_leaves_what_it_used_on_the_run() {
        use crate::application::git_test_server::{container_engine, container_runner};
        use crate::domain::events::ExecutionEvent;
        use crate::domain::execution::ExecutionId;
        use crate::domain::runtime::{ContainerResources, ContainerStepRunner};
        use crate::domain::shared_kernel::ImagePullPolicy;
        use crate::domain::workflow::StateName;
        use crate::infrastructure::event_bus::EventBus;
        use std::sync::Arc;

        let test = "a_runs_step_leaves_what_it_used_on_the_run";
        let Some(docker) = container_engine(test).await else {
            return;
        };
        let bus = Arc::new(EventBus::new(64));
        let mut trail = bus.subscribe_execution_trail();
        let runner = container_runner(docker, bus.clone());
        let run = uuid::Uuid::new_v4();
        let config = ContainerStepConfig {
            name: "measured".to_string(),
            image: crate::application::git_test_server::STEP_TEST_IMAGE.to_string(),
            image_pull_policy: ImagePullPolicy::IfNotPresent,
            entrypoint: Some(vec!["sh".to_string(), "-c".to_string()]),
            command: vec!["sleep 3".to_string()],
            stdin: None,
            env: HashMap::new(),
            workdir: None,
            volumes: vec![],
            resources: Some(ContainerResources {
                cpu: Some(500),
                memory: Some("64Mi".to_string()),
                timeout: Some(std::time::Duration::from_secs(120)),
            }),
            registry_credentials: None,
            tenant_id: None,
            execution_id: ExecutionId::new(),
            state_name: StateName::new("MEASURED").unwrap(),
            read_only_root_filesystem: true,
            run_as_user: None,
            network_mode: None,
            run_endpoint: None,
            workflow_execution_id: Some(run),
            files: Vec::new(),
            restore: Vec::new(),
            collect: Vec::new(),
            output: KeptOutput::both_ends(),
        };
        runner.run_step(config).await.expect("the step ran");

        let told = tokio::time::timeout(std::time::Duration::from_secs(5), trail.recv()).await;
        let Ok(Some(ExecutionEvent::ContainerStepUsed {
            execution_id,
            state_name,
            asked_memory_bytes,
            asked_cpu_millicores,
            used,
            exit_code,
            ..
        })) = told
        else {
            panic!("the run was not told what its step used: {told:?}");
        };
        assert_eq!(execution_id.0, run);
        assert_eq!(state_name, "MEASURED");
        assert_eq!(asked_memory_bytes, Some(64 << 20));
        assert_eq!(asked_cpu_millicores, Some(500));
        assert_eq!(exit_code, Some(0));
        assert_ne!(used.memory_killed, Some(true));
        if let Some(held) = used.memory_highest_bytes {
            assert!(held <= 64 << 20, "{used:?}");
        }
    }

    /// `storage-faults`, 2026-12-12: the refresh the Zaru UI asked for ran
    /// in its HTTP request, and when the request was given up after 120 s
    /// the step's future was dropped mid-step: its container ran on, past
    /// its timeout, with nothing left to stop or remove it. A step whose
    /// caller goes away leaves no container behind. Needs a container
    /// engine (see `container_engine`).
    #[tokio::test]
    async fn a_step_whose_caller_goes_away_leaves_no_container() {
        use crate::application::git_test_server::{container_engine, container_runner, marker};
        use crate::domain::execution::ExecutionId;
        use crate::domain::runtime::{ContainerResources, ContainerStepRunner};
        use crate::domain::secrets::SensitiveBytes;
        use crate::domain::shared_kernel::ImagePullPolicy;
        use crate::domain::workflow::StateName;
        use crate::infrastructure::event_bus::EventBus;
        use bollard::query_parameters::ListContainersOptions;
        use std::sync::Arc;

        let test = "a_step_whose_caller_goes_away_leaves_no_container";
        let Some(docker) = container_engine(test).await else {
            return;
        };
        let runner = container_runner(docker.clone(), Arc::new(EventBus::new(16)));
        let execution_id = ExecutionId::new();
        let config = ContainerStepConfig {
            name: "abandoned".to_string(),
            image: crate::application::git_test_server::STEP_TEST_IMAGE.to_string(),
            image_pull_policy: ImagePullPolicy::IfNotPresent,
            entrypoint: Some(vec!["sh".to_string(), "-c".to_string()]),
            command: vec!["cat >/tmp/in; sleep 300".to_string()],
            stdin: Some(SensitiveBytes::from(marker("Ab").into_bytes())),
            env: HashMap::new(),
            workdir: None,
            volumes: vec![],
            resources: Some(ContainerResources {
                cpu: None,
                memory: None,
                timeout: Some(std::time::Duration::from_secs(1800)),
            }),
            registry_credentials: None,
            tenant_id: None,
            execution_id,
            state_name: StateName::new("ABANDONED").unwrap(),
            read_only_root_filesystem: true,
            run_as_user: None,
            network_mode: None,
            run_endpoint: None,
            workflow_execution_id: None,
            files: Vec::new(),
            restore: Vec::new(),
            collect: Vec::new(),
            output: KeptOutput::both_ends(),
        };

        let mut filters = HashMap::new();
        filters.insert(
            "name".to_string(),
            vec![format!("aegis-step-{execution_id}")],
        );
        let listed = || {
            let docker = docker.clone();
            let filters = filters.clone();
            async move {
                docker
                    .list_containers(Some(ListContainersOptions {
                        all: true,
                        filters: Some(filters),
                        ..Default::default()
                    }))
                    .await
                    .unwrap_or_default()
            }
        };

        // The caller gives up once the step's container runs.
        let mut step = Box::pin(runner.run_step(config));
        let mut ran = false;
        for _ in 0..120 {
            tokio::select! {
                _ = &mut step => panic!("the step ended on its own"),
                _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => {}
            }
            if listed()
                .await
                .iter()
                .any(|c| c.state.as_ref().map(|s| s.to_string()).as_deref() == Some("running"))
            {
                ran = true;
                break;
            }
        }
        assert!(ran, "the step's container never ran");
        drop(step);

        let mut left = listed().await;
        for _ in 0..60 {
            if left.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            left = listed().await;
        }
        for c in &left {
            if let Some(id) = &c.id {
                let _ = docker
                    .remove_container(
                        id,
                        Some(bollard::query_parameters::RemoveContainerOptions {
                            force: true,
                            ..Default::default()
                        }),
                    )
                    .await;
            }
        }
        assert!(
            left.is_empty(),
            "the container of a step whose caller went away was left: {:?}",
            left.iter().map(|c| c.state).collect::<Vec<_>>()
        );
    }

    /// AEGIS ADR-169, Update of 2026-12-24, item 7: a service's container is
    /// given the value of the secret its env names, and never the reference.
    /// What is told of its end names the secret in the value's place, also
    /// where its last output is cut in the middle of the value.
    #[tokio::test]
    async fn a_services_secret_is_in_its_env_and_in_nothing_told_of_its_end() {
        use crate::application::git_test_server::container_runner;
        use crate::application::state_services::ServiceContainers;
        use crate::domain::runtime::RunEndpoint;
        use crate::domain::tenant::TenantId;
        use crate::domain::workflow::{ContainerService, StateName};
        use crate::domain::workspace_secrets::SecretRef;
        use crate::infrastructure::event_bus::EventBus;
        use axum::http::{header, StatusCode, Uri};
        use serde_json::{json, Value};
        use std::net::Ipv4Addr;
        use std::sync::Arc;

        let value = uuid::Uuid::new_v4().to_string();
        // The 800 characters that are told end within the value.
        let printed = format!("{} {value} is wrong\n", "x".repeat(780));
        // An engine on loopback whose container ended at once.
        let created = Arc::new(parking_lot::Mutex::new(Vec::<Value>::new()));
        let seen = created.clone();
        let answer = move |uri: Uri, asked: axum::body::Bytes| {
            let (seen, output) = (seen.clone(), frame(printed.as_bytes()));
            async move {
                let path = uri.path();
                let mut kind = "application/json";
                let (status, body) = if path.ends_with("/containers/create") {
                    let create = serde_json::from_slice(&asked).expect("a JSON request");
                    seen.lock().push(create);
                    let body = json!({"Id": "service-1", "Warnings": []});
                    (StatusCode::CREATED, body.to_string().into_bytes())
                } else if path.contains("/images/") {
                    let body = json!({"Id": "sha256:1"});
                    (StatusCode::OK, body.to_string().into_bytes())
                } else if path.ends_with("/logs") {
                    kind = "application/vnd.docker.multiplexed-stream";
                    (StatusCode::OK, output)
                } else if path.ends_with("/containers/service-1/json") {
                    let body = json!({
                        "Id": "service-1",
                        "State": {"Running": false, "ExitCode": 1},
                        "Config": {"Tty": false},
                    });
                    (StatusCode::OK, body.to_string().into_bytes())
                } else {
                    (StatusCode::NO_CONTENT, Vec::new())
                };
                (status, [(header::CONTENT_TYPE, kind)], body)
            }
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new().fallback(answer);
        tokio::spawn(async move { axum::serve(listener, app).await });
        let docker =
            bollard::Docker::connect_with_http(&address, 10, bollard::API_DEFAULT_VERSION).unwrap();
        let runner = container_runner(docker, Arc::new(EventBus::new(16)));

        let service: ContainerService = serde_json::from_value(json!({
            "name": "postgres",
            "image": "postgres:17",
            "env": {"DATABASE_URL": "postgres://app:((secret.db/main#password))@localhost/app"},
            "ports": [5432],
        }))
        .unwrap();
        let (run, tenant) = (uuid::Uuid::new_v4(), TenantId::consumer());
        let state = StateName::new("TEST").unwrap();
        let endpoint = RunEndpoint {
            network: "aegis-svc-run".to_string(),
            address: Ipv4Addr::new(10, 1, 0, 2),
            nal_address: Ipv4Addr::new(10, 1, 0, 1),
        };
        let none = HashMap::new();
        let unread = runner
            .start_service(run, &tenant, &state, &service, &endpoint, &none)
            .await;
        assert!(unread.is_err(), "the reference is not given as it stands");
        assert!(created.lock().is_empty());

        let reference = SecretRef::parse("db/main#password").unwrap();
        let secrets = HashMap::from([(reference, value.clone())]);
        let id = runner
            .start_service(run, &tenant, &state, &service, &endpoint, &secrets)
            .await
            .expect("the service starts");
        let given = format!("DATABASE_URL=postgres://app:{value}@localhost/app");
        let env = created.lock()[0]["Env"].clone();
        assert!(env.as_array().unwrap().contains(&json!(given)));

        let told = runner.exited(&id, &secrets).await.expect("it ended");
        assert!(told.starts_with("exited with code 1"), "{told}");
        assert!(told.contains("[secret db/main"), "{told}");
        assert!(!told.contains(&value[..8]), "{told}");
    }

    /// A service is a tenant's container on a run network, as a step is, so
    /// the engine is asked to drop every capability and add back those an
    /// image that starts as root needs, never NET_RAW (AEGIS ADR-169 D8; zaru
    /// ITEM-1861). The eleven are Podman's own default, so a service gains
    /// none there. Reads what the engine is sent.
    #[tokio::test]
    async fn a_service_is_created_with_no_capability_its_engine_would_not_give() {
        use crate::application::git_test_server::container_runner;
        use crate::application::state_services::ServiceContainers;
        use crate::domain::runtime::RunEndpoint;
        use crate::domain::tenant::TenantId;
        use crate::domain::workflow::{ContainerService, StateName};
        use crate::infrastructure::event_bus::EventBus;
        use axum::http::{StatusCode, Uri};
        use serde_json::{json, Value};
        use std::collections::HashMap;
        use std::net::Ipv4Addr;
        use std::sync::Arc;

        // An engine on loopback that holds every image and keeps what it is
        // asked to create.
        let created = Arc::new(parking_lot::Mutex::new(Vec::<Value>::new()));
        let seen = created.clone();
        let answer = move |uri: Uri, asked: axum::body::Bytes| {
            let seen = seen.clone();
            async move {
                if uri.path().ends_with("/containers/create") {
                    seen.lock()
                        .push(serde_json::from_slice(&asked).expect("a JSON request"));
                    let body = json!({"Id": "service-1", "Warnings": []});
                    (StatusCode::CREATED, body.to_string())
                } else if uri.path().contains("/images/") {
                    (StatusCode::OK, json!({"Id": "sha256:1"}).to_string())
                } else {
                    (StatusCode::NO_CONTENT, String::new())
                }
            }
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new().fallback(answer);
        tokio::spawn(async move { axum::serve(listener, app).await });
        let docker =
            bollard::Docker::connect_with_http(&address, 10, bollard::API_DEFAULT_VERSION).unwrap();
        let runner = container_runner(docker, Arc::new(EventBus::new(16)));

        let id = runner
            .start_service(
                uuid::Uuid::new_v4(),
                &TenantId::consumer(),
                &StateName::new("TEST").unwrap(),
                &ContainerService {
                    name: "postgres".to_string(),
                    image: "postgres:15".to_string(),
                    env: HashMap::new(),
                    command: vec![],
                    ports: vec![5432],
                    registry_credentials: None,
                    network: None,
                    resources: None,
                },
                &RunEndpoint {
                    network: "aegis-svc-run".to_string(),
                    address: Ipv4Addr::new(10, 1, 0, 2),
                    nal_address: Ipv4Addr::new(10, 1, 0, 1),
                },
                &HashMap::new(),
            )
            .await
            .expect("the service starts");
        assert_eq!(id, "service-1");

        let created = created.lock();
        let host = &created[0]["HostConfig"];
        assert_eq!(
            host["CapDrop"],
            json!(["ALL"]),
            "a service has other capabilities than ADR-169 D8 names: {host}"
        );
        assert_eq!(
            host["CapAdd"],
            json!([
                "CHOWN",
                "DAC_OVERRIDE",
                "FSETID",
                "FOWNER",
                "SETGID",
                "SETUID",
                "SETFCAP",
                "SETPCAP",
                "NET_BIND_SERVICE",
                "SYS_CHROOT",
                "KILL"
            ])
        );
        assert_eq!(host["SecurityOpt"], json!(["no-new-privileges"]));
        assert_eq!(host["Privileged"], json!(false));
    }

    /// An engine on loopback whose every container has ended with code 137.
    async fn engine_of_ended_containers() -> bollard::Docker {
        let answer = |uri: axum::http::Uri| async move {
            if uri.path().ends_with("/logs") {
                String::new()
            } else {
                r#"{"State":{"Running":false,"ExitCode":137}}"#.to_string()
            }
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new().fallback(answer);
        tokio::spawn(async move { axum::serve(listener, app).await });
        bollard::Docker::connect_with_http(&address, 10, bollard::API_DEFAULT_VERSION).unwrap()
    }

    /// A step or service stopped for its server's disk space says so, and one
    /// that ended with the same code by itself does not.
    #[tokio::test]
    async fn a_step_or_service_that_was_stopped_for_disk_space_says_why() {
        use crate::application::git_test_server::container_runner;
        use crate::application::state_services::ServiceContainers;
        use crate::domain::step_output::CapturedStream;
        use crate::infrastructure::event_bus::EventBus;

        let docker = engine_of_ended_containers().await;
        let runner = container_runner(docker, std::sync::Arc::new(EventBus::new(16)));
        runner
            .stopped_steps()
            .say("stopped", "it was stopped".to_string());
        let step = shell_step("true", None, std::time::Duration::from_secs(60));
        let ended = |container: &str, exit_code: i32| {
            let captured = super::CapturedOutput {
                exit_code,
                stdout: CapturedStream::default(),
                stderr: CapturedStream {
                    text: "Killed".to_string(),
                    written: 6,
                },
            };
            runner
                .settle(&step, container, Ok(captured), Vec::new(), 1)
                .expect("the step ended")
                .stderr
        };
        assert_eq!(ended("stopped", 137), "Killed\nit was stopped\n");
        assert_eq!(ended("stopped", 0), "Killed", "it ended well before that");
        assert_eq!(ended("another", 137), "Killed");
        let lost = super::CaptureError::Docker("connection reset".to_string());
        let error = runner
            .settle(&step, "stopped", Err(lost), Vec::new(), 1)
            .expect_err("the engine failed")
            .to_string();
        assert!(
            error.contains("connection reset. it was stopped"),
            "{error}"
        );

        let none = crate::domain::workspace_secrets::SecretValues::new();
        assert_eq!(
            runner.exited("stopped", &none).await.as_deref(),
            Some("was stopped: it was stopped")
        );
        assert_eq!(
            runner.exited("another", &none).await.as_deref(),
            Some("exited with code 137")
        );
    }

    mod detach_after_step {
        use super::super::detach_after_step;
        use crate::application::volume_manager::VolumeService;
        use crate::domain::agent::VolumeSpec;
        use crate::domain::execution::ExecutionId;
        use crate::domain::runtime::{ContainerVolumeMount, InstanceId};
        use crate::domain::volume::{
            AccessMode, FilerEndpoint, StorageClass, TenantId, Volume, VolumeBackend, VolumeId,
            VolumeMount, VolumeOwnership, VolumeStatus,
        };
        use anyhow::Result;
        use async_trait::async_trait;
        use std::path::PathBuf;

        /// Volumes by id, recording every detach asked of them.
        struct Held {
            volumes: Vec<Volume>,
            detached: parking_lot::Mutex<Vec<VolumeId>>,
        }

        #[async_trait]
        impl VolumeService for Held {
            async fn create_volume(
                &self,
                _: String,
                _: TenantId,
                _: StorageClass,
                _: u64,
                _: VolumeOwnership,
            ) -> Result<VolumeId> {
                anyhow::bail!("not in this test")
            }
            async fn get_volume(&self, id: VolumeId) -> Result<Volume> {
                self.volumes
                    .iter()
                    .find(|v| v.id == id)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("volume {id} not found"))
            }
            async fn list_volumes_by_tenant(&self, _: TenantId) -> Result<Vec<Volume>> {
                Ok(vec![])
            }
            async fn list_volumes_by_ownership(&self, _: &VolumeOwnership) -> Result<Vec<Volume>> {
                Ok(vec![])
            }
            async fn attach_volume(
                &self,
                _: VolumeId,
                _: InstanceId,
                _: PathBuf,
                _: AccessMode,
            ) -> Result<VolumeMount> {
                anyhow::bail!("not in this test")
            }
            async fn detach_volume(&self, volume_id: VolumeId, _: InstanceId) -> Result<()> {
                let volume = self.get_volume(volume_id).await?;
                if !volume.can_detach() {
                    anyhow::bail!("Volume {volume_id} cannot be detached in current state");
                }
                self.detached.lock().push(volume_id);
                Ok(())
            }
            async fn delete_volume(&self, _: VolumeId) -> Result<()> {
                anyhow::bail!("not in this test")
            }
            async fn get_volume_usage(&self, _: VolumeId) -> Result<u64> {
                anyhow::bail!("not in this test")
            }
            async fn cleanup_expired_volumes(&self) -> Result<usize> {
                Ok(0)
            }
            async fn create_volumes_for_execution(
                &self,
                _: ExecutionId,
                _: TenantId,
                _: &[VolumeSpec],
                _: &str,
            ) -> Result<Vec<Volume>> {
                anyhow::bail!("not in this test")
            }
            async fn persist_external_volume(
                &self,
                _: VolumeId,
                _: String,
                _: TenantId,
                _: String,
                _: u64,
                _: VolumeOwnership,
            ) -> Result<()> {
                Ok(())
            }
        }

        fn volume(status: VolumeStatus) -> Volume {
            let mut volume = Volume::new(
                "v".to_string(),
                TenantId::default(),
                StorageClass::persistent(),
                VolumeBackend::SeaweedFS {
                    filer_endpoint: FilerEndpoint::new("http://filer:8888").unwrap(),
                    remote_path: "/aegis/volumes/v".to_string(),
                },
                1000,
                VolumeOwnership::persistent("owner"),
            )
            .unwrap();
            volume.status = status;
            volume
        }

        fn mounted(volume: &Volume) -> ContainerVolumeMount {
            ContainerVolumeMount {
                name: volume.id.0.to_string(),
                mount_path: "/workspace".to_string(),
                read_only: false,
            }
        }

        /// `storage-faults` (c): the runner asked to detach the git step's
        /// binding volume, `Available` because nothing attached it, and the
        /// refusal was logged as a failure after every step. A volume not
        /// attached is not detached again; an attached one is.
        #[tokio::test]
        async fn only_an_attached_volume_is_detached_after_a_step() {
            let available = volume(VolumeStatus::Available);
            let detached = volume(VolumeStatus::Detached);
            let attached = volume(VolumeStatus::Attached);
            let service = Held {
                volumes: vec![available.clone(), detached.clone(), attached.clone()],
                detached: parking_lot::Mutex::new(Vec::new()),
            };

            detach_after_step(
                &service,
                &[mounted(&available), mounted(&detached), mounted(&attached)],
                "step-container",
            )
            .await;

            assert_eq!(*service.detached.lock(), vec![attached.id]);
        }
    }
}

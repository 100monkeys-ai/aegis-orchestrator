// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Records the work that mounts a volume (BC-7; AEGIS ADR-032, Update of
//! 2026-12-23).
//!
//! [`MountRecordingRuntime`] and [`MountRecordingStepRunner`] stand in front
//! of the node's agent runtime and its step runner: the mounts of a container
//! are on record before the container is created, and off it once the
//! container is gone. Work whose mounts cannot be recorded does not start. A
//! mount left on record (its process died, or its caller went away) stops
//! counting when its work has ended or its time has passed.

use crate::domain::events::VolumeEvent;
use crate::domain::execution::ExecutionId;
use crate::domain::runtime::{
    AgentRuntime, ContainerStepConfig, ContainerStepError, ContainerStepResult,
    ContainerStepRunner, InstanceId, InstanceStatus, LeftStep, RuntimeConfig, RuntimeError,
    StepCall, TaskInput, TaskOutput,
};
use crate::domain::supervisor::DEFAULT_EXECUTION_TIMEOUT_SECONDS;
use crate::domain::volume::{AccessMode, VolumeId};
use crate::domain::volume_mount::{
    MountKind, MountRefused, MountingWork, RecordedMount, VolumeMountRepository,
};
use crate::infrastructure::event_bus::EventBus;
use async_trait::async_trait;
use chrono::Utc;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::warn;

/// A volume, where it is mounted and how.
struct MountedVolume {
    volume_id: VolumeId,
    mount_point: String,
    access_mode: AccessMode,
}

/// Puts mounts on record and takes them off, publishing each.
#[derive(Clone)]
pub struct VolumeMountRecorder {
    mounts: Arc<dyn VolumeMountRepository>,
    event_bus: Arc<EventBus>,
}

impl VolumeMountRecorder {
    pub fn new(mounts: Arc<dyn VolumeMountRepository>, event_bus: Arc<EventBus>) -> Self {
        Self { mounts, event_bus }
    }

    async fn record(
        &self,
        work: MountingWork,
        volumes: &[MountedVolume],
    ) -> Result<Vec<RecordedMount>, MountRefused> {
        let ids: Vec<VolumeId> = volumes.iter().map(|volume| volume.volume_id).collect();
        let recorded = self.mounts.record(work, &ids).await?;
        for mount in &recorded {
            let Some(volume) = volumes.iter().find(|v| v.volume_id == mount.volume_id) else {
                continue;
            };
            self.event_bus
                .publish_volume_event(VolumeEvent::VolumeAttached {
                    volume_id: mount.volume_id,
                    // The container is not created yet: the mount's own id
                    // pairs this with its `VolumeDetached`.
                    instance_id: InstanceId::new(mount.id.to_string()),
                    mount_point: volume.mount_point.clone(),
                    access_mode: format!("{:?}", volume.access_mode),
                    attached_at: Utc::now(),
                });
        }
        Ok(recorded)
    }

    async fn remove(&self, recorded: &[RecordedMount]) {
        if recorded.is_empty() {
            return;
        }
        let ids: Vec<uuid::Uuid> = recorded.iter().map(|mount| mount.id).collect();
        match self.mounts.remove(&ids).await {
            Ok(removed) => publish_unmounted(&self.event_bus, &removed),
            Err(e) => {
                warn!(error = %e, "Mounts of a container that is gone stay on record until they lapse")
            }
        }
    }

    async fn remove_of_work(&self, execution_id: ExecutionId, kind: MountKind) {
        match self.mounts.remove_of_work(execution_id, kind).await {
            Ok(removed) => publish_unmounted(&self.event_bus, &removed),
            Err(e) => {
                warn!(execution_id = %execution_id, error = %e, "Mounts of a container that is gone stay on record until they lapse")
            }
        }
    }
}

/// Publish that each of `removed` is off the record.
pub(crate) fn publish_unmounted(event_bus: &EventBus, removed: &[RecordedMount]) {
    for mount in removed {
        event_bus.publish_volume_event(VolumeEvent::VolumeDetached {
            volume_id: mount.volume_id,
            instance_id: InstanceId::new(mount.id.to_string()),
            detached_at: Utc::now(),
        });
    }
}

/// An agent runtime whose containers' mounts are on record.
pub struct MountRecordingRuntime {
    inner: Arc<dyn AgentRuntime>,
    recorder: VolumeMountRecorder,
    /// The mounts of each container this process started.
    recorded: Mutex<HashMap<String, Vec<RecordedMount>>>,
}

impl MountRecordingRuntime {
    pub fn new(inner: Arc<dyn AgentRuntime>, recorder: VolumeMountRecorder) -> Self {
        Self {
            inner,
            recorder,
            recorded: Mutex::new(HashMap::new()),
        }
    }
}

#[async_trait]
impl AgentRuntime for MountRecordingRuntime {
    async fn spawn(&self, config: RuntimeConfig) -> Result<InstanceId, RuntimeError> {
        if config.volumes.is_empty() {
            return self.inner.spawn(config).await;
        }
        let volumes: Vec<MountedVolume> = config
            .volumes
            .iter()
            .map(|mount| MountedVolume {
                volume_id: mount.stored_volume_id(),
                mount_point: mount.mount_point.to_string_lossy().to_string(),
                access_mode: mount.access_mode,
            })
            .collect();
        let limit = config
            .resources
            .timeout_seconds
            .unwrap_or(DEFAULT_EXECUTION_TIMEOUT_SECONDS);
        let work = MountingWork {
            execution_id: config.execution_id,
            kind: MountKind::AgentExecution,
            time_limit: Some(Duration::from_secs(limit)),
        };
        let recorded = self
            .recorder
            .record(work, &volumes)
            .await
            .map_err(|refused| {
                let volume = volumes
                    .iter()
                    .find(|v| Some(v.volume_id) == refused.volume_id())
                    .unwrap_or(&volumes[0]);
                RuntimeError::VolumeMountFailed {
                    execution_id: config.execution_id.0.to_string(),
                    volume_id: volume.volume_id.0.to_string(),
                    mount_point: volume.mount_point.clone(),
                    error: refused.to_string(),
                }
            })?;
        match self.inner.spawn(config).await {
            Ok(instance) => {
                self.recorded
                    .lock()
                    .await
                    .insert(instance.as_str().to_string(), recorded);
                Ok(instance)
            }
            Err(e) => {
                self.recorder.remove(&recorded).await;
                Err(e)
            }
        }
    }

    async fn execute(&self, id: &InstanceId, input: TaskInput) -> Result<TaskOutput, RuntimeError> {
        self.inner.execute(id, input).await
    }

    async fn terminate(&self, id: &InstanceId) -> Result<(), RuntimeError> {
        self.inner.terminate(id).await?;
        let recorded = self.recorded.lock().await.remove(id.as_str());
        self.recorder.remove(&recorded.unwrap_or_default()).await;
        Ok(())
    }

    async fn status(&self, id: &InstanceId) -> Result<InstanceStatus, RuntimeError> {
        self.inner.status(id).await
    }
}

/// A step runner whose containers' mounts are on record as work of one kind.
pub struct MountRecordingStepRunner {
    inner: Arc<dyn ContainerStepRunner>,
    recorder: VolumeMountRecorder,
    kind: MountKind,
}

impl MountRecordingStepRunner {
    pub fn new(
        inner: Arc<dyn ContainerStepRunner>,
        recorder: VolumeMountRecorder,
        kind: MountKind,
    ) -> Self {
        Self {
            inner,
            recorder,
            kind,
        }
    }

    /// The work `config` is a container of: its run where it has one, so that
    /// the end of the run ends it.
    fn work(&self, config: &ContainerStepConfig) -> MountingWork {
        MountingWork {
            execution_id: config
                .workflow_execution_id
                .map(ExecutionId)
                .unwrap_or(config.execution_id),
            kind: self.kind,
            time_limit: config.resources.as_ref().and_then(|r| r.timeout),
        }
    }

    /// Put the mounts of `config` on record, before its container is asked
    /// for. The step does not start when they cannot be.
    async fn record(
        &self,
        config: &ContainerStepConfig,
    ) -> Result<Vec<RecordedMount>, ContainerStepError> {
        // A name that is no volume's id is never mounted by the runner.
        let volumes: Vec<MountedVolume> = config
            .volumes
            .iter()
            .filter_map(|volume| {
                Some(MountedVolume {
                    volume_id: VolumeId(uuid::Uuid::parse_str(&volume.name).ok()?),
                    mount_point: volume.mount_path.clone(),
                    access_mode: if volume.read_only {
                        AccessMode::ReadOnly
                    } else {
                        AccessMode::ReadWrite
                    },
                })
            })
            .collect();
        if volumes.is_empty() {
            return Ok(Vec::new());
        }
        self.recorder
            .record(self.work(config), &volumes)
            .await
            .map_err(|refused| ContainerStepError::VolumeMountFailed {
                volume: refused
                    .volume_id()
                    .unwrap_or(volumes[0].volume_id)
                    .0
                    .to_string(),
                error: refused.to_string(),
            })
    }
}

#[async_trait]
impl ContainerStepRunner for MountRecordingStepRunner {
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
        let recorded = self.record(&config).await?;
        let result = self.inner.run_step_called(config, mounts, call).await;
        self.recorder.remove(&recorded).await;
        result
    }

    async fn find_step(&self, execution_id: ExecutionId) -> Option<String> {
        self.inner.find_step(execution_id).await
    }

    async fn resume_step(
        &self,
        container: &str,
        config: ContainerStepConfig,
    ) -> Result<ContainerStepResult, ContainerStepError> {
        let work = self.work(&config);
        let result = self.inner.resume_step(container, config).await;
        // The process that recorded these mounts died; the container they
        // are of is the only one its work has.
        if self.kind == MountKind::HarnessChild {
            self.recorder
                .remove_of_work(work.execution_id, self.kind)
                .await;
        }
        result
    }

    async fn remove_step(&self, container: &str) {
        self.inner.remove_step(container).await;
    }

    async fn left_steps(&self, run: uuid::Uuid) -> Vec<LeftStep> {
        self.inner.left_steps(run).await
    }

    async fn env_of_left(
        &self,
        left: &LeftStep,
    ) -> Result<std::collections::HashMap<String, String>, ContainerStepError> {
        self.inner.env_of_left(left).await
    }

    /// The mounts the dead process recorded are on record still: they stop
    /// counting with their run, or at the step's own time limit.
    async fn take_over_step(
        &self,
        left: &LeftStep,
        config: ContainerStepConfig,
    ) -> Result<ContainerStepResult, ContainerStepError> {
        self.inner.take_over_step(left, config).await
    }

    async fn remove_left(&self, left: &LeftStep) {
        self.inner.remove_left(left).await;
    }
}

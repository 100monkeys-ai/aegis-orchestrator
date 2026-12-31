// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The work that mounts a volume (BC-7; AEGIS ADR-032, Update of 2026-12-23).
//!
//! Each mount of a volume by an agent execution, a run's container step or a
//! harness child is a row, written before its container is created and removed
//! when the container is gone. While a row counts, the volume is not deleted.

use crate::domain::execution::ExecutionId;
use crate::domain::repository::RepositoryError;
use crate::domain::volume::{TenantId, VolumeId};
use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use std::time::Duration;

/// How long past its work's time limit a mount still counts: the container is
/// stopped at the limit, and is gone within this.
pub const MOUNT_GRACE: Duration = Duration::from_secs(600);

/// The kinds of work that mount a volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountKind {
    AgentExecution,
    ContainerStep,
    HarnessChild,
}

impl MountKind {
    /// Its name in the `volume_mounts` table.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AgentExecution => "agent_execution",
            Self::ContainerStep => "container_step",
            Self::HarnessChild => "harness_child",
        }
    }

    /// The kind `name` names, as [`Self::as_str`] writes it.
    pub fn from_name(name: &str) -> Option<Self> {
        [
            Self::AgentExecution,
            Self::ContainerStep,
            Self::HarnessChild,
        ]
        .into_iter()
        .find(|kind| kind.as_str() == name)
    }
}

impl std::fmt::Display for MountKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::AgentExecution => "agent execution",
            Self::ContainerStep => "container step",
            Self::HarnessChild => "harness child",
        })
    }
}

/// The work about to mount volumes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MountingWork {
    /// The execution, the harness child, or the run a step belongs to.
    pub execution_id: ExecutionId,
    pub kind: MountKind,
    /// The longest the work runs. `None` is work with no limit, whose mounts
    /// count until it has ended.
    pub time_limit: Option<Duration>,
}

/// One mount on record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordedMount {
    pub id: uuid::Uuid,
    pub volume_id: VolumeId,
}

/// Why work may not mount a volume.
#[derive(Debug, thiserror::Error)]
pub enum MountRefused {
    #[error("the volume is being deleted")]
    BeingDeleted(VolumeId),
    #[error("the volume does not exist")]
    Unknown(VolumeId),
    #[error("its mount could not be recorded: {0}")]
    NotRecorded(#[from] RepositoryError),
}

impl MountRefused {
    /// The volume refused, where one alone was.
    pub fn volume_id(&self) -> Option<VolumeId> {
        match self {
            Self::BeingDeleted(id) | Self::Unknown(id) => Some(*id),
            Self::NotRecorded(_) => None,
        }
    }
}

/// Work a volume is held by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeHolder {
    pub execution_id: ExecutionId,
    pub kind: MountKind,
    pub mounted_at: DateTime<Utc>,
    /// The tenant of the work; `None` when it is on no record (a git step).
    pub tenant_id: Option<TenantId>,
}

/// A delete refused because the volume is mounted. Its `Display` names no
/// execution: [`Self::told_to`] names those the caller may know of.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("volume {volume_id} is mounted by running work and was not deleted")]
pub struct VolumeHeld {
    pub volume_id: VolumeId,
    pub holders: Vec<VolumeHolder>,
}

impl VolumeHeld {
    /// The refusal as a caller of `tenant` reads it: each execution of that
    /// tenant with its kind and the time it mounted the volume, and only a
    /// count of any others.
    pub fn told_to(&self, tenant: &TenantId) -> String {
        let (own, others): (Vec<_>, Vec<_>) = self
            .holders
            .iter()
            .partition(|holder| holder.tenant_id.as_ref() == Some(tenant));
        let mut held_by: Vec<String> = own
            .iter()
            .map(|holder| {
                format!(
                    "{} {} (mounted at {})",
                    holder.kind,
                    holder.execution_id.0,
                    holder.mounted_at.to_rfc3339_opts(SecondsFormat::Secs, true)
                )
            })
            .collect();
        if !others.is_empty() {
            held_by.push(format!("{} not named here", others.len()));
        }
        format!("{self}; it is held by {}", held_by.join(", "))
    }
}

/// What a delete found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteStart {
    /// Nothing held the volume, and it is now marked as being deleted.
    Started,
    /// The volume is mounted. Nothing was changed.
    Held(VolumeHeld),
    /// The volume is deleted, being deleted, or was never there.
    Gone,
}

/// The mounts on record. A mount and a delete of one volume never both
/// succeed: each takes the volume's row first.
#[async_trait]
pub trait VolumeMountRepository: Send + Sync {
    /// Record `work` as mounting each of `volumes`: every one, or none.
    async fn record(
        &self,
        work: MountingWork,
        volumes: &[VolumeId],
    ) -> Result<Vec<RecordedMount>, MountRefused>;

    /// Remove the mounts `ids`, answering those that were there.
    async fn remove(&self, ids: &[uuid::Uuid]) -> Result<Vec<RecordedMount>, RepositoryError>;

    /// Remove every mount of the work `execution_id`: a process other than
    /// the one that recorded them saw it end.
    async fn remove_of_work(
        &self,
        execution_id: ExecutionId,
        kind: MountKind,
    ) -> Result<Vec<RecordedMount>, RepositoryError>;

    /// The work whose mounts of `volume_id` count, if any does. For a volume
    /// in deletion, which nothing mounts any more, a `None` stays true.
    async fn held(&self, volume_id: VolumeId) -> Result<Option<VolumeHeld>, RepositoryError>;

    /// Mark `volume_id` as being deleted, unless a mount of it counts.
    async fn start_delete(&self, volume_id: VolumeId) -> Result<DeleteStart, RepositoryError>;

    /// Remove the mounts that no longer count.
    async fn sweep(&self) -> Result<Vec<RecordedMount>, RepositoryError>;
}

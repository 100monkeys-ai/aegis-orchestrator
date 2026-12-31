// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The files a run made for a person stay theirs (AEGIS ADR-005 I8).
//!
//! A run works in a volume that is deleted after an hour or a day, and with it
//! went the file it had handed over: its card stayed in the conversation and
//! found nothing. So when a run completes, each file on its record is copied
//! into the `chat-attachments` volume of the person who started it, in the
//! run's tenant, at `made/<day>-<run>/<path>` ([`made_path`]). There it counts
//! against their storage, shows in their files, and is theirs to delete. The
//! run's own volume lives as long as before.
//!
//! The place follows from the run alone, so nothing is recorded: whoever looks
//! for a run's file, or deletes a conversation's files, computes it. Two runs
//! never share one, so a file handed over again changes no earlier one.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use uuid::Uuid;

use super::{
    max_file_size_for_tier, open_to, routed_path, FileOperationsError, FileOperationsService,
    RunFile, UploadPiece,
};
use crate::application::user_volume_service::{UserVolumeService, CHAT_ATTACHMENTS_VOLUME_NAME};
use crate::domain::execution::{Execution, ExecutionId, ProducedFile};
use crate::domain::fsal::FsalError;
use crate::domain::iam::{IdentityKind, ZaruTier};
use crate::domain::storage::{FileType, StorageError};
use crate::domain::tenant::TenantId;
use crate::domain::volume::{Volume, VolumeId, VolumeOwnership};

/// The folder of the `chat-attachments` volume that holds what runs made.
pub const MADE_FOLDER: &str = "made";

/// The largest file copied: the run's end waits for the copy. A larger one can
/// be fetched while the run's own volume lives.
const COPY_MAX_BYTES: u64 = 200 * 1024 * 1024;

/// The most bytes of a file in memory while it is copied (ITEM-480).
const COPY_PART_BYTES: u64 = 2 * 1024 * 1024;

/// How often a file is copied that changes meanwhile, before it is left.
const COPY_TRIES: usize = 3;

/// Where a file a run made can be fetched from.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "place", rename_all = "snake_case")]
pub enum FilePlace {
    /// In the person's own files, until they delete it.
    Kept { folder: String },
    /// In the run's own volume, which is deleted after `until`. `no_room`
    /// says that the person's storage does not hold the file.
    Temporary {
        until: Option<DateTime<Utc>>,
        no_room: bool,
    },
    /// Nowhere any more.
    Gone,
}

/// The folder what `execution` made is kept in, in the `chat-attachments`
/// volume of the person who started it.
pub fn made_folder(execution: &Execution) -> String {
    let id = execution.id.0.simple().to_string();
    let day = execution.started_at.format("%Y-%m-%d");
    format!("{MADE_FOLDER}/{day}-{}", &id[..8])
}

/// Where the file `execution` made at `path` in its container is kept.
/// `None` for one outside `/workspace`.
pub fn made_path(execution: &Execution, path: &str) -> Option<String> {
    let below = path.strip_prefix("/workspace/")?;
    Some(format!("{}/{below}", made_folder(execution)))
}

/// Keeps the files a completed run made, before its end is told: a workflow's
/// workspace may be deleted from then on.
#[async_trait]
pub trait KeepsMadeFiles: Send + Sync {
    async fn keep(&self, execution: &Execution);
}

/// Copies them to the person's own files.
pub struct MadeFiles {
    pub files: Arc<FileOperationsService>,
    pub volumes: Arc<UserVolumeService>,
}

#[async_trait]
impl KeepsMadeFiles for MadeFiles {
    /// Copy each file on the record of `execution`. One that cannot be copied
    /// is logged, and stays where the run left it for as long as that lives.
    async fn keep(&self, execution: &Execution) {
        let Some(owner) = execution.initiating_user_sub.as_deref() else {
            return;
        };
        for file in execution.produced_files() {
            if let Err(e) = self.keep_file(execution, owner, file).await {
                tracing::warn!(
                    execution_id = %execution.id,
                    size_bytes = file.size_bytes,
                    error = %e,
                    "a file a run made was not copied to the person's own files"
                );
            }
        }
    }
}

impl MadeFiles {
    async fn keep_file(
        &self,
        execution: &Execution,
        owner: &str,
        file: &ProducedFile,
    ) -> anyhow::Result<()> {
        let tenant_id = &execution.tenant_id;
        let Some(path) = made_path(execution, &file.path) else {
            return Ok(());
        };
        if self.files.is_on_a_persistent_volume(file).await? {
            return Ok(());
        }
        anyhow::ensure!(file.size_bytes <= COPY_MAX_BYTES, "it is too large to copy");
        let kept = self.files.kept_file(execution, Some(owner), &file.path);
        if matches!(kept.await, Ok(Some(_))) {
            return Ok(());
        }
        // Before the person gets a volume for a file that is not there.
        self.files.open_made_file(execution, owner, file).await?;

        let tier = match &execution.initiating_user_kind {
            Some(IdentityKind::ConsumerUser { zaru_tier, .. }) => zaru_tier.clone(),
            _ => ZaruTier::Free,
        };
        let volume_id = self
            .volumes
            .find_or_provision_chat_attachments(tenant_id, owner, &tier)
            .await?;
        for _ in 0..COPY_TRIES {
            let source = self.files.open_made_file(execution, owner, file).await?;
            anyhow::ensure!(
                source.size_bytes <= COPY_MAX_BYTES,
                "it is too large to copy"
            );
            if source.size_bytes == 0 {
                // A piece holds at least one byte.
                self.files
                    .write_file_for_tier(&volume_id, tenant_id, owner, &path, &[], &tier)
                    .await?;
                return Ok(());
            }
            let copy = OneCopy {
                execution,
                owner,
                file,
                volume_id,
                path: &path,
                id: Uuid::new_v4(),
                max_file_size: max_file_size_for_tier(&tier),
            };
            let copied = self.copy(&copy, &source).await;
            if !matches!(copied, Ok(true)) {
                // What has arrived counts against the person's storage.
                let _ = self
                    .files
                    .abandon_upload(&volume_id, tenant_id, owner, &path, copy.id)
                    .await;
            }
            if copied? {
                return Ok(());
            }
        }
        anyhow::bail!("it changed each time it was copied")
    }

    /// Copy `source` a part at a time, as an upload in pieces: nothing is in
    /// its place before the last part is. `false` when the file has changed
    /// meanwhile; then the last part was not written.
    async fn copy(&self, copy: &OneCopy<'_>, source: &RunFile) -> anyhow::Result<bool> {
        let mut offset = 0;
        while offset < source.size_bytes {
            let length = (source.size_bytes - offset).min(COPY_PART_BYTES);
            let part = self.files.read_run_part(source, offset, length).await?;
            if offset + length == source.size_bytes {
                let now = self
                    .files
                    .open_made_file(copy.execution, copy.owner, copy.file)
                    .await?;
                if (now.size_bytes, now.modified) != (source.size_bytes, source.modified) {
                    return Ok(false);
                }
            }
            let piece = UploadPiece {
                upload_id: copy.id,
                path: copy.path,
                offset,
                total: source.size_bytes,
                data: &part,
            };
            self.files
                .write_piece(
                    &copy.volume_id,
                    &copy.execution.tenant_id,
                    copy.owner,
                    &piece,
                    copy.max_file_size,
                )
                .await?;
            offset += length;
        }
        Ok(true)
    }
}

/// One try to copy `file` to `path` in the person's volume.
struct OneCopy<'a> {
    execution: &'a Execution,
    owner: &'a str,
    file: &'a ProducedFile,
    volume_id: VolumeId,
    path: &'a str,
    /// What its parts are gathered under.
    id: Uuid,
    max_file_size: u64,
}

fn is_missing(e: &FsalError) -> bool {
    matches!(
        e,
        FsalError::Storage(StorageError::FileNotFound(_) | StorageError::NotFound(_))
    )
}

impl FileOperationsService {
    /// Where the file `execution_id` made at `path`, relative to its
    /// `/workspace`, can be fetched from by `person`. An execution of another
    /// tenant is not found, as a missing one is.
    pub async fn place_of_made_file(
        &self,
        execution_id: ExecutionId,
        tenant_id: &TenantId,
        person: Option<&str>,
        path: &str,
    ) -> Result<FilePlace, FileOperationsError> {
        let execution = self
            .executions
            .find_by_id_for_tenant(tenant_id, execution_id)
            .await
            .map_err(|e| FileOperationsError::Repository(e.to_string()))?
            .ok_or_else(|| FileOperationsError::NotFound(format!("execution {execution_id}")))?;
        let sanitized = self.sanitize(path)?;
        let container_path = format!("/workspace{sanitized}");
        if self
            .kept_file(&execution, person, &container_path)
            .await?
            .is_some()
        {
            return Ok(FilePlace::Kept {
                folder: format!("{CHAT_ATTACHMENTS_VOLUME_NAME}/{}", made_folder(&execution)),
            });
        }

        let recorded = execution
            .produced_files()
            .iter()
            .find(|file| file.path == container_path)
            .and_then(|file| Some((file.volume_id?, file.path_in_volume.clone()?)));
        let (volume_id, path_in_volume) = match recorded {
            Some(recorded) => recorded,
            None => match self.workspace_volume(&execution, tenant_id).await? {
                Some(volume_id) => (volume_id, sanitized),
                None => return Ok(FilePlace::Gone),
            },
        };
        let volume = self
            .fsal
            .volume_repository()
            .find_by_id(volume_id)
            .await
            .map_err(|e| FileOperationsError::Repository(e.to_string()))?;
        let Some(volume) =
            volume.filter(|volume| &volume.tenant_id == tenant_id && open_to(volume, person))
        else {
            return Ok(FilePlace::Gone);
        };
        let attributes = self
            .fsal
            .getattr(
                execution.id,
                volume_id,
                &path_in_volume,
                execution.container_uid,
                execution.container_gid,
                execution.input.workflow_execution_id,
            )
            .await;
        match attributes {
            Ok(attrs) if attrs.file_type == FileType::File => Ok(FilePlace::Temporary {
                until: volume.expires_at,
                no_room: self.has_no_room(&execution, person, attrs.size).await?,
            }),
            Ok(_) => Ok(FilePlace::Gone),
            Err(e) => match FileOperationsError::from(e) {
                FileOperationsError::NotFound(_) | FileOperationsError::Unauthorized => {
                    Ok(FilePlace::Gone)
                }
                other => Err(other),
            },
        }
    }

    /// The `file` on the record of `execution`, where the run left it, for the
    /// person who started the run.
    async fn open_made_file(
        &self,
        execution: &Execution,
        owner: &str,
        file: &ProducedFile,
    ) -> Result<RunFile, FileOperationsError> {
        let tenant_id = &execution.tenant_id;
        let (volume_id, path) = match (file.volume_id, &file.path_in_volume) {
            (Some(volume_id), Some(path)) => (volume_id, path.clone()),
            _ => {
                let path = file.path.strip_prefix("/workspace").unwrap_or(&file.path);
                let volume_id = self.workspace_volume(execution, tenant_id).await?;
                let volume_id = volume_id.ok_or_else(|| {
                    FileOperationsError::NotFound(format!(
                        "no workspace volume for execution {}",
                        execution.id.0
                    ))
                })?;
                (volume_id, self.sanitize(path)?)
            }
        };
        self.open_run_file(execution, tenant_id, Some(owner), volume_id, &path)
            .await
    }

    /// The kept copy of the file `execution` made at `path` in its container:
    /// the volume, whose it is, and the path in it. `None` for anybody but
    /// that person, and for an empty copy of a file that was not empty: it was
    /// stopped when its file had just been created (ITEM-468).
    pub(super) async fn kept_file(
        &self,
        execution: &Execution,
        person: Option<&str>,
        path: &str,
    ) -> Result<Option<(Volume, String, String)>, FileOperationsError> {
        let Some(kept) = made_path(execution, path) else {
            return Ok(None);
        };
        let Some((volume, owner)) = self.chat_attachments_of(execution, person).await? else {
            return Ok(None);
        };
        match self.fsal.getattr_for_user(&volume, &kept).await {
            Ok(attrs) if attrs.file_type == FileType::File => {
                let cut_off = attrs.size == 0
                    && execution
                        .produced_files()
                        .iter()
                        .any(|file| file.path == path && file.size_bytes > 0);
                Ok((!cut_off).then_some((volume, owner, kept)))
            }
            Ok(_) => Ok(None),
            Err(e) if is_missing(&e) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// The `chat-attachments` volume of the person who started `execution`,
    /// in its tenant, and that person. `None` when `person`, who asks, is
    /// anybody else: what it holds is that person's alone.
    async fn chat_attachments_of(
        &self,
        execution: &Execution,
        person: Option<&str>,
    ) -> Result<Option<(Volume, String)>, FileOperationsError> {
        let Some(owner) = &execution.initiating_user_sub else {
            return Ok(None);
        };
        if person != Some(owner.as_str()) {
            return Ok(None);
        }
        let volumes = self
            .fsal
            .volume_repository()
            .find_by_owner(&execution.tenant_id, owner)
            .await
            .map_err(|e| FileOperationsError::Repository(e.to_string()))?;
        Ok(volumes
            .into_iter()
            .find(|volume| volume.name == CHAT_ATTACHMENTS_VOLUME_NAME)
            .map(|volume| (volume, owner.clone())))
    }

    /// Whether the person's storage refuses `size` more bytes. Nothing is
    /// written. Told to that person alone.
    async fn has_no_room(
        &self,
        execution: &Execution,
        person: Option<&str>,
        size: u64,
    ) -> Result<bool, FileOperationsError> {
        let Some((volume, _)) = self.chat_attachments_of(execution, person).await? else {
            return Ok(false);
        };
        // A look, not a write: it neither counts nor records a refusal.
        let used = self
            .fsal
            .storage_provider()
            .get_usage(&routed_path(&volume, ""))
            .await;
        Ok(used.is_ok_and(|used| used.saturating_add(size) > volume.size_limit_bytes))
    }

    /// Whether `file` lies on a volume that is not deleted by itself.
    async fn is_on_a_persistent_volume(
        &self,
        file: &ProducedFile,
    ) -> Result<bool, FileOperationsError> {
        let Some(volume_id) = file.volume_id else {
            return Ok(false);
        };
        let volume = self
            .fsal
            .volume_repository()
            .find_by_id(volume_id)
            .await
            .map_err(|e| FileOperationsError::Repository(e.to_string()))?;
        Ok(volume.is_some_and(|v| matches!(v.ownership, VolumeOwnership::Persistent { .. })))
    }
}

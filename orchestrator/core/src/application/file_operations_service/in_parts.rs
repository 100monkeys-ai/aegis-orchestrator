// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A run's file, or a file of a volume the caller names, opened once and read
//! a part at a time (AEGIS ADR-108 D3; aegis-architecture ITEM-27).
//!
//! The route `GET /v1/executions/:id/files/*path` answers a `Range` with the
//! part it names and sends a whole file part after part, so a file is never
//! whole in memory. `aegis.execution.file` opens a file for its size and its
//! type, and reads only one it hands on as text.

use super::{
    guess_content_type, open_to, FileContent, FileOperationsError, FileOperationsService,
    OpenedFile, RunFile,
};
use crate::domain::execution::ExecutionId;
use crate::domain::storage::{FileType, OpenMode, StorageError};
use crate::domain::tenant::TenantId;
use crate::domain::volume::{VolumeId, VolumeStatus};

/// The most bytes of a run's file the files route reads from storage at once.
pub const RUN_FILE_PART_BYTES: u64 = 8 * 1024 * 1024;

/// A file opened to be read in parts
/// ([`FileOperationsService::read_run_file_part`]): its size as the storage
/// stat gave it, and its type by its extension.
#[derive(Debug, Clone)]
pub struct OpenedRunFile {
    place: Place,
    pub size_bytes: u64,
    pub content_type: String,
}

impl OpenedRunFile {
    /// `file`, where a run left it, asked for as `requested`.
    fn of_run(file: RunFile, requested: &str) -> Self {
        Self {
            size_bytes: file.size_bytes,
            content_type: guess_content_type(requested),
            place: Place::Run(file),
        }
    }
}

/// Where an opened file is read from.
#[derive(Debug, Clone)]
enum Place {
    /// Where the run left it, read as the run.
    Run(RunFile),
    /// The copy kept in its starter's own files, read as that person.
    Kept {
        file: Box<OpenedFile>,
        owner: String,
    },
    /// A volume the caller named.
    Volume(InVolume),
}

/// A file of a volume the caller named.
#[derive(Debug, Clone)]
struct InVolume {
    volume_id: VolumeId,
    /// The caller's path.
    path: String,
    /// The path storage has it at.
    routed: String,
}

impl InVolume {
    /// The answer for a file that is not there.
    fn no_file(&self) -> FileOperationsError {
        FileOperationsError::NotFound(format!(
            "no file {} in volume {}",
            self.path, self.volume_id.0
        ))
    }
}

impl FileOperationsService {
    /// Open a file of an execution post-mortem: the route
    /// `GET /v1/executions/:id/files/*path` and `aegis.execution.file`
    /// (AEGIS ADR-005 I8, choices P2 and P3).
    ///
    /// `path` is relative to the container's `/workspace` (the route and the
    /// tool strip that prefix). The execution is loaded for `tenant_id`.
    /// A path its record lists among its produced files is read from the
    /// volume and the path the supervisor read it at; any other path is read
    /// from the volume mounted at `/workspace`: the workflow's workspace when
    /// the execution is a workflow step, otherwise the execution's volume the
    /// agent's current manifest mounts there. Reads go through the FSAL as
    /// the execution, then as its workflow execution when refused. Another
    /// tenant's execution, a missing execution, a missing volume and another
    /// tenant's volume are all answered as not found, never telling which.
    ///
    /// `person` is the caller. The copy kept in the starter's own files, and
    /// a file on a person's persistent volume, are read for that person alone
    /// (DEC-79 CLAUSE-722; aegis-architecture ITEM-330).
    pub async fn open_file_for_execution(
        &self,
        execution_id: ExecutionId,
        tenant_id: &TenantId,
        person: Option<&str>,
        path: &str,
    ) -> Result<OpenedRunFile, FileOperationsError> {
        let no_workspace = || {
            FileOperationsError::NotFound(format!(
                "no workspace volume for execution {}",
                execution_id.0
            ))
        };
        let execution = self
            .executions
            .find_by_id_for_tenant(tenant_id, execution_id)
            .await
            .map_err(|e| FileOperationsError::Repository(e.to_string()))?
            .ok_or_else(no_workspace)?;

        let sanitized = self.sanitize(path)?;
        let container_path = if sanitized == "/" {
            "/workspace".to_string()
        } else {
            format!("/workspace{sanitized}")
        };

        let recorded = execution
            .produced_files()
            .iter()
            .find(|file| file.path == container_path)
            .and_then(|file| Some((file.volume_id?, file.path_in_volume.clone()?)));
        if let Some((volume_id, path_in_volume)) = recorded {
            let no_file = || {
                FileOperationsError::NotFound(format!(
                    "no file {container_path} in execution {}",
                    execution_id.0
                ))
            };
            // The copy in the person's own files is what was handed over, and
            // stays when the run's volume is deleted.
            if let Ok(Some((volume, owner, kept))) =
                self.kept_file(&execution, person, &container_path).await
            {
                let file = self.open_file(&volume.id, tenant_id, &owner, &kept).await?;
                return Ok(OpenedRunFile {
                    size_bytes: file.size_bytes,
                    content_type: file.content_type.clone(),
                    place: Place::Kept {
                        file: Box::new(file),
                        owner,
                    },
                });
            }
            return self
                .open_run_file(&execution, tenant_id, person, volume_id, &path_in_volume)
                .await
                .map(|file| OpenedRunFile::of_run(file, path))
                .map_err(|error| match error {
                    FileOperationsError::NotFound(_) | FileOperationsError::Unauthorized => {
                        no_file()
                    }
                    other => other,
                });
        }

        let volume_id = self
            .workspace_volume(&execution, tenant_id)
            .await?
            .ok_or_else(no_workspace)?;
        self.open_run_file(&execution, tenant_id, person, volume_id, &sanitized)
            .await
            .map(|file| OpenedRunFile::of_run(file, path))
            .map_err(|error| match error {
                FileOperationsError::Unauthorized => no_workspace(),
                other => other,
            })
    }

    /// Open `path` in the volume `volume_id` of the caller's tenant: the
    /// route `GET /v1/executions/:id/files/*path?volume_id=<id>` and
    /// `aegis.execution.file` with `volume_id`. Who is answered, and how a
    /// volume or a file that is not theirs is, stands at
    /// [`Self::read_file_in_volume_for_tenant`].
    pub async fn open_file_in_volume_for_tenant(
        &self,
        volume_id: &VolumeId,
        tenant_id: &TenantId,
        person: Option<&str>,
        path: &str,
    ) -> Result<OpenedRunFile, FileOperationsError> {
        let no_file =
            || FileOperationsError::NotFound(format!("no file {path} in volume {}", volume_id.0));
        let volume = self
            .fsal
            .volume_repository()
            .find_by_id(*volume_id)
            .await
            .map_err(|e| FileOperationsError::Repository(e.to_string()))?
            .ok_or_else(no_file)?;
        // A run's volume is detached once the run ends and keeps its files
        // until its expiry; one being made, deleted or failed has none.
        if &volume.tenant_id != tenant_id
            || !open_to(&volume, person)
            || !matches!(
                volume.status,
                VolumeStatus::Available | VolumeStatus::Attached | VolumeStatus::Detached
            )
        {
            return Err(no_file());
        }
        let routed = self.sanitize_and_resolve(path, &volume)?;

        let storage = self.fsal.storage_provider();
        let attrs = storage.stat(&routed).await.map_err(|e| match e {
            StorageError::FileNotFound(_) | StorageError::NotFound(_) => no_file(),
            other => FileOperationsError::Fsal(other.to_string()),
        })?;
        if attrs.file_type != FileType::File {
            return Err(no_file());
        }
        Ok(OpenedRunFile {
            size_bytes: attrs.size,
            content_type: guess_content_type(path),
            place: Place::Volume(InVolume {
                volume_id: *volume_id,
                path: path.to_string(),
                routed,
            }),
        })
    }

    /// The `length` bytes of `file` at `offset`, which end within the file.
    /// Fewer are an error, never a shorter answer: the file has changed since
    /// it was opened.
    pub async fn read_run_file_part(
        &self,
        file: &OpenedRunFile,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>, FileOperationsError> {
        if offset.saturating_add(length) > file.size_bytes {
            return Err(FileOperationsError::Fsal(format!(
                "a part of {length} bytes at {offset} ends past the file's {} bytes",
                file.size_bytes
            )));
        }
        match &file.place {
            Place::Run(run) => self.read_as_its_run(run, offset, length).await,
            Place::Kept { file, owner } => self.read_span(file, owner, offset, length).await,
            Place::Volume(place) => self.read_in_named_volume(place, offset, length).await,
        }
    }

    /// `file` whole, for a caller that hands its content on.
    pub async fn read_whole(
        &self,
        file: &OpenedRunFile,
    ) -> Result<FileContent, FileOperationsError> {
        Ok(FileContent {
            data: self.read_run_file_part(file, 0, file.size_bytes).await?,
            content_type: file.content_type.clone(),
            size_bytes: file.size_bytes,
        })
    }

    /// A part of a file where its run left it. A read that is refused is
    /// answered as a file that is not there, as the opening is.
    async fn read_as_its_run(
        &self,
        run: &RunFile,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>, FileOperationsError> {
        match self.read_run_part(run, offset, length).await {
            Err(FileOperationsError::Unauthorized) => {
                Err(FileOperationsError::NotFound(run.path.clone()))
            }
            other => other,
        }
    }

    /// A part of a file of the volume the caller named.
    async fn read_in_named_volume(
        &self,
        place: &InVolume,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>, FileOperationsError> {
        let bytes = usize::try_from(length).map_err(|_| FileOperationsError::FileTooLarge)?;
        let storage = self.fsal.storage_provider();
        let handle = storage
            .open_file(&place.routed, OpenMode::ReadOnly)
            .await
            .map_err(|e| match e {
                StorageError::FileNotFound(_) | StorageError::NotFound(_) => place.no_file(),
                other => FileOperationsError::Fsal(other.to_string()),
            })?;
        let read = storage.read_at(&handle, offset, bytes).await;
        let _ = storage.close_file(&handle).await;
        let data = read.map_err(|e| FileOperationsError::Fsal(e.to_string()))?;
        if data.len() as u64 != length {
            return Err(FileOperationsError::Fsal(format!(
                "{} changed while it was read: {} bytes of {length} at {offset}",
                place.path,
                data.len()
            )));
        }
        Ok(data)
    }
}

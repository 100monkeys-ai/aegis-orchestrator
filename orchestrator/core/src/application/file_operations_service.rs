// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # File Operations Service (Gap 079-8)
//!
//! Mediates REST-facing file operations against user-owned persistent volumes.
//! Authorization uses `AegisFSAL::authorize_for_user`; path sanitization reuses
//! the domain `PathSanitizer`. A write is admitted by the FSAL against the
//! volume's quota and counted in its usage (`AegisFSAL::admit_user_write`,
//! AEGIS ADR-079 SD2 and clause 8), and a delete or move drops the volume's
//! count, so the quota holds for a person's writes as for an execution's.

use std::sync::Arc;

use chrono::{DateTime, TimeZone, Utc};

use crate::domain::fsal::{AegisFSAL, FsalError};
use crate::domain::path_sanitizer::PathSanitizer;
use crate::domain::repository::{AgentRepository, ExecutionRepository};
use crate::domain::storage::{FileType, OpenMode, StorageError};
use crate::domain::tenant::TenantId;
use crate::domain::volume::VolumeId;

mod pieces;

pub use pieces::{OpenedFile, UploadPiece, UploadPieceError, UPLOAD_PIECE_MAX_BYTES};

mod uploads;

use uploads::UploadPlaces;
pub use uploads::{FileUpload, PieceUpload, UploadError, UPLOAD_PART_BYTES};

// ============================================================================
// Value types
// ============================================================================

#[derive(Debug, serde::Serialize)]
pub struct DirEntry {
    pub name: String,
    pub is_dir: bool,
    pub size_bytes: u64,
    pub modified_at: Option<DateTime<Utc>>,
}

#[derive(Debug)]
pub struct FileContent {
    pub data: Vec<u8>,
    pub content_type: String,
    /// The file's size as its storage stat gave it: the route's
    /// `Content-Length` (AEGIS ADR-005 I8).
    pub size_bytes: u64,
}

#[derive(Debug, serde::Serialize)]
pub struct FileAttributes {
    pub name: String,
    pub is_dir: bool,
    pub size_bytes: u64,
    pub created_at: Option<DateTime<Utc>>,
    pub modified_at: Option<DateTime<Utc>>,
}

/// File metadata for an attachment-shaped stat (ADR-113).
///
/// Returned by [`FileOperationsService::stat_attachment_for_user`] to back
/// the CLI's `--attachment <volume_id:path>` shorthand: the CLI issues this
/// stat per shorthand flag and constructs a full `AttachmentRef` from the
/// result. The fields mirror `AttachmentRef` minus `volume_id` / `path`,
/// which the caller already holds.
#[derive(Debug, serde::Serialize)]
pub struct AttachmentStat {
    pub name: String,
    pub mime_type: String,
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

// ============================================================================
// Errors
// ============================================================================

#[derive(Debug, thiserror::Error)]
pub enum FileOperationsError {
    #[error("invalid path: {0}")]
    InvalidPath(String),
    #[error("unauthorized")]
    Unauthorized,
    #[error("file size exceeds limit")]
    FileTooLarge,
    #[error("not found: {0}")]
    NotFound(String),
    /// The caller's path is a file where a directory was asked for: a file
    /// listed as a directory. Carries the caller's path, never the routed one.
    #[error("not a directory: {0}")]
    NotADirectory(String),
    /// The caller's path is a directory where a file was asked for: a
    /// directory read or written as a file. Carries the caller's path, never
    /// the routed one.
    #[error("is a directory: {0}")]
    IsDirectory(String),
    /// The folder at the caller's path holds more than one listing may. It is
    /// refused, never listed in part. Carries the caller's path, never the
    /// routed one.
    #[error(
        "the folder {path} holds more than {limit} files and folders, too many to list: delete some of them, or move them into several folders"
    )]
    FolderTooLong { path: String, limit: usize },
    /// The write would take the volume past its quota (AEGIS ADR-079 SD2 and
    /// SD5; aegis-architecture ITEM-87): the caller's own limit, not a
    /// failure. Its text names byte counts only.
    #[error(
        "volume quota exceeded: requested {requested_bytes} bytes, available {available_bytes} bytes"
    )]
    QuotaExceeded {
        requested_bytes: u64,
        available_bytes: u64,
    },
    /// The volume's usage could not be read, so a write held to its quota is
    /// refused, never admitted against a usage read as zero (ADR-079 clause
    /// 8). Its text is the sentence; the cause it carries is for the
    /// server's log, never an answer.
    #[error("{}", crate::domain::storage::USAGE_UNREADABLE)]
    UsageUnreadable(String),
    /// A storage failure. Its text is the storage error's own and may name a
    /// storage root, a routed path or a filer URL: it is for the server's log,
    /// never an answer.
    #[error("fsal error: {0}")]
    Fsal(String),
    #[error("repository error: {0}")]
    Repository(String),
}

/// Why [`FileOperationsService::move_path`] moved nothing.
#[derive(Debug, thiserror::Error)]
pub enum MovePathError {
    /// Something is at the target, and the call did not say to replace it or
    /// it is a folder. Carries the caller's path, never the routed one.
    #[error("already exists: {0}")]
    Taken(String),
    #[error(transparent)]
    File(#[from] FileOperationsError),
}

impl From<FsalError> for FileOperationsError {
    fn from(e: FsalError) -> Self {
        match e {
            FsalError::VolumeNotFound(_) => FileOperationsError::NotFound(e.to_string()),
            FsalError::UnauthorizedAccess { .. } => FileOperationsError::Unauthorized,
            FsalError::PathSanitization(inner) => {
                FileOperationsError::InvalidPath(inner.to_string())
            }
            FsalError::Storage(StorageError::FileNotFound(p)) => FileOperationsError::NotFound(p),
            FsalError::Storage(StorageError::NotFound(p)) => FileOperationsError::NotFound(p),
            FsalError::QuotaExceeded {
                requested_bytes,
                available_bytes,
            } => FileOperationsError::QuotaExceeded {
                requested_bytes,
                available_bytes,
            },
            FsalError::Storage(StorageError::UsageUnreadable(cause)) => {
                FileOperationsError::UsageUnreadable(cause)
            }
            _ => FileOperationsError::Fsal(e.to_string()),
        }
    }
}

// ============================================================================
// Service
// ============================================================================

mod folder_zip;

use folder_zip::FolderZips;
pub use folder_zip::{FolderZip, FolderZipError};

/// What a call expected at the caller's path. It decides how a storage
/// failure there is answered: from the kind of the entry storage holds, read
/// by `stat`, never from the storage error's text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expected {
    /// An existing directory: a listing.
    Directory,
    /// An existing file: a read.
    File,
    /// A file that may not exist yet: a write.
    NewFile,
    /// A directory that may not exist yet: a mkdir.
    NewDirectory,
    /// An existing entry of either kind: a delete, a move's source.
    Existing,
}

pub struct FileOperationsService {
    fsal: Arc<AegisFSAL>,
    path_sanitizer: PathSanitizer,
    /// The execution records an execution's file is read through: its
    /// tenant, its produced files and its workspace (AEGIS ADR-005 I8).
    executions: Arc<dyn ExecutionRepository>,
    /// The agents whose manifest names the volume an execution mounted at
    /// `/workspace` (I8, P2).
    agents: Arc<dyn AgentRepository>,
    /// The folder ZIPs being made on this core.
    zips: Arc<FolderZips>,
    /// The uploads that run on this core.
    uploads: UploadPlaces,
}

impl FileOperationsService {
    pub fn new(
        fsal: Arc<AegisFSAL>,
        executions: Arc<dyn ExecutionRepository>,
        agents: Arc<dyn AgentRepository>,
    ) -> Self {
        Self {
            fsal,
            path_sanitizer: PathSanitizer::new(),
            executions,
            agents,
            zips: Arc::default(),
            uploads: UploadPlaces::default(),
        }
    }

    fn sanitize(&self, path: &str) -> Result<String, FileOperationsError> {
        let canonical = self
            .path_sanitizer
            .canonicalize(path, Some("/"))
            .map_err(|e| FileOperationsError::InvalidPath(e.to_string()))?;
        Ok(canonical.to_string_lossy().into_owned())
    }

    fn sanitize_and_resolve(
        &self,
        path: &str,
        volume: &crate::domain::volume::Volume,
    ) -> Result<String, FileOperationsError> {
        let canonical_str = self.sanitize(path)?;
        let routed = routed_path(volume, &canonical_str);
        // Defence in depth (ITEM-1516): the routed path, read as a URL parser
        // or a filesystem reads it, is still under the volume's own root.
        if !stays_under(&routed, &routed_path(volume, "")) {
            tracing::warn!(
                path = %path.escape_debug(),
                "Volume path resolves outside the volume"
            );
            return Err(FileOperationsError::InvalidPath(path.to_string()));
        }
        Ok(routed)
    }

    /// The answer for `error`, a storage failure at the caller's `requested`
    /// path in `volume`. A missing path is `NotFound(requested)`; a path of
    /// the wrong kind for what was `expected` is `NotADirectory(requested)`
    /// or `IsDirectory(requested)`, the kind read from storage's entry by a
    /// stat through the FSAL (ADR-079 SD2; DEC-79 CLAUSE-722); anything else
    /// is `Fsal` with the storage error's text, for the server's log only.
    /// No answer but `Fsal` carries a storage root, a routed path or a filer
    /// URL.
    async fn storage_failure(
        &self,
        requested: &str,
        volume: &crate::domain::volume::Volume,
        expected: Expected,
        error: StorageError,
    ) -> FileOperationsError {
        let creates = matches!(expected, Expected::NewFile | Expected::NewDirectory);
        match &error {
            StorageError::FileNotFound(_) | StorageError::NotFound(_) if !creates => {
                return FileOperationsError::NotFound(requested.to_string());
            }
            StorageError::IsDirectory(_) => {
                return FileOperationsError::IsDirectory(requested.to_string());
            }
            StorageError::TooManyEntries(limit) => {
                return FileOperationsError::FolderTooLong {
                    path: requested.to_string(),
                    limit: *limit,
                };
            }
            _ => {}
        }
        match self.fsal.getattr_for_user(volume, requested).await {
            Ok(attrs) => match (expected, attrs.file_type) {
                (Expected::Directory | Expected::NewDirectory, FileType::File) => {
                    FileOperationsError::NotADirectory(requested.to_string())
                }
                (Expected::File | Expected::NewFile, FileType::Directory) => {
                    FileOperationsError::IsDirectory(requested.to_string())
                }
                _ => FileOperationsError::Fsal(error.to_string()),
            },
            Err(FsalError::Storage(StorageError::FileNotFound(_) | StorageError::NotFound(_)))
                if !creates =>
            {
                FileOperationsError::NotFound(requested.to_string())
            }
            Err(_) => FileOperationsError::Fsal(error.to_string()),
        }
    }

    /// The answer for `error`, an FSAL failure of a person's operation at
    /// the caller's `requested` path in `volume`: a storage failure is
    /// answered by [`Self::storage_failure`], any other as the FSAL's own.
    async fn fsal_failure(
        &self,
        requested: &str,
        volume: &crate::domain::volume::Volume,
        expected: Expected,
        error: FsalError,
    ) -> FileOperationsError {
        match error {
            FsalError::Storage(error) => {
                self.storage_failure(requested, volume, expected, error)
                    .await
            }
            other => other.into(),
        }
    }

    pub async fn list_directory(
        &self,
        volume_id: &VolumeId,
        tenant_id: &TenantId,
        owner: &str,
        path: &str,
    ) -> Result<Vec<DirEntry>, FileOperationsError> {
        let volume = self
            .fsal
            .authorize_for_user(tenant_id, owner, volume_id)
            .await?;
        self.sanitize_and_resolve(path, &volume)?;

        // The entry's kind decides a listing of a file, before anything is
        // listed: a provider's listing of a file fails in its own way (the
        // SeaweedFS filer answers the file's content), or, for a file that
        // is itself JSON, may decode as an empty listing. Both go through
        // the FSAL (ADR-079 SD2; ITEM-177).
        match self.fsal.getattr_for_user(&volume, path).await {
            Ok(attrs) if attrs.file_type == FileType::File => {
                return Err(FileOperationsError::NotADirectory(path.to_string()));
            }
            Ok(_) => {}
            Err(e) => {
                return Err(self
                    .fsal_failure(path, &volume, Expected::Directory, e)
                    .await);
            }
        }

        let entries = match self.fsal.readdir_for_user(&volume, owner, path).await {
            Ok(entries) => entries,
            Err(e) => {
                return Err(self
                    .fsal_failure(path, &volume, Expected::Directory, e)
                    .await)
            }
        };

        let result = entries
            .into_iter()
            .map(|e| DirEntry {
                name: e.name,
                is_dir: e.file_type == FileType::Directory,
                size_bytes: 0,
                modified_at: None,
            })
            .collect();
        Ok(result)
    }

    pub async fn read_file(
        &self,
        volume_id: &VolumeId,
        tenant_id: &TenantId,
        owner: &str,
        path: &str,
    ) -> Result<FileContent, FileOperationsError> {
        let volume = self
            .fsal
            .authorize_for_user(tenant_id, owner, volume_id)
            .await?;
        self.sanitize_and_resolve(path, &volume)?;

        // The entry's kind decides a read of a directory, before it is
        // opened: a provider may open a directory and read its listing as
        // the file's content. Both go through the FSAL (ADR-079 SD2;
        // ITEM-177).
        let attrs = match self.fsal.getattr_for_user(&volume, path).await {
            Ok(attrs) if attrs.file_type == FileType::Directory => {
                return Err(FileOperationsError::IsDirectory(path.to_string()));
            }
            Ok(attrs) => attrs,
            Err(e) => return Err(self.fsal_failure(path, &volume, Expected::File, e).await),
        };

        let data = match self
            .fsal
            .read_for_user(&volume, owner, path, 0, attrs.size as usize)
            .await
        {
            Ok(data) => data,
            Err(e) => return Err(self.fsal_failure(path, &volume, Expected::File, e).await),
        };

        let content_type = guess_content_type(path);
        Ok(FileContent {
            data,
            content_type,
            size_bytes: attrs.size,
        })
    }

    pub async fn write_file(
        &self,
        volume_id: &VolumeId,
        tenant_id: &TenantId,
        owner: &str,
        path: &str,
        data: &[u8],
        max_file_size_bytes: u64,
    ) -> Result<(), FileOperationsError> {
        if data.len() as u64 > max_file_size_bytes {
            return Err(FileOperationsError::FileTooLarge);
        }

        let volume = self
            .fsal
            .authorize_for_user(tenant_id, owner, volume_id)
            .await?;
        let full_path = self.sanitize_and_resolve(path, &volume)?;

        // ITEM-87: held to the volume's quota before anything is written; a
        // volume whose usage cannot be read refuses the write.
        let admission = self
            .fsal
            .admit_user_write(&volume, &full_path, data.len() as u64)
            .await?;

        // Ensure the parent directory exists, created through the FSAL
        // (ADR-079 SD2; ITEM-177) only when it is missing.
        let local = self.sanitize(path)?;
        if let Some(parent) = std::path::Path::new(&local).parent() {
            let parent = parent.to_string_lossy();
            if !parent.is_empty()
                && parent != "/"
                && self.fsal.getattr_for_user(&volume, &parent).await.is_err()
            {
                let _ = self
                    .fsal
                    .create_directory_for_user(&volume, owner, &parent)
                    .await;
            }
        }

        // Written through the FSAL (ADR-079 SD2; DEC-79 CLAUSE-722), which
        // counts the admitted bytes and records the write naming the person.
        match self
            .fsal
            .write_for_user(&volume, owner, path, data, &admission)
            .await
        {
            Ok(()) => Ok(()),
            Err(e) => Err(self.fsal_failure(path, &volume, Expected::NewFile, e).await),
        }
    }

    /// Write a file with size limits resolved from the caller's tier.
    pub async fn write_file_for_tier(
        &self,
        volume_id: &VolumeId,
        tenant_id: &TenantId,
        owner: &str,
        path: &str,
        data: &[u8],
        tier: &crate::domain::iam::ZaruTier,
    ) -> Result<(), FileOperationsError> {
        let max_file_size = max_file_size_for_tier(tier);
        self.write_file(volume_id, tenant_id, owner, path, data, max_file_size)
            .await
    }

    pub async fn delete_path(
        &self,
        volume_id: &VolumeId,
        tenant_id: &TenantId,
        owner: &str,
        path: &str,
    ) -> Result<(), FileOperationsError> {
        let volume = self
            .fsal
            .authorize_for_user(tenant_id, owner, volume_id)
            .await?;
        self.sanitize_and_resolve(path, &volume)?;

        // A file, else a directory, deleted through the FSAL (ADR-079 SD2;
        // DEC-79 CLAUSE-722), which drops the volume's count and records the
        // delete naming the person.
        match self.fsal.delete_for_user(&volume, owner, path).await {
            Ok(()) => Ok(()),
            Err(e) => Err(self
                .fsal_failure(path, &volume, Expected::Existing, e)
                .await),
        }
    }

    pub async fn create_directory(
        &self,
        volume_id: &VolumeId,
        tenant_id: &TenantId,
        owner: &str,
        path: &str,
    ) -> Result<(), FileOperationsError> {
        let volume = self
            .fsal
            .authorize_for_user(tenant_id, owner, volume_id)
            .await?;
        self.sanitize_and_resolve(path, &volume)?;

        match self
            .fsal
            .create_directory_for_user(&volume, owner, path)
            .await
        {
            Ok(()) => Ok(()),
            Err(e) => Err(self
                .fsal_failure(path, &volume, Expected::NewDirectory, e)
                .await),
        }
    }

    /// Move `from` to `to`. A file already at `to` is replaced only when the
    /// call says `replace`, a folder there never.
    pub async fn move_path(
        &self,
        volume_id: &VolumeId,
        tenant_id: &TenantId,
        owner: &str,
        from: &str,
        to: &str,
        replace: bool,
    ) -> Result<(), MovePathError> {
        let volume = self
            .fsal
            .authorize_for_user(tenant_id, owner, volume_id)
            .await
            .map_err(FileOperationsError::from)?;
        self.sanitize_and_resolve(from, &volume)?;
        self.sanitize_and_resolve(to, &volume)?;

        // Moved through the FSAL (ADR-079 SD2; DEC-79 CLAUSE-722), which drops
        // the volume's count and records the move naming the person.
        let moved = self
            .fsal
            .move_for_user(&volume, owner, from, to, replace)
            .await;
        match moved {
            Ok(()) => Ok(()),
            Err(FsalError::Storage(StorageError::AlreadyExists(_))) => {
                Err(MovePathError::Taken(to.to_string()))
            }
            Err(e) => Err(self
                .fsal_failure(from, &volume, Expected::Existing, e)
                .await
                .into()),
        }
    }

    pub async fn get_attributes(
        &self,
        volume_id: &VolumeId,
        tenant_id: &TenantId,
        owner: &str,
        path: &str,
    ) -> Result<FileAttributes, FileOperationsError> {
        let volume = self
            .fsal
            .authorize_for_user(tenant_id, owner, volume_id)
            .await?;
        self.sanitize_and_resolve(path, &volume)?;

        let attrs = match self.fsal.getattr_for_user(&volume, path).await {
            Ok(attrs) => attrs,
            Err(e) => {
                return Err(self
                    .fsal_failure(path, &volume, Expected::Existing, e)
                    .await)
            }
        };

        let name = std::path::Path::new(path)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path.to_string());

        Ok(FileAttributes {
            name,
            is_dir: attrs.file_type == FileType::Directory,
            size_bytes: attrs.size,
            created_at: Some(
                Utc.timestamp_opt(attrs.ctime, 0)
                    .single()
                    .unwrap_or_else(Utc::now),
            ),
            modified_at: Some(
                Utc.timestamp_opt(attrs.mtime, 0)
                    .single()
                    .unwrap_or_else(Utc::now),
            ),
        })
    }

    /// Stat a file as an attachment candidate (ADR-113).
    ///
    /// Authorizes by user (same path as `read_file`), reads the file's full
    /// contents to content-sniff its MIME type and compute a SHA-256 digest,
    /// and returns the size + display name. Backs the CLI's
    /// `--attachment <volume_id:path>` shorthand: the CLI issues one of these
    /// stats per flag and constructs a full `AttachmentRef` from the result.
    ///
    /// MIME sniffing reuses the same `infer::get` pattern as the upload
    /// handler, so the resulting AttachmentRef's `mime_type` is byte-accurate
    /// rather than extension-derived. Falls back to
    /// `application/octet-stream` for content `infer` cannot classify.
    pub async fn stat_attachment_for_user(
        &self,
        volume_id: &VolumeId,
        tenant_id: &TenantId,
        owner: &str,
        path: &str,
    ) -> Result<AttachmentStat, FileOperationsError> {
        let content = self.read_file(volume_id, tenant_id, owner, path).await?;
        let size = content.data.len() as u64;
        let mime_type = infer::get(&content.data)
            .map(|k| k.mime_type().to_string())
            .unwrap_or_else(|| "application/octet-stream".to_string());
        let sha256 = {
            use sha2::Digest;
            let mut hasher = sha2::Sha256::new();
            hasher.update(&content.data);
            Some(format!("{:x}", hasher.finalize()))
        };
        let name = std::path::Path::new(path)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path.to_string());
        Ok(AttachmentStat {
            name,
            mime_type,
            size,
            sha256,
        })
    }

    /// Read a file from a tenant-scoped persistent user volume, used by the
    /// `aegis.attachment.read` tool (ADR-113).
    ///
    /// Tenant isolation is enforced by the volume lookup: the call returns
    /// `Unauthorized` when the volume's `tenant_id` does not match the caller's,
    /// and `NotFound` when the volume does not exist or is non-persistent.
    /// The volume is read as `person`, the caller, and only when the caller
    /// owns it (AEGIS ADR-079 SD2, DEC-79 CLAUSE-722; aegis-architecture
    /// ITEM-309): a tenant may hold several people, a team's members among
    /// them, and one person's volume is never another's to read. With no
    /// person, nothing is read. Path sanitization reuses the same
    /// `sanitize_and_resolve` pipeline as every other read path.
    pub async fn read_attachment_for_tenant(
        &self,
        volume_id: &VolumeId,
        tenant_id: &crate::domain::tenant::TenantId,
        person: Option<&str>,
        path: &str,
    ) -> Result<FileContent, FileOperationsError> {
        use crate::domain::volume::VolumeOwnership;

        let volume = self
            .fsal
            .volume_repository()
            .find_by_id(*volume_id)
            .await
            .map_err(|e| FileOperationsError::Repository(e.to_string()))?
            .ok_or_else(|| {
                FileOperationsError::NotFound(format!("volume {} not found", volume_id.0))
            })?;

        // Tenant-isolation check.
        if &volume.tenant_id != tenant_id {
            return Err(FileOperationsError::Unauthorized);
        }

        // Attachments live in persistent user volumes only, and are read only
        // by their owner (aegis-architecture ITEM-309).
        let owner = match &volume.ownership {
            VolumeOwnership::Persistent { owner } => owner.clone(),
            _ => return Err(FileOperationsError::Unauthorized),
        };
        if person != Some(owner.as_str()) {
            return Err(FileOperationsError::Unauthorized);
        }

        // Delegate to the standard read_file path so sanitization and FSAL
        // semantics are identical to `aegis.file.read`. Tenant scoping flows
        // through `authorize_for_user`.
        self.read_file(volume_id, tenant_id, &owner, path).await
    }

    /// Whether `volume_id` is a volume of `tenant_id` that an execution or a
    /// workflow execution owns, and not one that a person keeps. One that is
    /// not on record is neither.
    pub async fn is_a_runs_volume(
        &self,
        volume_id: &VolumeId,
        tenant_id: &TenantId,
    ) -> Result<bool, FileOperationsError> {
        use crate::domain::volume::VolumeOwnership;

        let volume = self
            .fsal
            .volume_repository()
            .find_by_id(*volume_id)
            .await
            .map_err(|e| FileOperationsError::Repository(e.to_string()))?;
        Ok(volume.is_some_and(|volume| {
            &volume.tenant_id == tenant_id
                && !matches!(volume.ownership, VolumeOwnership::Persistent { .. })
        }))
    }

    /// Who owns the volume `volume_id` of `tenant_id`; `None` for one of
    /// another tenant and one that is not on record.
    pub async fn owner_of_volume(
        &self,
        volume_id: &VolumeId,
        tenant_id: &TenantId,
    ) -> Result<Option<crate::domain::volume::VolumeOwnership>, FileOperationsError> {
        let volume = self
            .fsal
            .volume_repository()
            .find_by_id(*volume_id)
            .await
            .map_err(|e| FileOperationsError::Repository(e.to_string()))?;
        Ok(volume
            .filter(|volume| &volume.tenant_id == tenant_id)
            .map(|volume| volume.ownership))
    }

    /// Read `path` from the volume `volume_id` of the caller's tenant: the
    /// route `GET /v1/executions/:id/files/*path?volume_id=<id>` and
    /// `aegis.execution.file` with `volume_id`. It is how a caller fetches a
    /// file an `aegis.image.generate` answer names by its volume and path,
    /// out of a run in the person's `chat-attachments` volume, where no
    /// execution has that volume.
    ///
    /// `path` is relative to the volume's root (the route and the tool
    /// strip a `/workspace/` prefix first). A volume that does not exist,
    /// one of another tenant, one that holds no files and a path that is
    /// not a file are all answered alike, `no file <path> in volume <id>`,
    /// so the answer never tells that another tenant's volume exists (AEGIS
    /// ADR-035 R5, NOT_FOUND: "existence is not told").
    ///
    /// A person's persistent volume is read only by that person (AEGIS
    /// ADR-079 SD2, DEC-79 CLAUSE-722; aegis-architecture ITEM-330): a
    /// tenant may hold several people, a team's members among them, so
    /// `person` is the caller, and another person's volume, or any persistent
    /// volume with no person, is answered as the missing one above. A volume
    /// an execution or a workflow owns stays tenant-scoped, as
    /// [`Self::read_file_for_execution`] is.
    pub async fn read_file_in_volume_for_tenant(
        &self,
        volume_id: &VolumeId,
        tenant_id: &TenantId,
        person: Option<&str>,
        path: &str,
    ) -> Result<FileContent, FileOperationsError> {
        use crate::domain::volume::VolumeStatus;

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
        let full_path = self.sanitize_and_resolve(path, &volume)?;

        let storage = self.fsal.storage_provider();
        let attrs = storage.stat(&full_path).await.map_err(|e| match e {
            StorageError::FileNotFound(_) | StorageError::NotFound(_) => no_file(),
            other => FileOperationsError::Fsal(other.to_string()),
        })?;
        if attrs.file_type != FileType::File {
            return Err(no_file());
        }
        let length = usize::try_from(attrs.size).map_err(|_| FileOperationsError::FileTooLarge)?;
        let handle = storage
            .open_file(&full_path, OpenMode::ReadOnly)
            .await
            .map_err(|e| match e {
                StorageError::FileNotFound(_) | StorageError::NotFound(_) => no_file(),
                other => FileOperationsError::Fsal(other.to_string()),
            })?;
        let read = storage.read_at(&handle, 0, length).await;
        let _ = storage.close_file(&handle).await;
        let data = read.map_err(|e| FileOperationsError::Fsal(e.to_string()))?;
        if data.len() as u64 != attrs.size {
            return Err(FileOperationsError::Fsal(format!(
                "{path} changed while it was read: {} bytes of {}",
                data.len(),
                attrs.size
            )));
        }
        Ok(FileContent {
            data,
            content_type: guess_content_type(path),
            size_bytes: attrs.size,
        })
    }

    /// Whose the volume `volume_id` of `tenant_id` is; `None` when the
    /// tenant has no such volume.
    pub async fn ownership_of_volume(
        &self,
        volume_id: &VolumeId,
        tenant_id: &TenantId,
    ) -> Result<Option<crate::domain::volume::VolumeOwnership>, FileOperationsError> {
        Ok(self
            .fsal
            .volume_repository()
            .find_by_id(*volume_id)
            .await
            .map_err(|e| FileOperationsError::Repository(e.to_string()))?
            .filter(|volume| &volume.tenant_id == tenant_id)
            .map(|volume| volume.ownership))
    }

    /// Read a file of an execution post-mortem: the route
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
    pub async fn read_file_for_execution(
        &self,
        execution_id: crate::domain::execution::ExecutionId,
        tenant_id: &crate::domain::tenant::TenantId,
        person: Option<&str>,
        path: &str,
    ) -> Result<FileContent, FileOperationsError> {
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
                return self.read_file(&volume.id, tenant_id, &owner, &kept).await;
            }
            return self
                .read_in_volume(
                    &execution,
                    tenant_id,
                    person,
                    volume_id,
                    &path_in_volume,
                    path,
                )
                .await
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
        self.read_in_volume(&execution, tenant_id, person, volume_id, &sanitized, path)
            .await
            .map_err(|error| match error {
                FileOperationsError::Unauthorized => no_workspace(),
                other => other,
            })
    }

    /// The volume an execution mounted at `/workspace` (I8, P2): the
    /// workflow's workspace volume when the execution is a workflow step
    /// mounting it there; otherwise the execution's own volume that the
    /// agent's current manifest mounts at `/workspace`. `None` when there is
    /// none. The manifest read is the agent's current one, not necessarily
    /// the one the run used.
    async fn workspace_volume(
        &self,
        execution: &crate::domain::execution::Execution,
        tenant_id: &TenantId,
    ) -> Result<Option<VolumeId>, FileOperationsError> {
        use crate::domain::volume::VolumeOwnership;

        let at_workspace = |mount: &str| mount.trim_end_matches('/') == "/workspace";
        if let Some(workspace) = execution.input.workspace_volume_id {
            let mount = execution
                .input
                .workspace_volume_mount_path
                .as_ref()
                .map(|path| path.to_string_lossy().to_string())
                .unwrap_or_else(|| "/workspace".to_string());
            if at_workspace(&mount) {
                return Ok(Some(workspace));
            }
        }

        let Some(agent) = self
            .agents
            .find_by_id_for_tenant(tenant_id, execution.agent_id)
            .await
            .map_err(|e| FileOperationsError::Repository(e.to_string()))?
        else {
            return Ok(None);
        };
        let Some(spec) = agent
            .manifest
            .spec
            .volumes
            .iter()
            .find(|spec| at_workspace(&spec.mount_path))
        else {
            return Ok(None);
        };
        let volumes = self
            .fsal
            .volume_repository()
            .find_by_ownership(&VolumeOwnership::execution(execution.id))
            .await
            .map_err(|e| FileOperationsError::Repository(e.to_string()))?;
        Ok(volumes
            .into_iter()
            .find(|volume| volume.name == spec.name)
            .map(|volume| volume.id))
    }

    /// Read `path_in_volume` from `volume_id` whole, as [`Self::open_run_file`]
    /// and [`Self::read_run_part`] have it.
    async fn read_in_volume(
        &self,
        execution: &crate::domain::execution::Execution,
        tenant_id: &TenantId,
        person: Option<&str>,
        volume_id: VolumeId,
        path_in_volume: &str,
        requested: &str,
    ) -> Result<FileContent, FileOperationsError> {
        let file = self
            .open_run_file(execution, tenant_id, person, volume_id, path_in_volume)
            .await?;
        Ok(FileContent {
            data: self.read_run_part(&file, 0, file.size_bytes).await?,
            content_type: guess_content_type(requested),
            size_bytes: file.size_bytes,
        })
    }

    /// The file at `path_in_volume` of `volume_id`, to be read as `execution`.
    /// A volume that is missing, of another tenant or not open to `person` is
    /// not found.
    async fn open_run_file(
        &self,
        execution: &crate::domain::execution::Execution,
        tenant_id: &TenantId,
        person: Option<&str>,
        volume_id: VolumeId,
        path_in_volume: &str,
    ) -> Result<RunFile, FileOperationsError> {
        let volume = self
            .fsal
            .volume_repository()
            .find_by_id(volume_id)
            .await
            .map_err(|e| FileOperationsError::Repository(e.to_string()))?
            .ok_or_else(|| FileOperationsError::NotFound(format!("volume {}", volume_id.0)))?;
        if &volume.tenant_id != tenant_id || !open_to(&volume, person) {
            return Err(FileOperationsError::NotFound(format!(
                "volume {}",
                volume_id.0
            )));
        }

        let workflow_execution_id = execution.input.workflow_execution_id;
        let attributes = self
            .fsal
            .getattr(
                execution.id,
                volume_id,
                path_in_volume,
                execution.container_uid,
                execution.container_gid,
                workflow_execution_id,
            )
            .await?;
        if attributes.file_type != FileType::File {
            return Err(FileOperationsError::NotFound(path_in_volume.to_string()));
        }
        Ok(RunFile {
            execution_id: execution.id,
            workflow_execution_id,
            volume_id,
            path: path_in_volume.to_string(),
            size_bytes: attributes.size,
            modified: attributes.mtime,
        })
    }

    /// The `length` bytes of `file` at `offset`, through the FSAL as its
    /// execution, then as its workflow execution on `UnauthorizedAccess` (as
    /// `FsalOutputReader::read_head` reads a declared output). Fewer are an
    /// error: the file has become shorter.
    async fn read_run_part(
        &self,
        file: &RunFile,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>, FileOperationsError> {
        use crate::domain::fsal::{AegisFileHandle, FsalAccessPolicy};

        let bytes = usize::try_from(length).map_err(|_| FileOperationsError::FileTooLarge)?;
        let policy = FsalAccessPolicy {
            read: vec!["/**".to_string()],
            write: Vec::new(),
        };
        let as_execution = AegisFileHandle::new(file.execution_id, file.volume_id, &file.path);
        let data = match self
            .fsal
            .read(&as_execution, &file.path, &policy, offset, bytes)
            .await
        {
            Ok(data) => data,
            Err(FsalError::UnauthorizedAccess { .. }) if file.workflow_execution_id.is_some() => {
                let as_workflow = AegisFileHandle::new_for_workflow(
                    file.workflow_execution_id.unwrap_or_default(),
                    file.volume_id,
                    &file.path,
                );
                self.fsal
                    .read(&as_workflow, &file.path, &policy, offset, bytes)
                    .await?
            }
            Err(error) => return Err(error.into()),
        };
        if data.len() as u64 != length {
            return Err(FileOperationsError::Fsal(format!(
                "{} changed while it was read: {} bytes of {length} at {offset}",
                file.path,
                data.len()
            )));
        }
        Ok(data)
    }
}

/// A file a run left in a volume, opened to be read in parts
/// ([`FileOperationsService::read_run_part`]).
struct RunFile {
    execution_id: crate::domain::execution::ExecutionId,
    workflow_execution_id: Option<uuid::Uuid>,
    volume_id: VolumeId,
    path: String,
    size_bytes: u64,
    /// When it was last written, in Unix seconds.
    modified: i64,
}

// ============================================================================
// Helpers
// ============================================================================

/// The largest file a person of `tier` may have.
fn max_file_size_for_tier(tier: &crate::domain::iam::ZaruTier) -> u64 {
    crate::domain::volume::StorageTierLimits::default()
        .limits
        .get(tier)
        .map(|l| l.max_file_size_bytes)
        .unwrap_or(50 * 1024 * 1024)
}

/// Whether `volume` is open to `person`, somebody of the volume's tenant: a
/// person's persistent volume is open to that person alone.
pub(crate) fn open_to(volume: &crate::domain::volume::Volume, person: Option<&str>) -> bool {
    match &volume.ownership {
        crate::domain::volume::VolumeOwnership::Persistent { owner } => {
            person == Some(owner.as_str())
        }
        _ => true,
    }
}

fn routed_path(volume: &crate::domain::volume::Volume, path: &str) -> String {
    match &volume.backend {
        crate::domain::volume::VolumeBackend::SeaweedFS { remote_path, .. } => {
            format!("{}/{}", remote_path, path.trim_start_matches('/'))
        }
        crate::domain::volume::VolumeBackend::HostPath { path: host_path } => host_path
            .join(path.trim_start_matches('/'))
            .to_string_lossy()
            .to_string(),
        crate::domain::volume::VolumeBackend::OpenDal { .. } => format!(
            "/aegis/opendal/volumes/{}/{}/{}",
            volume.tenant_id,
            volume.id,
            path.trim_start_matches('/')
        ),
        crate::domain::volume::VolumeBackend::Seal {
            node_id,
            remote_volume_id,
        } => format!(
            "/aegis/seal/{}/{}/{}",
            node_id,
            remote_volume_id,
            path.trim_start_matches('/')
        ),
    }
}

/// Whether `routed`, resolved as [`resolved_as_parsed`] resolves it, is
/// `root` or lies under it, `root` resolved the same way.
fn stays_under(routed: &str, root: &str) -> bool {
    match (resolved_as_parsed(routed), resolved_as_parsed(root)) {
        (Some(routed), Some(root)) => {
            routed == root || routed.starts_with(&format!("{}/", root.trim_end_matches('/')))
        }
        _ => false,
    }
}

/// `path` as a URL parser or a filesystem resolves it: `\\` read as `/`,
/// `%2e` as `.`, empty and `.` segments dropped and each `..` segment
/// applied. `None` when a `..` climbs above the top of `path`.
fn resolved_as_parsed(path: &str) -> Option<String> {
    let unified = path.replace('\\', "/");
    let mut segments: Vec<&str> = Vec::new();
    for segment in unified.split('/') {
        match segment.to_ascii_lowercase().replace("%2e", ".").as_str() {
            "" | "." => {}
            ".." => {
                segments.pop()?;
            }
            _ => segments.push(segment),
        }
    }
    Some(format!("/{}", segments.join("/")))
}

mod made_files;

pub use made_files::{made_folder, made_path, FilePlace, KeepsMadeFiles, MadeFiles, MADE_FOLDER};

pub(crate) fn guess_content_type(path: &str) -> String {
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    match ext {
        "json" => "application/json",
        "txt" | "log" | "md" | "rs" | "toml" | "yaml" | "yml" => "text/plain",
        "html" | "htm" => "text/html",
        "js" => "text/javascript",
        "css" => "text/css",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
    .to_string()
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod move_tests;

#[cfg(test)]
mod tests {
    use crate::domain::path_sanitizer::PathSanitizer;

    #[test]
    fn path_sanitizer_rejects_traversal() {
        let s = PathSanitizer::new();
        assert!(s.canonicalize("../foo", Some("/")).is_err());
        assert!(s.canonicalize("/etc/passwd", Some("/workspace")).is_err());
        assert!(s.canonicalize("foo/../../bar", Some("/")).is_err());
    }

    /// ITEM-1516: the check behind the sanitizer reads a routed path as a
    /// URL parser does, so an encoded dot segment or a backslash that
    /// reached it would not leave the volume's root.
    #[test]
    fn a_routed_path_is_held_under_its_volume_root_as_a_url_parser_reads_it() {
        let root = "/aegis/volumes/v1/";
        assert!(super::stays_under("/aegis/volumes/v1/a/b.txt", root));
        assert!(super::stays_under("/aegis/volumes/v1/", root));
        assert!(super::stays_under("/aegis/volumes/v1/100%.txt", root));
        assert!(!super::stays_under("/aegis/volumes/v1/%2e%2e", root));
        assert!(!super::stays_under("/aegis/volumes/v1/.%2E/v2", root));
        assert!(!super::stays_under(
            "/aegis/volumes/v1/a/..\\..\\v2/f",
            root
        ));
        assert!(!super::stays_under("/aegis/volumes/v10/f", root));
        assert!(!super::stays_under("/../../etc", root));
    }

    /// AEGIS ADR-079 SD2 (DEC-79 CLAUSE-722; aegis-architecture ITEM-177 and
    /// its follow-up for writes): a person's listing, read, stat, mkdir,
    /// write, delete and move go through the FSAL's person operations, never
    /// straight to the storage provider, so each is sanitized, held to the
    /// owner policy, ordered with the write-back queue and recorded as a
    /// storage event naming the person. The stat that decides how a failure
    /// is answered goes through the FSAL too.
    #[test]
    fn a_persons_listings_reads_stats_and_mkdirs_go_through_the_fsal() {
        let source = include_str!("file_operations_service.rs");
        let start = source
            .find("async fn storage_failure(")
            .expect("no `storage_failure` in FileOperationsService");
        let rest = &source[start..];
        let body = &rest[..rest.find("async fn fsal_failure(").unwrap_or(rest.len())];
        assert!(
            !body.contains("storage_provider()"),
            "`storage_failure` stats through the storage provider directly, not the FSAL"
        );
        for name in [
            "list_directory",
            "read_file",
            "create_directory",
            "get_attributes",
            "write_file",
            "delete_path",
            "move_path",
        ] {
            let start = source
                .find(&format!("pub async fn {name}("))
                .unwrap_or_else(|| panic!("no `{name}` in FileOperationsService"));
            let rest = &source[start + 1..];
            let body = &rest[..rest.find("pub async fn ").unwrap_or(rest.len())];
            assert!(
                !body.contains("storage_provider()"),
                "`{name}` calls the storage provider directly, not the FSAL"
            );
        }
    }
}

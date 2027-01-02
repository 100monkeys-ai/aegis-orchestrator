// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Large files of a person's volume, in parts (AEGIS ADR-079 SD3 and its
//! "Chunked upload validation"; aegis-architecture ITEM-97).
//!
//! A plan admits files of up to 2 GB, and Cloudflare, which every request
//! passes, takes a body of 100 MB at most. So a large file is sent in pieces,
//! one after another. They are gathered in `.upload-<id>` beside the file's
//! place and moved there with the last one: until then the place holds what it
//! held before. Nothing is kept but that file, so each piece may reach another
//! core, and a piece sent twice changes nothing. A download is read from
//! storage a part at a time, so a file is never whole in memory.

use uuid::Uuid;

use super::{guess_content_type, Expected, FileOperationsError, FileOperationsService};
use crate::domain::fsal::FsalError;
use crate::domain::storage::{FileType, StorageError};
use crate::domain::tenant::TenantId;
use crate::domain::volume::{Volume, VolumeId};

/// The most bytes of one piece.
pub const UPLOAD_PIECE_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// The most bytes a download reads from storage at once.
const DOWNLOAD_PART_BYTES: u64 = 8 * 1024 * 1024;

/// The most bytes of a file's start its type is sniffed from: as many as
/// `infer` takes of a file it opens itself.
const TYPE_BYTES: u64 = 8 * 1024;

/// One piece of a file: `data`, laid at `offset` of a file of `total` bytes
/// that belongs at `path`. `upload_id` is the sender's, one for each file.
#[derive(Debug, Clone, Copy)]
pub struct UploadPiece<'a> {
    pub upload_id: Uuid,
    pub path: &'a str,
    pub offset: u64,
    pub total: u64,
    pub data: &'a [u8],
}

#[derive(Debug, thiserror::Error)]
pub enum UploadPieceError {
    /// A piece is missing before this one.
    #[error("the piece starts at byte {offset}, and {received} bytes have arrived")]
    OutOfOrder { offset: u64, received: u64 },
    #[error("a piece holds at least one byte and ends within the file")]
    OutsideFile,
    #[error(transparent)]
    File(#[from] FileOperationsError),
}

/// A file opened to be read in parts ([`FileOperationsService::read_part`]).
#[derive(Debug, Clone)]
pub struct OpenedFile {
    volume: Volume,
    path: String,
    pub size_bytes: u64,
    pub content_type: String,
}

/// Where the pieces of `upload_id` are gathered: beside `path`, which is
/// sanitized and starts at the volume's root.
pub(super) fn gathering_path(path: &str, upload_id: Uuid) -> String {
    format!("{}/.upload-{upload_id}", folder_of(path))
}

/// The folder of a sanitized `path`, "" for the volume's root.
fn folder_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(folder, _)| folder)
}

impl FileOperationsService {
    /// Take one piece of a file, and answer how many bytes have arrived.
    ///
    /// The whole file, not the piece, is held to the plan's
    /// `max_file_size_bytes` and to the volume's quota, from the first piece
    /// on, so an upload that cannot fit is refused before it starts. A piece
    /// that has arrived already is answered as if it were new.
    pub async fn write_piece(
        &self,
        volume_id: &VolumeId,
        tenant_id: &TenantId,
        owner: &str,
        piece: &UploadPiece<'_>,
        max_file_size_bytes: u64,
    ) -> Result<u64, UploadPieceError> {
        if piece.total > max_file_size_bytes {
            return Err(FileOperationsError::FileTooLarge.into());
        }
        let end = piece
            .offset
            .checked_add(piece.data.len() as u64)
            .filter(|end| !piece.data.is_empty() && *end <= piece.total)
            .ok_or(UploadPieceError::OutsideFile)?;

        let volume = self
            .fsal
            .authorize_for_user(tenant_id, owner, volume_id)
            .await
            .map_err(FileOperationsError::from)?;
        let path = self.sanitize(piece.path)?;
        self.sanitize_and_resolve(&path, &volume)?;
        // Refuses a path that names a folder, before anything is written.
        let present = self.file_size(&volume, &path).await?;

        let gathering = gathering_path(&path, piece.upload_id);
        let arrived = self.file_size(&volume, &gathering).await?;
        let last = end == piece.total;
        if last && piece.offset > 0 && arrived.is_none() && present == Some(end) {
            // The file is in its place, and the answer that said so was lost.
            return Ok(end);
        }
        let received = arrived.unwrap_or(0);
        if piece.offset > received {
            return Err(UploadPieceError::OutOfOrder {
                offset: piece.offset,
                received,
            });
        }

        if end > received {
            self.lay_piece(&volume, owner, &gathering, piece).await?;
        }
        if last {
            let moved = self
                .fsal
                .rename_for_user(&volume, owner, &gathering, &path)
                .await;
            if let Err(e) = moved {
                return Err(self
                    .fsal_failure(piece.path, &volume, Expected::NewFile, e)
                    .await
                    .into());
            }
        }
        Ok(end)
    }

    /// Write `piece` into the file its upload is gathered in.
    async fn lay_piece(
        &self,
        volume: &Volume,
        owner: &str,
        gathering: &str,
        piece: &UploadPiece<'_>,
    ) -> Result<(), FileOperationsError> {
        let full_path = self.sanitize_and_resolve(gathering, volume)?;
        let admission = self
            .fsal
            .admit_user_write(volume, &full_path, piece.total)
            .await?;

        let folder = folder_of(gathering);
        if !folder.is_empty() && self.fsal.getattr_for_user(volume, folder).await.is_err() {
            let _ = self
                .fsal
                .create_directory_for_user(volume, owner, folder)
                .await;
        }
        let written = self
            .fsal
            .write_at_for_user(
                volume,
                owner,
                gathering,
                piece.offset,
                piece.data,
                &admission,
            )
            .await;
        match written {
            Ok(()) => Ok(()),
            Err(e) => Err(self
                .fsal_failure(piece.path, volume, Expected::NewFile, e)
                .await),
        }
    }

    /// Give up an upload: what has arrived of it is deleted. One of which
    /// nothing is there is given up already; a volume that is not there, or
    /// not `owner`'s, is refused.
    pub async fn abandon_upload(
        &self,
        volume_id: &VolumeId,
        tenant_id: &TenantId,
        owner: &str,
        path: &str,
        upload_id: Uuid,
    ) -> Result<(), FileOperationsError> {
        self.fsal
            .authorize_for_user(tenant_id, owner, volume_id)
            .await?;
        let gathering = gathering_path(&self.sanitize(path)?, upload_id);
        match self
            .delete_path(volume_id, tenant_id, owner, &gathering)
            .await
        {
            Err(FileOperationsError::NotFound(_)) => Ok(()),
            other => other,
        }
    }

    /// The file at `path`, to be read in parts.
    pub async fn open_file(
        &self,
        volume_id: &VolumeId,
        tenant_id: &TenantId,
        owner: &str,
        path: &str,
    ) -> Result<OpenedFile, FileOperationsError> {
        let volume = self
            .fsal
            .authorize_for_user(tenant_id, owner, volume_id)
            .await?;
        self.sanitize_and_resolve(path, &volume)?;
        let size_bytes = self
            .file_size(&volume, path)
            .await?
            .ok_or_else(|| FileOperationsError::NotFound(path.to_string()))?;
        Ok(OpenedFile {
            volume,
            path: path.to_string(),
            size_bytes,
            content_type: guess_content_type(path),
        })
    }

    /// The part of `file` that starts at `offset`, before the file's end. A
    /// file that has become shorter is an error, never a short file.
    pub async fn read_part(
        &self,
        file: &OpenedFile,
        owner: &str,
        offset: u64,
    ) -> Result<Vec<u8>, FileOperationsError> {
        let length = file
            .size_bytes
            .saturating_sub(offset)
            .min(DOWNLOAD_PART_BYTES);
        self.read_span(file, owner, offset, length).await
    }

    /// The MIME type the first bytes of `file` show, whatever its name says.
    pub(super) async fn sniffed_type(
        &self,
        file: &OpenedFile,
        owner: &str,
    ) -> Result<String, FileOperationsError> {
        let length = file.size_bytes.min(TYPE_BYTES);
        let start = self.read_span(file, owner, 0, length).await?;
        Ok(infer::get(&start)
            .map(|kind| kind.mime_type().to_string())
            .unwrap_or_else(|| "application/octet-stream".to_string()))
    }

    /// The `length` bytes of `file` at `offset`. Fewer are an error, never a
    /// short answer: the file has become shorter.
    pub(super) async fn read_span(
        &self,
        file: &OpenedFile,
        owner: &str,
        offset: u64,
        length: u64,
    ) -> Result<Vec<u8>, FileOperationsError> {
        let read = self
            .fsal
            .read_for_user(&file.volume, owner, &file.path, offset, length as usize)
            .await;
        match read {
            Ok(data) if data.len() as u64 == length => Ok(data),
            Ok(data) => Err(FileOperationsError::Fsal(format!(
                "the file changed while it was read: {} bytes of {length} at {offset}",
                data.len()
            ))),
            Err(e) => Err(self
                .fsal_failure(&file.path, &file.volume, Expected::File, e)
                .await),
        }
    }

    /// The size of the file at `path`, `None` when nothing is there. A folder
    /// there is refused.
    pub(super) async fn file_size(
        &self,
        volume: &Volume,
        path: &str,
    ) -> Result<Option<u64>, FileOperationsError> {
        match self.fsal.getattr_for_user(volume, path).await {
            Ok(attrs) if attrs.file_type == FileType::Directory => {
                Err(FileOperationsError::IsDirectory(path.to_string()))
            }
            Ok(attrs) => Ok(Some(attrs.size)),
            Err(FsalError::Storage(StorageError::FileNotFound(_) | StorageError::NotFound(_))) => {
                Ok(None)
            }
            Err(e) => Err(self.fsal_failure(path, volume, Expected::File, e).await),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::Arc;

    use async_trait::async_trait;

    use super::*;
    use crate::domain::events::StorageEvent;
    use crate::domain::fsal::{AegisFSAL, EventPublisher};
    use crate::domain::repository::VolumeRepository;
    use crate::domain::volume::{StorageClass, VolumeBackend, VolumeOwnership};
    use crate::infrastructure::repositories::{
        InMemoryAgentRepository, InMemoryExecutionRepository, InMemoryVolumeRepository,
    };
    use crate::infrastructure::storage::LocalHostStorageProvider;

    const OWNER: &str = "u-item-97";
    const PATH: &str = "Müller 1/film März.mp4";
    /// Ten bytes no text holds.
    const FILM: &[u8] = b"\x00\xff\x89\xe2\x28\xa1\x0d\x0a\x1a\xfe";

    /// How many bytes each read of storage gave.
    #[derive(Default)]
    struct Reads(parking_lot::Mutex<Vec<u64>>);

    #[async_trait]
    impl EventPublisher for Reads {
        async fn publish_storage_event(&self, event: StorageEvent) {
            if let StorageEvent::FileRead { bytes_read, .. } = event {
                self.0.lock().push(bytes_read);
            }
        }
    }

    /// A person's volume of `limit` bytes in a directory of this machine.
    struct Person {
        _dir: tempfile::TempDir,
        root: PathBuf,
        volume: VolumeId,
        tenant: TenantId,
        service: FileOperationsService,
        reads: Arc<Reads>,
        upload_id: Uuid,
    }

    impl Person {
        async fn with_volume_of(limit: u64) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let tenant = TenantId::for_consumer_user(OWNER).unwrap();
            let id = VolumeId::new();
            let mut volume = Volume::new(
                "films".to_string(),
                tenant.clone(),
                StorageClass::persistent(),
                VolumeBackend::HostPath {
                    path: PathBuf::from(format!("/hosts/{id}")),
                },
                limit,
                VolumeOwnership::persistent(OWNER),
            )
            .unwrap();
            volume.id = id;
            volume.mark_available().unwrap();
            let volumes = Arc::new(InMemoryVolumeRepository::new());
            volumes.save(&volume).await.unwrap();
            let root = dir.path().join(format!("hosts/{id}"));
            std::fs::create_dir_all(&root).unwrap();
            let reads = Arc::new(Reads::default());
            let fsal = Arc::new(AegisFSAL::new(
                Arc::new(LocalHostStorageProvider::new(dir.path()).unwrap()),
                volumes as Arc<dyn VolumeRepository>,
                Arc::new(parking_lot::RwLock::new(HashMap::new())),
                reads.clone(),
            ));
            let service = FileOperationsService::new(
                fsal,
                Arc::new(InMemoryExecutionRepository::new()),
                Arc::new(InMemoryAgentRepository::new()),
            );
            Self {
                _dir: dir,
                root,
                volume: id,
                tenant,
                service,
                reads,
                upload_id: Uuid::new_v4(),
            }
        }

        /// Send the bytes of [`FILM`] from `offset` to `end`, held to a plan
        /// that takes files of `plan` bytes.
        async fn send(
            &self,
            offset: usize,
            end: usize,
            plan: u64,
        ) -> Result<u64, UploadPieceError> {
            let piece = UploadPiece {
                upload_id: self.upload_id,
                path: PATH,
                offset: offset as u64,
                total: FILM.len() as u64,
                data: &FILM[offset..end],
            };
            self.service
                .write_piece(&self.volume, &self.tenant, OWNER, &piece, plan)
                .await
        }

        fn film(&self) -> Option<Vec<u8>> {
            std::fs::read(self.root.join(PATH)).ok()
        }

        /// The names in the film's folder.
        fn names(&self) -> Vec<String> {
            let Ok(folder) = std::fs::read_dir(self.root.join("Müller 1")) else {
                return Vec::new();
            };
            folder
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        }
    }

    #[tokio::test]
    async fn a_file_sent_in_pieces_is_the_file_and_appears_with_the_last() {
        let person = Person::with_volume_of(1024).await;

        assert_eq!(person.send(0, 4, 1024).await.unwrap(), 4);
        assert_eq!(person.send(4, 8, 1024).await.unwrap(), 8);
        assert_eq!(person.film(), None, "the file is there before it is whole");
        assert_eq!(person.send(8, 10, 1024).await.unwrap(), 10);

        assert_eq!(person.film().as_deref(), Some(FILM));
        assert_eq!(person.names(), ["film März.mp4"], "something is left over");
    }

    #[tokio::test]
    async fn the_file_it_replaces_stays_until_the_last_piece() {
        let person = Person::with_volume_of(1024).await;
        std::fs::create_dir_all(person.root.join("Müller 1")).unwrap();
        std::fs::write(person.root.join(PATH), b"old").unwrap();

        person.send(0, 6, 1024).await.unwrap();
        assert_eq!(person.film().as_deref(), Some(&b"old"[..]));
        person.send(6, 10, 1024).await.unwrap();
        assert_eq!(person.film().as_deref(), Some(FILM));
    }

    #[tokio::test]
    async fn a_piece_sent_twice_changes_nothing() {
        let person = Person::with_volume_of(1024).await;
        for (offset, end) in [(0, 4), (0, 4), (4, 10), (4, 10)] {
            let received = person.send(offset, end, 1024).await.unwrap();
            assert_eq!(received, end as u64);
        }
        assert_eq!(person.film().as_deref(), Some(FILM));
    }

    #[tokio::test]
    async fn a_piece_with_a_gap_before_it_is_refused() {
        let person = Person::with_volume_of(1024).await;
        person.send(0, 4, 1024).await.unwrap();

        let refused = person.send(8, 10, 1024).await;
        assert!(
            matches!(
                refused,
                Err(UploadPieceError::OutOfOrder { received: 4, .. })
            ),
            "{refused:?}"
        );
        assert_eq!(person.film(), None);
    }

    #[tokio::test]
    async fn a_file_past_the_plan_or_the_volume_is_refused_at_its_first_piece() {
        let person = Person::with_volume_of(1024).await;
        let refused = person.send(0, 4, 9).await;
        assert!(
            matches!(
                refused,
                Err(UploadPieceError::File(FileOperationsError::FileTooLarge))
            ),
            "{refused:?}"
        );

        let person = Person::with_volume_of(9).await;
        let refused = person.send(0, 4, 1024).await;
        assert!(
            matches!(
                refused,
                Err(UploadPieceError::File(
                    FileOperationsError::QuotaExceeded { .. }
                ))
            ),
            "{refused:?}"
        );
        assert!(person.names().is_empty(), "a refused piece left something");
    }

    #[tokio::test]
    async fn a_given_up_upload_leaves_nothing() {
        let person = Person::with_volume_of(1024).await;
        person.send(0, 4, 1024).await.unwrap();
        for _ in 0..2 {
            person
                .service
                .abandon_upload(
                    &person.volume,
                    &person.tenant,
                    OWNER,
                    PATH,
                    person.upload_id,
                )
                .await
                .unwrap();
        }
        assert!(person.names().is_empty(), "{:?}", person.names());
    }

    #[tokio::test]
    async fn a_large_file_is_read_in_parts_and_is_the_same() {
        let person = Person::with_volume_of(1024).await;
        let size = DOWNLOAD_PART_BYTES as usize + 3;
        let film: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        std::fs::write(person.root.join("film.mp4"), &film).unwrap();

        let file = person
            .service
            .open_file(&person.volume, &person.tenant, OWNER, "/film.mp4")
            .await
            .unwrap();
        assert_eq!(file.size_bytes, size as u64);
        let first = person.service.read_part(&file, OWNER, 0).await.unwrap();
        assert_eq!(first.len() as u64, DOWNLOAD_PART_BYTES);
        let rest = person
            .service
            .read_part(&file, OWNER, DOWNLOAD_PART_BYTES)
            .await
            .unwrap();
        assert!([first, rest].concat() == film, "the parts are not the file");
    }

    #[tokio::test]
    async fn a_file_is_described_from_its_size_and_its_start() {
        let person = Person::with_volume_of(1024).await;
        let mut picture = vec![0; 3 * 1024 * 1024];
        picture[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        std::fs::write(person.root.join("picture.bin"), &picture).unwrap();
        std::fs::write(person.root.join("empty.png"), b"").unwrap();

        for (path, mime_type, size, read) in [
            ("/picture.bin", "image/png", picture.len() as u64, 8 * 1024),
            ("/empty.png", "application/octet-stream", 0, 0),
        ] {
            person.reads.0.lock().clear();
            let stat = person
                .service
                .stat_attachment_for_user(&person.volume, &person.tenant, OWNER, path)
                .await
                .unwrap();
            assert_eq!(stat.name, path[1..]);
            assert_eq!(stat.mime_type, mime_type);
            assert_eq!(stat.size, size);
            let bytes: u64 = person.reads.0.lock().iter().sum();
            assert!(bytes <= read, "{bytes} bytes of {path} were read");
        }
    }
}

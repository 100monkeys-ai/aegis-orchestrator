// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Files on their way into a person's volume (AEGIS ADR-079 SD3).
//!
//! An upload is begun before its body is read: the volume, the path and the
//! free space are checked, and it takes a place. Then its bytes are written on
//! as they arrive, in parts of [`UPLOAD_PART_BYTES`], so no file and no piece
//! is ever whole in memory. A file of several parts is gathered as one sent in
//! pieces is (`pieces.rs`) and comes to its place with its last part; one that
//! is stopped before is deleted.

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::Duration;

use parking_lot::Mutex;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

use super::pieces::gathering_path;
use super::{FileOperationsError, FileOperationsService, UploadPiece, UploadPieceError};
use crate::domain::tenant::TenantId;
use crate::domain::volume::VolumeId;

#[cfg(test)]
mod tests;

/// The most bytes of an upload that are held in memory before they are
/// written.
pub const UPLOAD_PART_BYTES: usize = 2 * 1024 * 1024;

/// How many uploads run at once on this core, files and pieces together.
#[derive(Debug, Clone, Copy)]
struct UploadLimits {
    /// Uploads at once for one person, whichever workspace they act in.
    per_person: usize,
    /// Uploads at once for everybody. Each holds a part, and a copy of it
    /// while it is written: a few hundred MB for all of them.
    per_core: usize,
    /// One person's uploads that run or wait for a place.
    asked_per_person: usize,
    /// How long an upload waits for a place.
    wait: Duration,
}

impl Default for UploadLimits {
    fn default() -> Self {
        Self {
            per_person: 4,
            per_core: 64,
            asked_per_person: 100,
            wait: Duration::from_secs(60),
        }
    }
}

/// Why an upload was not begun.
#[derive(Debug, thiserror::Error)]
pub enum UploadError {
    /// No place came free in time.
    #[error("too many uploads are under way at the moment: try again in a few minutes")]
    Busy,
    #[error(transparent)]
    File(#[from] FileOperationsError),
}

/// The places of the uploads that run on this core.
pub(super) struct UploadPlaces {
    limits: UploadLimits,
    core: Arc<Semaphore>,
    /// Each person's places, by their subject, for as long as an upload of
    /// theirs runs or waits.
    people: Mutex<HashMap<String, Weak<Semaphore>>>,
}

impl Default for UploadPlaces {
    fn default() -> Self {
        Self::with_limits(UploadLimits::default())
    }
}

impl UploadPlaces {
    fn with_limits(limits: UploadLimits) -> Self {
        Self {
            limits,
            core: Arc::new(Semaphore::new(limits.per_core)),
            people: Mutex::default(),
        }
    }

    /// A place for one upload of `person`, as soon as one is free. It is given
    /// back when it is dropped.
    async fn place(&self, person: &str) -> Result<UploadPlace, UploadError> {
        let own = self.places_of(person);
        // Each upload of theirs that runs or waits holds `own` once.
        if Arc::strong_count(&own) > self.limits.asked_per_person {
            return Err(UploadError::Busy);
        }
        let core = self.core.clone();
        let both = async {
            let own = own.acquire_owned().await?;
            let core = core.acquire_owned().await?;
            Ok::<_, tokio::sync::AcquireError>(UploadPlace {
                _own: own,
                _core: core,
            })
        };
        match tokio::time::timeout(self.limits.wait, both).await {
            Ok(Ok(place)) => Ok(place),
            _ => Err(UploadError::Busy),
        }
    }

    fn places_of(&self, person: &str) -> Arc<Semaphore> {
        let mut people = self.people.lock();
        if let Some(own) = people.get(person).and_then(Weak::upgrade) {
            return own;
        }
        people.retain(|_, own| own.strong_count() > 0);
        let own = Arc::new(Semaphore::new(self.limits.per_person));
        people.insert(person.to_string(), Arc::downgrade(&own));
        own
    }
}

struct UploadPlace {
    _own: OwnedSemaphorePermit,
    _core: OwnedSemaphorePermit,
}

/// Where the parts of one upload go. It holds the upload's place.
struct Destination {
    service: Arc<FileOperationsService>,
    volume_id: VolumeId,
    tenant_id: TenantId,
    owner: String,
    path: String,
    upload_id: Uuid,
    max_file_size_bytes: u64,
    _place: UploadPlace,
}

impl Destination {
    async fn lay(&self, offset: u64, total: u64, data: &[u8]) -> Result<u64, UploadPieceError> {
        let piece = UploadPiece {
            upload_id: self.upload_id,
            path: &self.path,
            offset,
            total,
            data,
        };
        self.service
            .write_piece(
                &self.volume_id,
                &self.tenant_id,
                &self.owner,
                &piece,
                self.max_file_size_bytes,
            )
            .await
    }
}

/// A file that is sent whole, on its way ([`FileOperationsService::begin_file`]).
pub struct FileUpload {
    to: Destination,
    arrived: u64,
    /// Parts of it are gathered beside its place.
    gathering: bool,
}

impl FileUpload {
    /// Write the next part of the file. With the `last` one the file is at its
    /// place.
    pub async fn take(&mut self, part: &[u8], last: bool) -> Result<(), FileOperationsError> {
        if last && self.arrived == 0 {
            let to = &self.to;
            return to
                .service
                .write_file(
                    &to.volume_id,
                    &to.tenant_id,
                    &to.owner,
                    &to.path,
                    part,
                    to.max_file_size_bytes,
                )
                .await;
        }
        let end = self.arrived + part.len() as u64;
        // How long the file is shows with its last part. Until then it is
        // longer than what has arrived.
        let total = if last { end } else { end + 1 };
        self.gathering = true;
        match self.to.lay(self.arrived, total, part).await {
            Ok(_) => {
                self.arrived = end;
                self.gathering = !last;
                Ok(())
            }
            Err(UploadPieceError::File(e)) => Err(e),
            Err(e) => Err(FileOperationsError::Fsal(e.to_string())),
        }
    }
}

/// What a stopped upload has gathered is deleted. Where that fails, it goes
/// with the uploads nobody finished (`domain/fsal/left_uploads.rs`).
impl Drop for FileUpload {
    fn drop(&mut self) {
        if !self.gathering {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let to = &self.to;
        let (service, volume_id, tenant_id) =
            (to.service.clone(), to.volume_id, to.tenant_id.clone());
        let (owner, path, upload_id) = (to.owner.clone(), to.path.clone(), to.upload_id);
        runtime.spawn(async move {
            if let Err(e) = service
                .abandon_upload(&volume_id, &tenant_id, &owner, &path, upload_id)
                .await
            {
                tracing::warn!(%volume_id, error = %e, "a stopped upload was not deleted");
            }
        });
    }
}

/// One piece of a file, on its way ([`FileOperationsService::begin_piece`]).
/// What has arrived of it stays when it is stopped: the sender goes on from
/// there.
pub struct PieceUpload {
    to: Destination,
    /// Where the piece starts in the file, and where its next part does.
    start: u64,
    next: u64,
    total: u64,
    /// The piece starts after the bytes that have arrived.
    gap: bool,
}

impl PieceUpload {
    /// Write the next part of the piece, and answer how many bytes of the file
    /// have arrived.
    ///
    /// A piece with a gap before it is refused with its `last` part: the last
    /// piece of a file that is whole already, sent again, has one too, and
    /// only its end tells that it has arrived.
    pub async fn take(&mut self, part: &[u8], last: bool) -> Result<u64, UploadPieceError> {
        let offset = self.next;
        self.next = offset.saturating_add(part.len() as u64);
        if self.gap && !last {
            return Ok(offset);
        }
        let laid = self.to.lay(offset, self.total, part).await;
        let Err(UploadPieceError::OutOfOrder { received, .. }) = laid else {
            return laid;
        };
        if last {
            return Err(UploadPieceError::OutOfOrder {
                offset: self.start,
                received,
            });
        }
        self.gap = true;
        Ok(offset)
    }
}

impl FileOperationsService {
    /// Begin a file that is sent whole to `path`. `bytes` is its announced
    /// length, 0 when none was: a file that turns out to have no room is then
    /// refused with the part that finds none.
    pub async fn begin_file(
        self: &Arc<Self>,
        volume_id: &VolumeId,
        tenant_id: &TenantId,
        owner: &str,
        path: &str,
        bytes: u64,
        max_file_size_bytes: u64,
    ) -> Result<FileUpload, UploadError> {
        if bytes > max_file_size_bytes {
            return Err(FileOperationsError::FileTooLarge.into());
        }
        self.check_room(volume_id, tenant_id, owner, path, None, bytes)
            .await?;
        Ok(FileUpload {
            to: Destination {
                service: self.clone(),
                volume_id: *volume_id,
                tenant_id: tenant_id.clone(),
                owner: owner.to_string(),
                path: path.to_string(),
                upload_id: Uuid::new_v4(),
                max_file_size_bytes,
                _place: self.uploads.place(owner).await?,
            },
            arrived: 0,
            gathering: false,
        })
    }

    /// Begin `piece`, whose data is still to come.
    pub async fn begin_piece(
        self: &Arc<Self>,
        volume_id: &VolumeId,
        tenant_id: &TenantId,
        owner: &str,
        piece: &UploadPiece<'_>,
        max_file_size_bytes: u64,
    ) -> Result<PieceUpload, UploadError> {
        if piece.total > max_file_size_bytes {
            return Err(FileOperationsError::FileTooLarge.into());
        }
        let gathered = Some(piece.upload_id);
        self.check_room(
            volume_id,
            tenant_id,
            owner,
            piece.path,
            gathered,
            piece.total,
        )
        .await?;
        Ok(PieceUpload {
            to: Destination {
                service: self.clone(),
                volume_id: *volume_id,
                tenant_id: tenant_id.clone(),
                owner: owner.to_string(),
                path: piece.path.to_string(),
                upload_id: piece.upload_id,
                max_file_size_bytes,
                _place: self.uploads.place(owner).await?,
            },
            start: piece.offset,
            next: piece.offset,
            total: piece.total,
            gap: false,
        })
    }

    /// Refuse an upload to a volume that is not `owner`'s, to a folder's path,
    /// or of a file of `bytes` the volume has no room for. The parts of
    /// `gathered` that have arrived count as room the file has already.
    async fn check_room(
        &self,
        volume_id: &VolumeId,
        tenant_id: &TenantId,
        owner: &str,
        path: &str,
        gathered: Option<Uuid>,
        bytes: u64,
    ) -> Result<(), FileOperationsError> {
        let volume = self
            .fsal
            .authorize_for_user(tenant_id, owner, volume_id)
            .await?;
        let mut target = self.sanitize_and_resolve(path, &volume)?;
        let present = self.file_size(&volume, path).await?;
        if let Some(upload_id) = gathered {
            let gathering = gathering_path(&self.sanitize(path)?, upload_id);
            target = self.sanitize_and_resolve(&gathering, &volume)?;
            if present == Some(bytes) && self.file_size(&volume, &gathering).await?.is_none() {
                // The file is whole already, and its last piece comes again.
                return Ok(());
            }
        }
        self.fsal.admit_user_write(&volume, &target, bytes).await?;
        Ok(())
    }
}

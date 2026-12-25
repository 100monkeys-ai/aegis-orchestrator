// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What uploads that were never finished left behind (AEGIS ADR-079 SD3;
//! aegis-architecture ITEM-97).
//!
//! A large file is gathered in `.upload-<id>` beside its place until its last
//! piece has arrived. When the person closes the page before that, nobody
//! gives the upload up, and what had arrived would stay and count against
//! their quota for good. So the `left-upload-cleanup` cluster duty walks every
//! person's volume and deletes each such file that no piece has reached for
//! [`LEFT_AFTER`].

use std::time::Duration;

use chrono::{DateTime, Utc};

use super::{AegisFSAL, FsalError};
use crate::domain::repository::RepositoryError;
use crate::domain::storage::{FileType, StorageError};
use crate::domain::volume::{Volume, VolumeOwnership};

/// How long after its last piece an upload counts as left.
pub const LEFT_AFTER: Duration = Duration::from_secs(24 * 3600);

/// How often the duty looks.
pub const CLEANUP_INTERVAL: Duration = Duration::from_secs(6 * 3600);

/// What one pass did. `failed` counts the folders that could not be listed
/// and the files that could not be looked at or deleted, `cause` is the first
/// of those failures; the next pass tries them again.
#[derive(Debug, Default)]
pub struct LeftUploads {
    pub removed: usize,
    pub failed: usize,
    pub cause: Option<FsalError>,
}

impl LeftUploads {
    fn failed(&mut self, cause: FsalError) {
        self.failed += 1;
        self.cause.get_or_insert(cause);
    }
}

/// Whether `name` is one a large file is gathered under.
fn is_upload_part(name: &str) -> bool {
    name.strip_prefix(".upload-")
        .is_some_and(|id| uuid::Uuid::try_parse(id).is_ok())
}

fn is_missing(e: &StorageError) -> bool {
    matches!(e, StorageError::FileNotFound(_) | StorageError::NotFound(_))
}

impl AegisFSAL {
    /// Delete what every unfinished upload left whose last piece arrived
    /// [`LEFT_AFTER`] before `now` or earlier.
    pub async fn remove_left_uploads(
        &self,
        now: DateTime<Utc>,
    ) -> Result<LeftUploads, RepositoryError> {
        let before = now.timestamp() - LEFT_AFTER.as_secs() as i64;
        let mut pass = LeftUploads::default();
        for volume in self.volume_repository.find_owned_by_people().await? {
            if let VolumeOwnership::Persistent { owner } = &volume.ownership {
                self.remove_left_uploads_of(&volume, owner, before, &mut pass)
                    .await;
            }
        }
        Ok(pass)
    }

    /// Walk `volume` folder by folder. The listings are read from storage and
    /// emit no event, since nobody asked for them; each file deleted is
    /// recorded as `owner`'s, whose upload it was.
    async fn remove_left_uploads_of(
        &self,
        volume: &Volume,
        owner: &str,
        before: i64,
        pass: &mut LeftUploads,
    ) {
        let mut folders = vec![String::new()];
        while let Some(folder) = folders.pop() {
            let asked = if folder.is_empty() { "/" } else { &folder };
            let listed = self.routed_own_path(volume, asked);
            let entries = match self.storage_provider.readdir(&listed).await {
                Ok(entries) => entries,
                // Deleted since its parent was listed.
                Err(e) if is_missing(&e) => continue,
                Err(e) => {
                    pass.failed(e.into());
                    continue;
                }
            };
            for entry in entries {
                let path = format!("{folder}/{}", entry.name);
                if entry.file_type == FileType::Directory {
                    folders.push(path);
                } else if is_upload_part(&entry.name) {
                    match self.remove_if_left(volume, owner, &path, before).await {
                        Ok(removed) => pass.removed += usize::from(removed),
                        Err(e) => pass.failed(e),
                    }
                }
            }
        }
    }

    /// Delete the file at `path` when it was last written `before` or
    /// earlier. One that is gone meanwhile was finished or given up.
    async fn remove_if_left(
        &self,
        volume: &Volume,
        owner: &str,
        path: &str,
        before: i64,
    ) -> Result<bool, FsalError> {
        let full_path = self.routed_own_path(volume, path);
        match self.storage_provider.stat(&full_path).await {
            Ok(attrs) if attrs.mtime > before => return Ok(false),
            Ok(_) => {}
            Err(e) if is_missing(&e) => return Ok(false),
            Err(e) => return Err(e.into()),
        }
        match self.delete_for_user(volume, owner, path).await {
            Ok(()) => Ok(true),
            Err(FsalError::Storage(e)) if is_missing(&e) => Ok(false),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use super::*;
    use crate::domain::events::StorageEvent;
    use crate::domain::execution::ExecutionId;
    use crate::domain::fsal::EventPublisher;
    use crate::domain::repository::VolumeRepository;
    use crate::domain::tenant::TenantId;
    use crate::domain::volume::{StorageClass, VolumeBackend, VolumeId};
    use crate::infrastructure::repositories::InMemoryVolumeRepository;
    use crate::infrastructure::storage::LocalHostStorageProvider;

    const OWNER: &str = "u-item-97-left";

    #[derive(Default)]
    struct Events(parking_lot::Mutex<Vec<StorageEvent>>);

    #[async_trait::async_trait]
    impl EventPublisher for Events {
        async fn publish_storage_event(&self, event: StorageEvent) {
            self.0.lock().push(event);
        }
    }

    /// A volume of `ownership` in `volumes`, and its directory under `dir`.
    async fn volume_in(
        dir: &Path,
        volumes: &InMemoryVolumeRepository,
        ownership: VolumeOwnership,
    ) -> PathBuf {
        let id = VolumeId::new();
        let mut volume = Volume::new(
            "films".to_string(),
            TenantId::for_consumer_user(OWNER).unwrap(),
            StorageClass::persistent(),
            VolumeBackend::HostPath {
                path: PathBuf::from(format!("/hosts/{id}")),
            },
            1024,
            ownership,
        )
        .unwrap();
        volume.id = id;
        volume.mark_available().unwrap();
        volumes.save(&volume).await.unwrap();
        let root = dir.join(format!("hosts/{id}"));
        std::fs::create_dir_all(root.join("Müller 1/old")).unwrap();
        root
    }

    /// Write a file at `path` that was last written `hours` before `now`.
    fn file(path: PathBuf, now: DateTime<Utc>, hours: i64) -> PathBuf {
        std::fs::write(&path, b"part").unwrap();
        let written = now - chrono::Duration::hours(hours);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(written.into())
            .unwrap();
        path
    }

    #[tokio::test]
    async fn a_left_upload_goes_after_a_day_and_nothing_else_does() {
        let dir = tempfile::tempdir().unwrap();
        let volumes = Arc::new(InMemoryVolumeRepository::new());
        let person = volume_in(dir.path(), &volumes, VolumeOwnership::persistent(OWNER)).await;
        let run = VolumeOwnership::execution(ExecutionId::new());
        let run = volume_in(dir.path(), &volumes, run).await;
        let events = Arc::new(Events::default());
        let fsal = AegisFSAL::new(
            Arc::new(LocalHostStorageProvider::new(dir.path()).unwrap()),
            volumes as Arc<dyn VolumeRepository>,
            Arc::new(parking_lot::RwLock::new(HashMap::new())),
            events.clone(),
        );

        let now = Utc::now();
        let part = || format!(".upload-{}", uuid::Uuid::new_v4());
        let left = [
            file(person.join(part()), now, 25),
            file(person.join("Müller 1/old").join(part()), now, 24 * 40),
        ];
        let kept = [
            file(person.join(part()), now, 23),
            file(person.join("film.mp4"), now, 24 * 40),
            file(person.join(".upload-notes"), now, 24 * 40),
            file(run.join(part()), now, 25),
        ];

        let pass = fsal.remove_left_uploads(now).await.unwrap();

        assert_eq!((pass.removed, pass.failed), (2, 0), "{:?}", pass.cause);
        for path in &left {
            assert!(!path.exists(), "{} is still there", path.display());
        }
        for path in &kept {
            assert!(path.exists(), "{} is gone", path.display());
        }
        {
            let events = events.0.lock();
            assert_eq!(events.len(), 2, "{events:?}");
            for event in events.iter() {
                assert!(
                    matches!(event, StorageEvent::FileDeleted { user_id: Some(owner), .. } if owner == OWNER),
                    "{event:?}"
                );
            }
        }
        assert_eq!(fsal.remove_left_uploads(now).await.unwrap().removed, 0);
    }
}

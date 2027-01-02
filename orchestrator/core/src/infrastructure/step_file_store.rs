// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0

//! Where a step's cache entries and run artifacts are kept: a tenant's
//! persistent AEGIS volume, `ci-cache` or `run-artifacts`, made through the
//! volume service on first use and written through the node's storage
//! provider (AEGIS ADR-050, Update of 2026-12-21, E7 item 6, E8 item 3).

use crate::application::step_files::{StepFileStore, ARTIFACTS_VOLUME, CACHE_VOLUME};
use crate::application::volume_manager::VolumeService;
use crate::domain::storage::{FileType, OpenMode, StorageError, StorageProvider};
use crate::domain::tenant::TenantId;
use crate::domain::volume::{StorageClass, Volume, VolumeBackend, VolumeId, VolumeOwnership};
use crate::domain::write_back::UploadedChunk;
use futures::stream::{FuturesUnordered, StreamExt};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::Instant;
use tracing::warn;

/// The owner every step-file volume is made under.
pub const STEP_FILES_OWNER: &str = "aegis:ci";

/// How much is written or read at a time.
const CHUNK: usize = 4 * 1024 * 1024;

/// How many pieces of an archive are stored side by side. Each is held in
/// memory, on servers that also run production.
const PIECES_AT_ONCE: usize = 4;

/// How long a storage that does not take a piece is asked again, and the first
/// and the longest pause before that.
const ASKED_AGAIN_FOR: Duration = Duration::from_secs(120);
const FIRST_PAUSE: Duration = Duration::from_secs(1);
const LONGEST_PAUSE: Duration = Duration::from_secs(15);

/// [`StepFileStore`] over the volume service and the storage provider.
pub struct VolumeStepFileStore {
    volumes: Arc<dyn VolumeService>,
    storage: Arc<dyn StorageProvider>,
    cache_limit_mb: u64,
    artifacts_limit_mb: u64,
    /// Each tenant's volumes, once found or made.
    known: tokio::sync::Mutex<HashMap<(String, &'static str), VolumeId>>,
}

impl VolumeStepFileStore {
    pub fn new(
        volumes: Arc<dyn VolumeService>,
        storage: Arc<dyn StorageProvider>,
        cache_limit_bytes: u64,
    ) -> Self {
        Self {
            volumes,
            storage,
            // Eviction runs after a save, so the volume holds the limit and
            // one more save.
            cache_limit_mb: (cache_limit_bytes / (1024 * 1024)).max(1) * 2,
            artifacts_limit_mb: 50 * 1024,
            known: tokio::sync::Mutex::new(HashMap::new()),
        }
    }

    fn volume_name(volume: &str) -> Result<&'static str, String> {
        match volume {
            CACHE_VOLUME => Ok(CACHE_VOLUME),
            ARTIFACTS_VOLUME => Ok(ARTIFACTS_VOLUME),
            other => Err(format!("'{other}' is not a step-file volume")),
        }
    }

    /// The id a tenant's volume `name` is made under. It follows from the two,
    /// so nodes that make it at once make one.
    fn volume_id(tenant: &TenantId, name: &str) -> VolumeId {
        let named = format!("{STEP_FILES_OWNER}/{}/{name}", tenant.as_str());
        VolumeId(uuid::Uuid::new_v5(
            &uuid::Uuid::NAMESPACE_OID,
            named.as_bytes(),
        ))
    }

    async fn volume(&self, tenant: &TenantId, volume: &str) -> Result<Volume, String> {
        let name = Self::volume_name(volume)?;
        let mut known = self.known.lock().await;
        let slot = (tenant.as_str().to_string(), name);
        if let Some(id) = known.get(&slot) {
            return self
                .volumes
                .get_volume(*id)
                .await
                .map_err(|e| e.to_string());
        }
        let owned = self
            .volumes
            .list_volumes_by_tenant(tenant.clone())
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|v| {
                v.name == name
                    && matches!(&v.ownership, VolumeOwnership::Persistent { owner } if owner == STEP_FILES_OWNER)
            });
        let volume = match owned {
            Some(volume) => volume,
            None => {
                let limit = if name == CACHE_VOLUME {
                    self.cache_limit_mb
                } else {
                    self.artifacts_limit_mb
                };
                self.volumes
                    .volume_with_id(
                        Self::volume_id(tenant, name),
                        name.to_string(),
                        tenant.clone(),
                        StorageClass::Persistent,
                        limit,
                        VolumeOwnership::Persistent {
                            owner: STEP_FILES_OWNER.to_string(),
                        },
                    )
                    .await
                    .map_err(|e| format!("the tenant's {name} volume could not be made: {e}"))?
            }
        };
        known.insert(slot, volume.id);
        Ok(volume)
    }

    /// `rel`'s path in the storage provider, as the file service writes it.
    fn path_in(volume: &Volume, rel: &str) -> Result<String, String> {
        if rel
            .split('/')
            .any(|c| c.is_empty() || c == "." || c == "..")
        {
            return Err(format!("'{rel}' is not a path in a volume"));
        }
        match &volume.backend {
            VolumeBackend::HostPath { path } => Ok(path.join(rel).to_string_lossy().to_string()),
            VolumeBackend::SeaweedFS { remote_path, .. } => Ok(format!("{remote_path}/{rel}")),
            VolumeBackend::OpenDal { .. } => Ok(format!(
                "/aegis/opendal/volumes/{}/{}/{rel}",
                volume.tenant_id, volume.id
            )),
            VolumeBackend::Seal { .. } => {
                Err("a step's cache and artifacts need the node's own storage".to_string())
            }
        }
    }

    async fn make_parents(&self, path: &str) {
        let mut so_far = String::new();
        let parts: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
        for part in &parts[..parts.len().saturating_sub(1)] {
            so_far.push('/');
            so_far.push_str(part);
            // Already there is not a failure; a real one shows at create_file.
            let _ = self.storage.create_directory(&so_far).await;
        }
    }
}

/// What a copy that is not done at its limit fails with.
const OUT_OF_TIME: &str = "storing it took longer than it may";

fn is_over(until: Option<Instant>) -> bool {
    until.is_some_and(|until| Instant::now() >= until)
}

/// Copy `local` to the new file `path` of `storage`, sending nothing more after
/// `until`.
async fn put_file(
    storage: &dyn StorageProvider,
    path: &str,
    local: &Path,
    until: Option<Instant>,
) -> Result<u64, String> {
    let file = tokio::fs::File::open(local)
        .await
        .map_err(|e| e.to_string())?;
    if storage.takes_pieces(path) {
        put_in_pieces(storage, path, file, until).await
    } else {
        put_in_order(storage, path, file, until).await
    }
}

/// What the storage answers to `ask`, asked again while it fails, for
/// [`ASKED_AGAIN_FOR`] at most and not after `limit`.
async fn asked_again<T, F>(limit: Option<Instant>, ask: impl Fn() -> F) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, StorageError>>,
{
    let asked_until = Instant::now() + ASKED_AGAIN_FOR;
    let until = limit.map_or(asked_until, |limit| limit.min(asked_until));
    let mut pause = FIRST_PAUSE;
    loop {
        let e = match ask().await {
            Ok(answer) => return Ok(answer),
            Err(e) => e,
        };
        if matches!(e, StorageError::InvalidPath(_)) || Instant::now() + pause >= until {
            return Err(e.to_string());
        }
        warn!(error = %e, "the storage did not take a step's file; it is asked again");
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(LONGEST_PAUSE);
    }
}

async fn send_piece(
    storage: &dyn StorageProvider,
    path: &str,
    offset: u64,
    piece: Vec<u8>,
    until: Option<Instant>,
) -> Result<UploadedChunk, String> {
    asked_again(until, || storage.store_piece(path, offset, piece.clone())).await
}

/// Store `file` in pieces, a few side by side, and make them the file `path`
/// with one write. Written part by part, the file's entry would be read and
/// written again for each, and one part would wait for the other.
async fn put_in_pieces(
    storage: &dyn StorageProvider,
    path: &str,
    mut file: tokio::fs::File,
    until: Option<Instant>,
) -> Result<u64, String> {
    let mut stored: Vec<UploadedChunk> = Vec::new();
    let mut size = 0u64;
    let mut failed: Option<String> = None;
    let mut all_read = false;
    let mut under_way = FuturesUnordered::new();
    loop {
        if failed.is_none() && !all_read && is_over(until) {
            failed = Some(OUT_OF_TIME.to_string());
        }
        // After a failure nothing more is sent, but what is under way is
        // waited for: the storage may have taken it.
        while failed.is_none() && !all_read && under_way.len() < PIECES_AT_ONCE {
            let mut piece = Vec::with_capacity(CHUNK);
            let mut part = (&mut file).take(CHUNK as u64);
            match part.read_to_end(&mut piece).await {
                Err(e) => failed = Some(e.to_string()),
                Ok(0) => all_read = true,
                Ok(_) => {
                    let offset = size;
                    size += piece.len() as u64;
                    under_way.push(send_piece(storage, path, offset, piece, until));
                }
            }
        }
        match under_way.next().await {
            Some(Ok(piece)) => stored.push(piece),
            Some(Err(e)) => failed = failed.or(Some(e)),
            None => break,
        }
    }
    stored.sort_by_key(|piece| piece.offset);
    // Also after a failure, and past the limit: the caller removes the file,
    // and with it its pieces. A piece no file holds would stay for ever.
    let made = asked_again(None, || storage.make_of_pieces(path, 0o644, stored.clone())).await;
    if let Some(e) = failed {
        return Err(e);
    }
    made?;
    Ok(size)
}

/// Write `file` into the new file `path`, one part after another.
async fn put_in_order(
    storage: &dyn StorageProvider,
    path: &str,
    mut file: tokio::fs::File,
    until: Option<Instant>,
) -> Result<u64, String> {
    let handle = storage
        .create_file(path, 0o644)
        .await
        .map_err(|e| e.to_string())?;
    let mut offset = 0u64;
    let mut buffer = vec![0u8; CHUNK];
    let written: Result<(), String> = async {
        loop {
            let read = file.read(&mut buffer).await.map_err(|e| e.to_string())?;
            if read == 0 {
                return Ok(());
            }
            if is_over(until) {
                return Err(OUT_OF_TIME.to_string());
            }
            let mut done = 0;
            while done < read {
                let n = storage
                    .write_at(&handle, offset, &buffer[done..read])
                    .await
                    .map_err(|e| e.to_string())?;
                if n == 0 {
                    return Err("the store took no bytes".to_string());
                }
                done += n;
                offset += n as u64;
            }
        }
    }
    .await;
    let _ = storage.close_file(&handle).await;
    written?;
    Ok(offset)
}

/// The names of the directories in `path` that were last changed before
/// `before`. One whose time the storage does not know is not among them.
async fn directories_unchanged_since(
    storage: &dyn StorageProvider,
    path: &str,
    before: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<String>, String> {
    let entries = match storage.readdir(path).await {
        Ok(entries) => entries,
        Err(StorageError::NotFound(_) | StorageError::FileNotFound(_)) => return Ok(Vec::new()),
        Err(e) => return Err(e.to_string()),
    };
    let mut names = Vec::new();
    for entry in entries {
        let directory = matches!(entry.file_type, FileType::Directory);
        if !directory || entry.name == "." || entry.name == ".." {
            continue;
        }
        let changed = match storage.stat(&format!("{path}/{}", entry.name)).await {
            Ok(attributes) => attributes.mtime,
            // Another node may have removed it meanwhile.
            Err(StorageError::NotFound(_) | StorageError::FileNotFound(_)) => continue,
            Err(e) => return Err(e.to_string()),
        };
        if changed > 0 && changed < before.timestamp() {
            names.push(entry.name);
        }
    }
    Ok(names)
}

#[async_trait::async_trait]
impl StepFileStore for VolumeStepFileStore {
    async fn put(
        &self,
        tenant: &TenantId,
        volume: &str,
        rel: &str,
        local: &Path,
        until: Option<Instant>,
    ) -> Result<u64, String> {
        let volume = self.volume(tenant, volume).await?;
        let path = Self::path_in(&volume, rel)?;
        self.make_parents(&path).await;
        put_file(self.storage.as_ref(), &path, local, until).await
    }

    async fn get(
        &self,
        tenant: &TenantId,
        volume: &str,
        rel: &str,
        local: &Path,
    ) -> Result<(), String> {
        let volume = self.volume(tenant, volume).await?;
        let path = Self::path_in(&volume, rel)?;
        let handle = self
            .storage
            .open_file(&path, OpenMode::ReadOnly)
            .await
            .map_err(|e| e.to_string())?;
        let read: Result<(), String> = async {
            let mut out = tokio::fs::File::create(local)
                .await
                .map_err(|e| e.to_string())?;
            let mut offset = 0u64;
            loop {
                let data = self
                    .storage
                    .read_at(&handle, offset, CHUNK)
                    .await
                    .map_err(|e| e.to_string())?;
                if data.is_empty() {
                    break;
                }
                out.write_all(&data).await.map_err(|e| e.to_string())?;
                offset += data.len() as u64;
            }
            out.flush().await.map_err(|e| e.to_string())
        }
        .await;
        let _ = self.storage.close_file(&handle).await;
        read
    }

    async fn remove(&self, tenant: &TenantId, volume: &str, rel: &str) -> Result<(), String> {
        let volume = self.volume(tenant, volume).await?;
        let path = Self::path_in(&volume, rel)?;
        // A kept directory holds archives only, never directories.
        if let Ok(entries) = self.storage.readdir(&path).await {
            for entry in entries {
                if entry.name == "." || entry.name == ".." {
                    continue;
                }
                self.storage
                    .delete_file(&format!("{path}/{}", entry.name))
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
        match self.storage.delete_directory(&path).await {
            Ok(()) => Ok(()),
            Err(crate::domain::storage::StorageError::NotFound(_)) => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }

    async fn unchanged_since(
        &self,
        tenant: &TenantId,
        volume: &str,
        rel: &str,
        before: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<String>, String> {
        let volume = self.volume(tenant, volume).await?;
        let path = Self::path_in(&volume, rel)?;
        directories_unchanged_since(self.storage.as_ref(), &path, before).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::storage::{DirEntry, FileAttributes, FileHandle};
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::time::Duration;

    /// A storage that takes a file in pieces. After `answers` pieces it is
    /// silent for the next `silent` it is asked to take.
    #[derive(Default)]
    struct InPieces {
        answers: usize,
        silent: usize,
        /// Refuse the piece at the start of the file, before it takes any.
        refuses_first: bool,
        asked: AtomicUsize,
        now: AtomicUsize,
        most_at_once: AtomicUsize,
        /// Each file made, with its bytes.
        made: parking_lot::Mutex<Vec<(String, Vec<u8>)>>,
    }

    #[async_trait::async_trait]
    impl StorageProvider for InPieces {
        fn takes_pieces(&self, _: &str) -> bool {
            true
        }
        async fn store_piece(
            &self,
            _: &str,
            offset: u64,
            data: Vec<u8>,
        ) -> Result<UploadedChunk, StorageError> {
            let asked = self.asked.fetch_add(1, SeqCst);
            let now = self.now.fetch_add(1, SeqCst) + 1;
            self.most_at_once.fetch_max(now, SeqCst);
            if self.refuses_first && offset == 0 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                self.now.fetch_sub(1, SeqCst);
                return Err(StorageError::InvalidPath("refused".to_string()));
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
            self.now.fetch_sub(1, SeqCst);
            if (self.answers..self.answers.saturating_add(self.silent)).contains(&asked) {
                return Err(StorageError::Timeout);
            }
            Ok(UploadedChunk {
                offset,
                size: data.len() as u64,
                stored: data,
            })
        }
        async fn make_of_pieces(
            &self,
            path: &str,
            _: u32,
            pieces: Vec<UploadedChunk>,
        ) -> Result<(), StorageError> {
            let mut bytes = Vec::new();
            for piece in pieces {
                let end = (piece.offset + piece.size) as usize;
                bytes.resize(end.max(bytes.len()), 0);
                bytes[piece.offset as usize..end].copy_from_slice(&piece.stored);
            }
            self.made.lock().push((path.to_string(), bytes));
            Ok(())
        }
        async fn write_at(&self, _: &FileHandle, _: u64, _: &[u8]) -> Result<usize, StorageError> {
            Err(StorageError::Unknown(
                "a part was written into a file that is there".to_string(),
            ))
        }
        async fn create_file(&self, path: &str, _: u32) -> Result<FileHandle, StorageError> {
            Ok(FileHandle(path.as_bytes().to_vec()))
        }
        async fn close_file(&self, _: &FileHandle) -> Result<(), StorageError> {
            Ok(())
        }
        async fn create_directory(&self, _: &str) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn delete_directory(&self, _: &str) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn set_quota(&self, _: &str, _: u64) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn get_usage(&self, _: &str) -> Result<u64, StorageError> {
            unimplemented!()
        }
        async fn health_check(&self) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn open_file(&self, _: &str, _: OpenMode) -> Result<FileHandle, StorageError> {
            unimplemented!()
        }
        async fn read_at(
            &self,
            _handle: &FileHandle,
            _offset: u64,
            _length: usize,
        ) -> Result<Vec<u8>, StorageError> {
            unimplemented!()
        }
        async fn stat(&self, _: &str) -> Result<FileAttributes, StorageError> {
            unimplemented!()
        }
        async fn readdir(&self, _: &str) -> Result<Vec<DirEntry>, StorageError> {
            unimplemented!()
        }
        async fn delete_file(&self, _: &str) -> Result<(), StorageError> {
            unimplemented!()
        }
        async fn rename(&self, _: &str, _: &str) -> Result<(), StorageError> {
            unimplemented!()
        }
    }

    /// An archive of six whole parts and a short one.
    fn archive() -> (tempfile::NamedTempFile, Vec<u8>) {
        let bytes: Vec<u8> = (0..6 * CHUNK + 5).map(|i| (i % 251) as u8).collect();
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), &bytes).unwrap();
        (file, bytes)
    }

    /// ITEM-567: each part written into a file that is there costs a read and
    /// a write of its whole entry, in a database far away.
    #[tokio::test(start_paused = true)]
    async fn an_archive_goes_in_pieces_side_by_side_and_is_made_a_file_once() {
        let storage = InPieces::default();
        let (local, bytes) = archive();
        let size = put_file(&storage, "/v/0.tar", local.path(), None).await;
        assert_eq!(size, Ok(bytes.len() as u64));
        assert_eq!(storage.asked.load(SeqCst), 7);
        assert!(storage.most_at_once.load(SeqCst) > 1);
        let made = storage.made.lock();
        assert_eq!(made.len(), 1);
        assert_eq!(made[0].0, "/v/0.tar");
        assert!(made[0].1 == bytes, "every byte in its place");
    }

    /// DEC-32 CLAUSE-1294.
    #[tokio::test(start_paused = true)]
    async fn a_put_outlives_a_short_silence_of_the_storage() {
        let storage = InPieces {
            answers: 2,
            silent: 9,
            ..Default::default()
        };
        let (local, bytes) = archive();
        let size = put_file(&storage, "/v/0.tar", local.path(), None).await;
        assert_eq!(size, Ok(bytes.len() as u64));
        let made = storage.made.lock();
        assert!(made.len() == 1 && made[0].1 == bytes);
    }

    /// What was stored by then becomes a file all the same: the caller removes
    /// that, and a piece no file holds is never removed.
    #[tokio::test(start_paused = true)]
    async fn a_storage_that_stays_silent_ends_the_put_and_leaves_no_loose_piece() {
        let storage = InPieces {
            answers: 2,
            silent: usize::MAX,
            ..Default::default()
        };
        let (local, bytes) = archive();
        let began = tokio::time::Instant::now();
        let size = put_file(&storage, "/v/0.tar", local.path(), None).await;
        assert_eq!(size, Err(StorageError::Timeout.to_string()));
        assert!(began.elapsed() < Duration::from_secs(180));
        let made = storage.made.lock();
        assert_eq!(made.len(), 1);
        assert!(made[0].1 == bytes[..2 * CHUNK]);
    }

    /// The pieces on their way when one is refused are waited for: the storage
    /// may have taken them, and only a file's pieces are ever removed.
    #[tokio::test(start_paused = true)]
    async fn the_pieces_under_way_when_one_is_refused_are_in_the_file_too() {
        let storage = InPieces {
            refuses_first: true,
            ..Default::default()
        };
        let (local, bytes) = archive();
        let size = put_file(&storage, "/v/0.tar", local.path(), None).await;
        assert!(size.is_err(), "{size:?}");
        assert_eq!(storage.asked.load(SeqCst), 4, "no new piece is sent");
        let made = storage.made.lock();
        assert_eq!(made.len(), 1);
        assert_eq!(made[0].1.len(), 4 * CHUNK);
        assert!(made[0].1[CHUNK..] == bytes[CHUNK..4 * CHUNK]);
    }

    /// ITEM-759: a put that has a limit sends nothing after it. What is under
    /// way is waited for and is in the file, so that it can be removed.
    #[tokio::test(start_paused = true)]
    async fn a_put_past_its_limit_sends_no_new_piece_and_leaves_no_loose_one() {
        let storage = InPieces::default();
        let (local, bytes) = archive();
        let until = tokio::time::Instant::now() + Duration::from_millis(200);
        let size = put_file(&storage, "/v/0.tar", local.path(), Some(until)).await;
        assert!(size.is_err(), "{size:?}");
        assert_eq!(storage.asked.load(SeqCst), PIECES_AT_ONCE);
        let made = storage.made.lock();
        assert_eq!(made.len(), 1);
        assert!(made[0].1 == bytes[..PIECES_AT_ONCE * CHUNK]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_storage_is_not_asked_again_past_the_puts_limit() {
        let storage = InPieces {
            silent: usize::MAX,
            ..Default::default()
        };
        let (local, _) = archive();
        let began = tokio::time::Instant::now();
        let until = began + Duration::from_secs(5);
        let size = put_file(&storage, "/v/0.tar", local.path(), Some(until)).await;
        assert!(size.is_err(), "{size:?}");
        assert!(began.elapsed() < Duration::from_secs(6));
    }

    #[tokio::test]
    async fn a_put_in_order_ends_at_its_limit() {
        let root = tempfile::tempdir().unwrap();
        let storage =
            crate::infrastructure::storage::LocalHostStorageProvider::new(root.path()).unwrap();
        let (local, _) = archive();
        let until = Some(tokio::time::Instant::now());
        let size = put_file(&storage, "/0.tar", local.path(), until).await;
        assert!(size.is_err(), "{size:?}");
    }

    #[tokio::test]
    async fn a_storage_that_takes_no_pieces_is_written_in_order() {
        let root = tempfile::tempdir().unwrap();
        let storage =
            crate::infrastructure::storage::LocalHostStorageProvider::new(root.path()).unwrap();
        let (local, bytes) = archive();
        let size = put_file(&storage, "/0.tar", local.path(), None).await;
        assert_eq!(size, Ok(bytes.len() as u64));
        assert!(std::fs::read(root.path().join("0.tar")).unwrap() == bytes);
    }

    #[tokio::test]
    async fn directories_are_told_by_when_they_were_last_changed() {
        let root = tempfile::tempdir().unwrap();
        let storage =
            crate::infrastructure::storage::LocalHostStorageProvider::new(root.path()).unwrap();
        std::fs::create_dir_all(root.path().join("entries/one")).unwrap();
        std::fs::write(root.path().join("entries/a-file"), b"x").unwrap();
        let (now, hour) = (chrono::Utc::now(), chrono::Duration::hours(1));
        let before = |before| directories_unchanged_since(&storage, "/entries", before);
        assert_eq!(before(now + hour).await, Ok(vec!["one".to_string()]));
        assert_eq!(before(now - hour).await, Ok(Vec::new()));
        let absent = directories_unchanged_since(&storage, "/absent", now).await;
        assert_eq!(absent, Ok(Vec::new()));
    }

    /// Two nodes that serve a workspace for the first time at once: both have
    /// looked for its volume and found none before either makes one.
    #[tokio::test]
    async fn two_nodes_that_need_a_volume_first_at_once_have_one() {
        use crate::application::volume_manager::StandardVolumeService;
        use crate::infrastructure::event_bus::EventBus;
        use crate::infrastructure::repositories::InMemoryVolumeRepository;
        use crate::infrastructure::storage::TestStorageProvider;

        let rows = Arc::new(InMemoryVolumeRepository::new());
        let storage = Arc::new(TestStorageProvider::new());
        let node = || {
            let volumes = StandardVolumeService::new(
                rows.clone(),
                storage.clone(),
                Arc::new(EventBus::with_default_capacity()),
                "http://localhost:8888".to_string(),
                "seaweedfs",
            )
            .unwrap();
            Arc::new(VolumeStepFileStore::new(
                Arc::new(volumes),
                storage.clone(),
                1024 * 1024,
            ))
        };
        let tenant = TenantId::new("u-alice").unwrap();
        for name in [CACHE_VOLUME, ARTIFACTS_VOLUME] {
            // Making a volume waits for this.
            let held = storage.directories.lock().await;
            let asked: Vec<_> = [node(), node()]
                .into_iter()
                .map(|node| {
                    let tenant = tenant.clone();
                    tokio::spawn(async move { node.volume(&tenant, name).await.map(|v| v.id) })
                })
                .collect();
            for _ in 0..50 {
                tokio::task::yield_now().await;
            }
            drop(held);
            let mut found = Vec::new();
            for one in asked {
                found.push(one.await.unwrap().expect("a volume"));
            }
            assert_eq!(found[0], found[1], "{name}");
        }
        let service = node();
        let all = service
            .volumes
            .list_volumes_by_tenant(tenant)
            .await
            .unwrap();
        assert_eq!(all.len(), 2, "one of each name");
    }

    #[test]
    fn a_path_outside_its_volume_is_refused() {
        let volume = Volume::new(
            CACHE_VOLUME.to_string(),
            TenantId::new("u-alice").unwrap(),
            StorageClass::Persistent,
            VolumeBackend::SeaweedFS {
                filer_endpoint: crate::domain::volume::FilerEndpoint::new("http://filer").unwrap(),
                remote_path: "/aegis/volumes/u-alice/v".into(),
            },
            1024,
            VolumeOwnership::Persistent {
                owner: STEP_FILES_OWNER.to_string(),
            },
        )
        .unwrap();
        assert_eq!(
            VolumeStepFileStore::path_in(&volume, "entries/x/0.tar").unwrap(),
            "/aegis/volumes/u-alice/v/entries/x/0.tar"
        );
        for rel in ["../x", "entries//x", "/x", "entries/./x"] {
            assert!(VolumeStepFileStore::path_in(&volume, rel).is_err(), "{rel}");
        }
    }
}

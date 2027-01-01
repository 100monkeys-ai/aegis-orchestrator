// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a run made for a person stays theirs when the run's own volume is
//! deleted (AEGIS ADR-005 I8), over a real FSAL on a local directory.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use aegis_orchestrator_core::application::file_operations_service::{
    FileOperationsError, FileOperationsService, FilePlace, KeepsMadeFiles, MadeFiles,
};
use aegis_orchestrator_core::application::user_volume_service::UserVolumeService;
use aegis_orchestrator_core::application::volume_manager::StandardVolumeService;
use aegis_orchestrator_core::domain::agent::AgentId;
use aegis_orchestrator_core::domain::events::StorageEvent;
use aegis_orchestrator_core::domain::execution::{
    Execution, ExecutionId, ExecutionInput, ProducedFile,
};
use aegis_orchestrator_core::domain::fsal::{AegisFSAL, EventPublisher, VolumeContextLookup};
use aegis_orchestrator_core::domain::iam::ZaruTier;
use aegis_orchestrator_core::domain::repository::{ExecutionRepository, VolumeRepository};
use aegis_orchestrator_core::domain::storage::{
    DirEntry, FileAttributes, FileHandle, OpenMode, StorageError, StorageProvider,
};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::volume::{
    StorageClass, StorageTierLimits, Volume, VolumeBackend, VolumeId, VolumeOwnership,
};
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::{
    InMemoryAgentRepository, InMemoryExecutionRepository, InMemoryVolumeRepository,
};
use aegis_orchestrator_core::infrastructure::storage::LocalHostStorageProvider;

const PERSON: &str = "u-made-files";
/// Another person of the same tenant.
const TEAMMATE: &str = "u-teammate";
const REPORT: &str = "/workspace/Müller 1/report.pdf";
/// Bytes no text holds.
const PDF: &[u8] = b"%PDF-1.7\n\xe2\xe3\xcf\xd3\x00\xff";

struct NoEvents;

#[async_trait]
impl EventPublisher for NoEvents {
    async fn publish_storage_event(&self, _: StorageEvent) {}
}

/// Every run still holds its registration of a volume, as one not over does.
struct Registered;

impl VolumeContextLookup for Registered {
    fn holds_registration(&self, _: VolumeId, _: ExecutionId) -> bool {
        true
    }
}

/// What happens once, at the second part of a file or a later one.
enum Mishap {
    WriteFails,
    WriteHangs,
    /// The file at the path holds these bytes from then on.
    Changes(PathBuf, Vec<u8>),
}

/// A local directory that notes the longest read, and may have a mishap.
struct Storage {
    inner: LocalHostStorageProvider,
    longest_read: AtomicUsize,
    mishap: parking_lot::Mutex<Option<Mishap>>,
}

#[async_trait]
impl StorageProvider for Storage {
    async fn create_directory(&self, path: &str) -> Result<(), StorageError> {
        self.inner.create_directory(path).await
    }
    async fn delete_directory(&self, path: &str) -> Result<(), StorageError> {
        self.inner.delete_directory(path).await
    }
    async fn set_quota(&self, path: &str, bytes: u64) -> Result<(), StorageError> {
        self.inner.set_quota(path, bytes).await
    }
    async fn get_usage(&self, path: &str) -> Result<u64, StorageError> {
        self.inner.get_usage(path).await
    }
    async fn health_check(&self) -> Result<(), StorageError> {
        self.inner.health_check().await
    }
    async fn open_file(&self, path: &str, mode: OpenMode) -> Result<FileHandle, StorageError> {
        self.inner.open_file(path, mode).await
    }
    async fn read_at(
        &self,
        handle: &FileHandle,
        offset: u64,
        length: usize,
    ) -> Result<Vec<u8>, StorageError> {
        self.longest_read.fetch_max(length, Ordering::Relaxed);
        if offset > 0 {
            let changes = |mishap: &mut Mishap| matches!(mishap, Mishap::Changes(..));
            let mishap = self.mishap.lock().take_if(changes);
            if let Some(Mishap::Changes(path, bytes)) = mishap {
                write_later(&path, &bytes);
            }
        }
        self.inner.read_at(handle, offset, length).await
    }
    async fn write_at(
        &self,
        handle: &FileHandle,
        offset: u64,
        data: &[u8],
    ) -> Result<usize, StorageError> {
        if offset > 0 {
            let stops = |mishap: &mut Mishap| !matches!(mishap, Mishap::Changes(..));
            let mishap = self.mishap.lock().take_if(stops);
            match mishap {
                Some(Mishap::WriteFails) => {
                    return Err(StorageError::IoError("the disk is gone".to_string()));
                }
                Some(Mishap::WriteHangs) => std::future::pending::<()>().await,
                _ => {}
            }
        }
        self.inner.write_at(handle, offset, data).await
    }
    async fn close_file(&self, handle: &FileHandle) -> Result<(), StorageError> {
        self.inner.close_file(handle).await
    }
    async fn stat(&self, path: &str) -> Result<FileAttributes, StorageError> {
        self.inner.stat(path).await
    }
    async fn readdir(&self, path: &str) -> Result<Vec<DirEntry>, StorageError> {
        self.inner.readdir(path).await
    }
    async fn create_file(&self, path: &str, mode: u32) -> Result<FileHandle, StorageError> {
        self.inner.create_file(path, mode).await
    }
    async fn delete_file(&self, path: &str) -> Result<(), StorageError> {
        self.inner.delete_file(path).await
    }
    async fn rename(&self, from: &str, to: &str) -> Result<(), StorageError> {
        self.inner.rename(from, to).await
    }
}

/// Write `bytes` to the file at `path`, as if some seconds later.
fn write_later(path: &Path, bytes: &[u8]) {
    std::fs::write(path, bytes).unwrap();
    let file = std::fs::File::options().write(true).open(path).unwrap();
    let later = std::time::SystemTime::now() + Duration::from_secs(10);
    file.set_modified(later).unwrap();
}

/// 5 MB and 3 bytes, no part of them like another.
fn a_long_file(seed: usize) -> Vec<u8> {
    (0..5 * MB + 3).map(|n| ((n + seed) % 251) as u8).collect()
}

const MB: usize = 1024 * 1024;

/// A person whose own `chat-attachments` volume takes `room` bytes.
struct World {
    _dir: tempfile::TempDir,
    root: PathBuf,
    storage: Arc<Storage>,
    tenant: TenantId,
    volumes: Arc<InMemoryVolumeRepository>,
    executions: Arc<InMemoryExecutionRepository>,
    files: Arc<FileOperationsService>,
    made: MadeFiles,
    own: VolumeId,
}

impl World {
    async fn with_room_for(room: u64) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tenant = TenantId::for_consumer_user(PERSON).unwrap();
        let volumes = Arc::new(InMemoryVolumeRepository::new());
        let executions = Arc::new(InMemoryExecutionRepository::new());
        let storage = Arc::new(Storage {
            inner: LocalHostStorageProvider::new(&root).unwrap(),
            longest_read: AtomicUsize::new(0),
            mishap: parking_lot::Mutex::new(None),
        });
        let fsal = AegisFSAL::new(
            storage.clone(),
            volumes.clone(),
            Arc::new(parking_lot::RwLock::new(HashMap::new())),
            Arc::new(NoEvents),
        );
        let fsal = Arc::new(fsal.with_volume_context_lookup(Arc::new(Registered)));
        let files = Arc::new(FileOperationsService::new(
            fsal,
            executions.clone(),
            Arc::new(InMemoryAgentRepository::new()),
        ));
        let bus = Arc::new(EventBus::with_default_capacity());
        let volume_service = StandardVolumeService::new(
            volumes.clone(),
            storage.clone(),
            bus.clone(),
            "http://localhost:8888".to_string(),
            "local_host",
        )
        .unwrap();
        let made = MadeFiles {
            files: files.clone(),
            volumes: Arc::new(UserVolumeService::new(
                volumes.clone(),
                Arc::new(volume_service),
                bus,
                StorageTierLimits::default(),
            )),
        };
        let mut world = Self {
            _dir: dir,
            root,
            storage,
            tenant,
            volumes,
            executions,
            files,
            made,
            own: VolumeId::new(),
        };
        let theirs = VolumeOwnership::persistent(PERSON);
        world.own = world
            .volume("chat-attachments", StorageClass::persistent(), room, theirs)
            .await;
        // Another volume of theirs takes all their plan gives, or the one
        // above would be fitted to what the plan leaves.
        let plan = StorageTierLimits::default().limits[&ZaruTier::Free].total_storage_bytes;
        let theirs = VolumeOwnership::persistent(PERSON);
        world
            .volume("documents", StorageClass::persistent(), plan, theirs)
            .await;
        world
    }

    async fn volume(
        &self,
        name: &str,
        class: StorageClass,
        size: u64,
        ownership: VolumeOwnership,
    ) -> VolumeId {
        let id = VolumeId::new();
        let mut volume = Volume::new(
            name.to_string(),
            self.tenant.clone(),
            class,
            VolumeBackend::HostPath {
                path: PathBuf::from(format!("/hosts/{id}")),
            },
            size,
            ownership,
        )
        .unwrap();
        volume.id = id;
        volume.mark_available().unwrap();
        self.volumes.save(&volume).await.unwrap();
        std::fs::create_dir_all(self.root.join(format!("hosts/{id}"))).unwrap();
        id
    }

    /// A completed run of the person that left `bytes` at [`REPORT`] in its
    /// own volume, and that volume.
    async fn run(&self, bytes: &[u8]) -> (Execution, VolumeId) {
        let input = ExecutionInput {
            intent: None,
            input: serde_json::json!({}),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        };
        let mut run = Execution::new(AgentId::new(), input, 1, "zaru-free".to_string());
        run.tenant_id = self.tenant.clone();
        run.initiating_user_sub = Some(PERSON.to_string());
        let own = VolumeOwnership::execution(run.id);
        let volume = self
            .volume("workspace", StorageClass::ephemeral_hours(1), 1024, own)
            .await;
        let file = self
            .root
            .join(format!("hosts/{volume}/Müller 1/report.pdf"));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, bytes).unwrap();
        run.start();
        run.start_iteration("act".to_string()).unwrap();
        run.complete_iteration("done".to_string());
        let made = ProducedFile {
            path: REPORT.to_string(),
            size_bytes: bytes.len() as u64,
            content_type: "application/pdf".to_string(),
            volume_id: Some(volume),
            path_in_volume: Some("/Müller 1/report.pdf".to_string()),
            declared: true,
        };
        run.store_produced_files(1, vec![made]).unwrap();
        run.complete();
        self.executions
            .save_for_tenant(&self.tenant, &run)
            .await
            .unwrap();
        (run, volume)
    }

    /// The clean-up of a volume whose time is over.
    async fn expire(&self, volume: VolumeId) {
        self.volumes.delete(volume).await.unwrap();
        std::fs::remove_dir_all(self.root.join(format!("hosts/{volume}"))).unwrap();
    }

    async fn read(&self, run: &Execution) -> Result<Vec<u8>, FileOperationsError> {
        self.read_as(Some(PERSON), run).await
    }

    async fn read_as(
        &self,
        person: Option<&str>,
        run: &Execution,
    ) -> Result<Vec<u8>, FileOperationsError> {
        self.files
            .read_file_for_execution(run.id, &self.tenant, person, "Müller 1/report.pdf")
            .await
            .map(|content| content.data)
    }

    async fn place(&self, run: &Execution) -> FilePlace {
        self.place_as(Some(PERSON), run).await
    }

    async fn place_as(&self, person: Option<&str>, run: &Execution) -> FilePlace {
        self.files
            .place_of_made_file(run.id, &self.tenant, person, "Müller 1/report.pdf")
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn a_file_a_run_made_outlives_the_runs_volume_in_the_persons_own_files() {
    let w = World::with_room_for(1024).await;
    let (run, volume) = w.run(PDF).await;

    w.made.keep(&run).await;
    w.expire(volume).await;

    assert_eq!(w.read(&run).await.unwrap(), PDF);
    let id = run.id.0.simple().to_string();
    let folder = format!("made/{}-{}", run.started_at.format("%Y-%m-%d"), &id[..8]);
    let copy = format!("hosts/{}/{folder}/Müller 1/report.pdf", w.own);
    assert_eq!(std::fs::read(w.root.join(copy)).unwrap(), PDF);
    let folder = format!("chat-attachments/{folder}");
    assert_eq!(w.place(&run).await, FilePlace::Kept { folder });
}

/// The copy is in the starter's own files, so it is read, and told of, for
/// the starter alone (DEC-79 clause 2). Anybody else is answered from the
/// run's own volume, and once that is gone there is nothing.
#[tokio::test]
async fn the_copy_in_the_starters_own_files_is_answered_to_the_starter_alone() {
    let w = World::with_room_for(1024).await;
    let (run, volume) = w.run(PDF).await;
    w.made.keep(&run).await;

    for person in [Some(TEAMMATE), None] {
        let place = w.place_as(person, &run).await;
        assert!(
            matches!(place, FilePlace::Temporary { no_room: false, .. }),
            "{person:?}: {place:?}"
        );
    }

    w.expire(volume).await;
    for person in [Some(TEAMMATE), None] {
        assert_eq!(
            w.place_as(person, &run).await,
            FilePlace::Gone,
            "{person:?}"
        );
        let read = w.read_as(person, &run).await;
        assert!(
            matches!(read, Err(FileOperationsError::NotFound(_))),
            "{person:?}: {read:?}"
        );
    }
    assert_eq!(w.read(&run).await.unwrap(), PDF);
    assert!(matches!(w.place(&run).await, FilePlace::Kept { .. }));
}

/// That the starter's storage is full is the starter's to know.
#[tokio::test]
async fn only_the_starter_is_told_that_their_storage_has_no_room() {
    let w = World::with_room_for(4).await;
    let (run, _) = w.run(PDF).await;
    w.made.keep(&run).await;

    for (person, told) in [(Some(PERSON), true), (Some(TEAMMATE), false), (None, false)] {
        let place = w.place_as(person, &run).await;
        assert!(
            matches!(place, FilePlace::Temporary { no_room, .. } if no_room == told),
            "{person:?}: {place:?}"
        );
    }
}

/// A run may leave its file on a person's persistent volume that it mounts.
/// The file is read by that person alone, through the run too.
#[tokio::test]
async fn a_runs_file_on_a_persons_persistent_volume_is_read_by_that_person_alone() {
    let w = World::with_room_for(1024).await;
    let (run, id) = w.run(PDF).await;
    let mut volume = w.volumes.find_by_id(id).await.unwrap().unwrap();
    volume.ownership = VolumeOwnership::persistent(PERSON);
    w.volumes.save(&volume).await.unwrap();

    assert_eq!(w.read(&run).await.unwrap(), PDF);
    for person in [Some(TEAMMATE), None] {
        assert_eq!(
            w.place_as(person, &run).await,
            FilePlace::Gone,
            "{person:?}"
        );
        let read = w.read_as(person, &run).await;
        assert!(
            matches!(read, Err(FileOperationsError::NotFound(_))),
            "{person:?}: {read:?}"
        );
    }
}

#[tokio::test]
async fn a_file_of_the_same_name_from_another_run_changes_no_earlier_one() {
    let w = World::with_room_for(1024).await;
    let (first, _) = w.run(PDF).await;
    w.made.keep(&first).await;
    let (second, _) = w.run(b"%PDF-1.7 changed").await;
    w.made.keep(&second).await;

    assert_eq!(w.read(&first).await.unwrap(), PDF);
    assert_eq!(w.read(&second).await.unwrap(), b"%PDF-1.7 changed");
}

#[tokio::test]
async fn without_room_the_file_can_be_fetched_until_the_runs_volume_goes() {
    let w = World::with_room_for(4).await;
    let (run, volume) = w.run(PDF).await;

    w.made.keep(&run).await;

    assert_eq!(w.read(&run).await.unwrap(), PDF);
    let until = w
        .volumes
        .find_by_id(volume)
        .await
        .unwrap()
        .unwrap()
        .expires_at;
    assert!(until.is_some(), "the run's volume never expires");
    let no_room = true;
    assert_eq!(w.place(&run).await, FilePlace::Temporary { until, no_room });

    w.expire(volume).await;
    assert_eq!(w.place(&run).await, FilePlace::Gone);
    let gone = w.read(&run).await;
    assert!(matches!(gone, Err(FileOperationsError::NotFound(_))));
}

/// The place in the person's own files where the copy of [`REPORT`] is.
fn copy_of(w: &World, run: &Execution) -> PathBuf {
    let id = run.id.0.simple().to_string();
    let folder = format!("made/{}-{}", run.started_at.format("%Y-%m-%d"), &id[..8]);
    w.root
        .join(format!("hosts/{}/{folder}/Müller 1/report.pdf", w.own))
}

/// A copy that was stopped when its file had just been created stays empty.
#[tokio::test]
async fn an_empty_copy_does_not_pass_for_a_file_that_was_not_empty() {
    let w = World::with_room_for(1024).await;
    let (run, volume) = w.run(PDF).await;
    w.made.keep(&run).await;
    let copy = copy_of(&w, &run);
    std::fs::write(&copy, b"").unwrap();

    assert_eq!(w.read(&run).await.unwrap(), PDF);
    let place = w.place(&run).await;
    assert!(matches!(place, FilePlace::Temporary { .. }), "{place:?}");

    // Copied again, it is whole.
    w.made.keep(&run).await;
    assert_eq!(std::fs::read(&copy).unwrap(), PDF);
    let place = w.place(&run).await;
    assert!(matches!(place, FilePlace::Kept { .. }), "{place:?}");

    std::fs::write(&copy, b"").unwrap();
    w.expire(volume).await;
    assert_eq!(w.place(&run).await, FilePlace::Gone);
    let gone = w.read(&run).await;
    assert!(
        matches!(gone, Err(FileOperationsError::NotFound(_))),
        "{gone:?}"
    );
}

/// A file the run made empty, and a copy the person has changed since.
#[tokio::test]
async fn a_copy_that_is_as_it_should_be_is_the_file_whatever_its_size() {
    let w = World::with_room_for(1024).await;
    for (made, now) in [(&b""[..], &b""[..]), (PDF, &b"mine"[..])] {
        let (run, _) = w.run(made).await;
        w.made.keep(&run).await;
        std::fs::write(copy_of(&w, &run), now).unwrap();

        assert_eq!(w.read(&run).await.unwrap(), now);
        let place = w.place(&run).await;
        assert!(matches!(place, FilePlace::Kept { .. }), "{place:?}");
    }
}

#[tokio::test]
async fn a_long_file_is_copied_a_part_at_a_time() {
    let w = World::with_room_for(6 * MB as u64).await;
    let film = a_long_file(0);
    let (run, volume) = w.run(&film).await;

    w.made.keep(&run).await;

    let longest = w.storage.longest_read.load(Ordering::Relaxed);
    assert!(longest <= 2 * MB, "{longest} bytes at once");
    w.expire(volume).await;
    assert!(w.read(&run).await.unwrap() == film, "the copy is changed");
}

#[tokio::test]
async fn an_empty_file_is_kept() {
    let w = World::with_room_for(1024).await;
    let (run, volume) = w.run(b"").await;

    w.made.keep(&run).await;
    w.expire(volume).await;

    assert_eq!(w.read(&run).await.unwrap(), b"");
}

#[tokio::test]
async fn a_copy_that_breaks_off_leaves_nothing_behind() {
    let w = World::with_room_for(6 * MB as u64).await;
    let (run, _) = w.run(&a_long_file(0)).await;
    *w.storage.mishap.lock() = Some(Mishap::WriteFails);

    w.made.keep(&run).await;

    assert!(w.storage.mishap.lock().is_none(), "no write failed");
    let place = w.place(&run).await;
    assert!(matches!(place, FilePlace::Temporary { .. }), "{place:?}");
    let left = files_below(&w.root.join(format!("hosts/{}", w.own)));
    assert!(left.is_empty(), "{left:?}");
}

/// Every file in `folder` and the folders below it.
fn files_below(folder: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(files_below(&path));
        } else {
            files.push(path);
        }
    }
    files
}

/// A run's end waits for the copy only so long, and then stops it.
#[tokio::test]
async fn a_copy_that_is_stopped_does_not_pass_for_the_file() {
    let w = World::with_room_for(6 * MB as u64).await;
    let (run, _) = w.run(&a_long_file(0)).await;
    *w.storage.mishap.lock() = Some(Mishap::WriteHangs);

    let kept = tokio::time::timeout(Duration::from_secs(1), w.made.keep(&run)).await;

    assert!(kept.is_err(), "the copy was not stopped");
    let place = w.place(&run).await;
    assert!(matches!(place, FilePlace::Temporary { .. }), "{place:?}");
}

#[tokio::test]
async fn a_file_that_changes_while_it_is_copied_is_kept_as_it_is_then() {
    let w = World::with_room_for(6 * MB as u64).await;
    let (run, volume) = w.run(&a_long_file(0)).await;
    let path = w.root.join(format!("hosts/{volume}/Müller 1/report.pdf"));
    let changed = a_long_file(7);
    *w.storage.mishap.lock() = Some(Mishap::Changes(path, changed.clone()));

    w.made.keep(&run).await;
    w.expire(volume).await;

    let kept = w.read(&run).await.unwrap();
    assert!(kept == changed, "the copy is not the file as it is");
}

#[tokio::test]
async fn a_run_nobody_started_leaves_nothing_in_anybodys_files() {
    let w = World::with_room_for(1024).await;
    let (mut run, _) = w.run(PDF).await;
    run.initiating_user_sub = None;

    w.made.keep(&run).await;

    let own = std::fs::read_dir(w.root.join(format!("hosts/{}", w.own))).unwrap();
    assert_eq!(own.count(), 0);
}

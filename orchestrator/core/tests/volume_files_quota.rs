// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A person's file writes are held to the volume's quota
//!
//! Regression (aegis-architecture ITEM-87, AEGIS ADR-079 SD2 and clause 8):
//! `FileOperationsService` authorized a write with
//! `AegisFSAL::authorize_for_user` and then wrote straight to the storage
//! provider, so the Workshop's uploads and `aegis.file.write` skipped the
//! FSAL's usage ledger: a person could write past their volume's quota, and a
//! write was admitted when the volume's usage could not be read.
//!
//! These tests drive `FileOperationsService` as the upload route and the
//! file tools call it, over a real FSAL on the local host provider: a write
//! to a volume whose usage cannot be read is refused with the sentence and
//! leaves no file; a write past the quota is refused and leaves no file; an
//! admitted write is counted, so a later write that would pass the quota is
//! refused; and a deleted file's bytes are free again.
//!
//! # Architecture
//!
//! - **Layer:** Core System
//! - **Purpose:** Quota enforcement of the volume file API's service

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;

use aegis_orchestrator_core::application::file_operations_service::{
    FileOperationsError, FileOperationsService,
};
use aegis_orchestrator_core::domain::events::StorageEvent;
use aegis_orchestrator_core::domain::fsal::{AegisFSAL, EventPublisher};
use aegis_orchestrator_core::domain::repository::VolumeRepository;
use aegis_orchestrator_core::domain::storage::USAGE_UNREADABLE;
use aegis_orchestrator_core::domain::storage::{
    DirEntry, FileAttributes, FileHandle, OpenMode, StorageError, StorageProvider,
};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::volume::{
    StorageClass, Volume, VolumeBackend, VolumeId, VolumeOwnership,
};
use aegis_orchestrator_core::infrastructure::repositories::{
    InMemoryAgentRepository, InMemoryExecutionRepository, InMemoryVolumeRepository,
};
use aegis_orchestrator_core::infrastructure::storage::LocalHostStorageProvider;

struct NoEvents;

#[async_trait]
impl EventPublisher for NoEvents {
    async fn publish_storage_event(&self, _: StorageEvent) {}
}

const OWNER: &str = "u-q87";

fn tenant() -> TenantId {
    TenantId::for_consumer_user(OWNER).unwrap()
}

/// The host directory storage, whose usage reading fails when `unreadable`
/// (a filer that answers 500, a walk past its bound), and which creates a
/// directory that exists as the production store does.
struct Storage {
    inner: LocalHostStorageProvider,
    unreadable: bool,
}

#[async_trait]
impl StorageProvider for Storage {
    async fn create_directory(&self, path: &str) -> Result<(), StorageError> {
        match self.inner.create_directory(path).await {
            Err(StorageError::AlreadyExists(_)) => Ok(()),
            other => other,
        }
    }
    async fn delete_directory(&self, path: &str) -> Result<(), StorageError> {
        self.inner.delete_directory(path).await
    }
    async fn set_quota(&self, path: &str, bytes: u64) -> Result<(), StorageError> {
        self.inner.set_quota(path, bytes).await
    }
    async fn get_usage(&self, path: &str) -> Result<u64, StorageError> {
        if self.unreadable {
            return Err(StorageError::UsageUnreadable(
                "the stand-in filer answered HTTP 500".to_string(),
            ));
        }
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
        self.inner.read_at(handle, offset, length).await
    }
    async fn write_at(
        &self,
        handle: &FileHandle,
        offset: u64,
        data: &[u8],
    ) -> Result<usize, StorageError> {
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

/// The service over the host storage rooted at a scratch directory, with one
/// persistent volume of `OWNER` whose quota is `size_limit_bytes`.
struct World {
    _dir: tempfile::TempDir,
    volume_root: PathBuf,
    volume_id: VolumeId,
    service: FileOperationsService,
}

impl World {
    async fn new(size_limit_bytes: u64, unreadable: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let volumes = Arc::new(InMemoryVolumeRepository::new());
        let id = VolumeId::new();
        let mut volume = Volume::new(
            "workspace".to_string(),
            tenant(),
            StorageClass::persistent(),
            VolumeBackend::HostPath {
                path: PathBuf::from(format!("/hosts/{id}")),
            },
            size_limit_bytes,
            VolumeOwnership::persistent(OWNER),
        )
        .unwrap();
        volume.id = id;
        volume.mark_available().unwrap();
        volumes.save(&volume).await.unwrap();
        let volume_root = root.join(format!("hosts/{id}"));
        std::fs::create_dir_all(&volume_root).unwrap();
        let fsal = Arc::new(AegisFSAL::new(
            Arc::new(Storage {
                inner: LocalHostStorageProvider::new(&root).unwrap(),
                unreadable,
            }),
            volumes as Arc<dyn VolumeRepository>,
            Arc::new(parking_lot::RwLock::new(HashMap::new())),
            Arc::new(NoEvents),
        ));
        let service = FileOperationsService::new(
            fsal,
            Arc::new(InMemoryExecutionRepository::new()),
            Arc::new(InMemoryAgentRepository::new()),
        );
        Self {
            _dir: dir,
            volume_root,
            volume_id: id,
            service,
        }
    }

    async fn write(&self, path: &str, data: &[u8]) -> Result<(), FileOperationsError> {
        self.service
            .write_file(&self.volume_id, &tenant(), OWNER, path, data, 1024)
            .await
    }

    fn holds(&self, path: &str) -> bool {
        self.volume_root.join(path.trim_start_matches('/')).exists()
    }
}

#[tokio::test]
async fn a_write_to_a_volume_whose_usage_cannot_be_read_is_refused_with_the_sentence() {
    let world = World::new(1024 * 1024, true).await;

    let result = world.write("/notes.txt", b"hello").await;

    match result {
        Err(FileOperationsError::Fsal(cause)) if cause.ends_with(USAGE_UNREADABLE) => {}
        other => panic!(
            "a write whose volume's usage could not be read was not refused with \
             \"{USAGE_UNREADABLE}\": {other:?}"
        ),
    }
    assert!(
        !world.holds("/notes.txt"),
        "the refused write left its file in the volume"
    );
}

#[tokio::test]
async fn a_write_past_the_volume_quota_is_refused() {
    let world = World::new(16, false).await;

    let result = world.write("/big.bin", &[7u8; 32]).await;

    match result {
        Err(FileOperationsError::Fsal(cause)) if cause.contains("quota exceeded") => {}
        other => panic!("a 32-byte write to a 16-byte volume was not refused: {other:?}"),
    }
    assert!(
        !world.holds("/big.bin"),
        "the refused write left its file in the volume"
    );
}

#[tokio::test]
async fn an_admitted_write_is_counted_against_the_quota() {
    let world = World::new(16, false).await;

    world
        .write("/a.txt", &[1u8; 10])
        .await
        .expect("a 10-byte write to an empty 16-byte volume is admitted");
    let second = world.write("/b.txt", &[2u8; 10]).await;

    match second {
        Err(FileOperationsError::Fsal(cause)) if cause.contains("quota exceeded") => {}
        other => panic!(
            "a second 10-byte write to a 16-byte volume holding 10 bytes was not refused: {other:?}"
        ),
    }
    assert!(world.holds("/a.txt"));
    assert!(!world.holds("/b.txt"));
}

#[tokio::test]
async fn rewriting_a_file_no_larger_is_admitted_on_a_full_volume() {
    let world = World::new(16, false).await;

    world.write("/a.txt", &[1u8; 16]).await.unwrap();
    world
        .write("/a.txt", &[3u8; 8])
        .await
        .expect("a rewrite that adds no bytes is never refused");
}

#[tokio::test]
async fn a_deleted_file_frees_its_bytes() {
    let world = World::new(16, false).await;

    world.write("/a.txt", &[1u8; 10]).await.unwrap();
    world
        .service
        .delete_path(&world.volume_id, &tenant(), OWNER, "/a.txt")
        .await
        .unwrap();
    world
        .write("/b.txt", &[2u8; 10])
        .await
        .expect("a write after the 10-byte file was deleted fits the 16-byte quota");
}

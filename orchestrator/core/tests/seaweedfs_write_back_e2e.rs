// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The write-back queue (ADR-036 Updates, storage step 4) against two
//! SeaweedFS 4.55 filers on one PostgreSQL store, as the deployment runs
//! them: what one filer's queue writes, the other filer serves whole, and
//! an entry stamped with a newer epoch refuses the older one's write. And a
//! volume's usage as a filer lists it: the bytes a person wrote.
//!
//! Run with `AEGIS_SEAWEEDFS_WRITE_BACK_E2E=1` and the filers at
//! `AEGIS_SEAWEEDFS_FILER_A` / `AEGIS_SEAWEEDFS_FILER_B`; CI starts them.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aegis_orchestrator_core::application::file_operations_service::FileOperationsService;
use aegis_orchestrator_core::application::user_volume_service::UserVolumeService;
use aegis_orchestrator_core::application::volume_manager::{
    CreateUserVolumeCommand, StandardVolumeService,
};
use aegis_orchestrator_core::domain::events::StorageEvent;
use aegis_orchestrator_core::domain::fsal::{AegisFSAL, EventPublisher};
use aegis_orchestrator_core::domain::iam::ZaruTier;
use aegis_orchestrator_core::domain::storage::{FileType, OpenMode, StorageProvider};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::volume::{StorageTierLimits, VolumeId};
use aegis_orchestrator_core::domain::volume_lease::{Fence, LeaseEpoch, WriteBackLease, WriteMode};
use aegis_orchestrator_core::domain::write_back::{
    Applied, Content, FilerBatchPort, Mutation, WriteBack, CHUNK_SIZE,
};
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::{
    InMemoryAgentRepository, InMemoryExecutionRepository, InMemoryVolumeRepository,
};
use aegis_orchestrator_core::infrastructure::storage::SeaweedFSAdapter;

const ENABLE: &str = "AEGIS_SEAWEEDFS_WRITE_BACK_E2E";

fn filers() -> Option<(String, String)> {
    if std::env::var(ENABLE).as_deref() != Ok("1") {
        eprintln!("skipped: set {ENABLE}=1 with two filers on one store");
        return None;
    }
    let a = std::env::var("AEGIS_SEAWEEDFS_FILER_A").unwrap_or("http://localhost:8888".into());
    let b = std::env::var("AEGIS_SEAWEEDFS_FILER_B").unwrap_or("http://localhost:8889".into());
    Some((a, b))
}

struct Held(i64);

#[async_trait::async_trait]
impl WriteBackLease for Held {
    fn mode(&self, _volume: VolumeId) -> WriteMode {
        WriteMode::WriteBack(LeaseEpoch(self.0))
    }
    async fn fence(&self, _volume: VolumeId, _epoch: LeaseEpoch) -> Fence {
        Fence::Held {
            until: Instant::now() + Duration::from_secs(20),
        }
    }
    fn set_drained(&self, _volume: VolumeId, _drained: bool) {}
    async fn clear_to_read(&self, _volume: VolumeId) -> anyhow::Result<()> {
        Ok(())
    }
}

async fn read_all(storage: &SeaweedFSAdapter, path: &str, len: usize) -> Vec<u8> {
    let handle = storage.open_file(path, OpenMode::ReadOnly).await.unwrap();
    storage.read_at(&handle, 0, len + 1).await.unwrap()
}

#[tokio::test]
async fn a_batch_written_through_one_filer_is_served_whole_by_the_other() {
    let Some((a, b)) = filers() else { return };
    let writer = Arc::new(SeaweedFSAdapter::new(&a));
    let reader = SeaweedFSAdapter::new(&b);
    let root = format!("/aegis-write-back-e2e/{}", uuid::Uuid::new_v4());
    writer.create_directory(&root).await.unwrap();

    let volume = VolumeId::new();
    let queue = WriteBack::new(Arc::new(Held(5)), writer.clone());
    let big: Vec<u8> = (0..CHUNK_SIZE + 12_345).map(|i| (i % 251) as u8).collect();
    {
        let mut gate = queue.gate(volume).await.unwrap();
        gate.listed(&root, &[]);
        assert!(gate.try_create_directory(&format!("{root}/src")));
        assert!(gate.try_create_directory(&format!("{root}/src/deep")));
        for n in 0..200 {
            let path = format!("{root}/src/deep/f{n}.txt");
            assert!(gate.try_create_file(&path, 0o644));
            gate.try_write(&path, 0, format!("file {n}").as_bytes())
                .unwrap();
        }
        assert!(gate.try_create_file(&format!("{root}/big.bin"), 0o600));
        gate.try_write(&format!("{root}/big.bin"), 0, &big).unwrap();
    }
    let started = Instant::now();
    queue.sync(volume).await.unwrap();
    eprintln!(
        "203 entries and {} bytes in {:?}",
        big.len(),
        started.elapsed()
    );

    let listed = reader.readdir(&format!("{root}/src/deep")).await.unwrap();
    assert_eq!(listed.len(), 200);
    assert!(listed.iter().all(|e| e.file_type == FileType::File));
    assert_eq!(
        reader.stat(&format!("{root}/src")).await.unwrap().file_type,
        FileType::Directory
    );
    assert_eq!(
        read_all(&reader, &format!("{root}/src/deep/f17.txt"), 7).await,
        b"file 17"
    );
    let stat = reader.stat(&format!("{root}/big.bin")).await.unwrap();
    assert_eq!(stat.size, big.len() as u64);
    assert_eq!(
        read_all(&reader, &format!("{root}/big.bin"), big.len()).await,
        big
    );
}

#[tokio::test]
async fn a_file_made_of_pieces_is_served_whole_by_the_other_filer() {
    let Some((a, b)) = filers() else { return };
    let writer = SeaweedFSAdapter::new(&a);
    let reader = SeaweedFSAdapter::new(&b);
    let root = format!("/aegis-write-back-e2e/{}", uuid::Uuid::new_v4());
    writer.create_directory(&root).await.unwrap();
    let path = format!("{root}/0.tar");
    let bytes: Vec<u8> = (0..3_000_000).map(|i| (i % 251) as u8).collect();

    let mut pieces = Vec::new();
    for (n, part) in bytes.chunks(1_000_000).enumerate().rev() {
        let offset = n as u64 * 1_000_000;
        let piece = writer.store_piece(&path, offset, part.to_vec()).await;
        pieces.push(piece.unwrap());
    }
    writer.make_of_pieces(&path, 0o644, pieces).await.unwrap();

    let stat = reader.stat(&path).await.unwrap();
    assert_eq!((stat.size, stat.mode), (bytes.len() as u64, 0o644));
    assert!(read_all(&reader, &path, bytes.len()).await == bytes);
}

struct NoEvents;

#[async_trait::async_trait]
impl EventPublisher for NoEvents {
    async fn publish_storage_event(&self, _: StorageEvent) {}
}

/// A volume made and written as the volume API does it is listed with the
/// bytes written, a nested file's included, and the quota sums the same
/// (AEGIS ADR-079).
#[tokio::test]
async fn the_bytes_a_person_writes_are_the_volumes_used_bytes() {
    const OWNER: &str = "u-usage-e2e";
    let Some((a, _)) = filers() else { return };
    let tenant = TenantId::for_consumer_user(OWNER).unwrap();
    let storage = Arc::new(SeaweedFSAdapter::new(&a));
    let records = Arc::new(InMemoryVolumeRepository::new());
    let events = Arc::new(EventBus::with_default_capacity());
    let service = StandardVolumeService::new(
        records.clone(),
        storage.clone(),
        events.clone(),
        a,
        "seaweedfs",
    )
    .unwrap();
    let volumes = UserVolumeService::new(
        records.clone(),
        Arc::new(service),
        events,
        StorageTierLimits::default(),
    );
    let files = FileOperationsService::new(
        Arc::new(AegisFSAL::new(
            storage,
            records,
            Arc::new(parking_lot::RwLock::new(HashMap::new())),
            Arc::new(NoEvents),
        )),
        Arc::new(InMemoryExecutionRepository::new()),
        Arc::new(InMemoryAgentRepository::new()),
    );

    let volume = volumes
        .create_volume(CreateUserVolumeCommand {
            tenant_id: tenant.clone(),
            owner_user_id: OWNER.to_string(),
            label: "usage".to_string(),
            size_limit_bytes: 1024 * 1024,
            zaru_tier: ZaruTier::Free,
        })
        .await
        .unwrap();
    let listed = volumes
        .list_volumes_with_usage(&tenant, OWNER)
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].used_bytes, Some(0), "nothing is written yet");

    for (path, size) in [("/notes.txt", 3_000), ("/deep/more.bin", 12_345)] {
        files
            .write_file(&volume.id, &tenant, OWNER, path, &vec![7u8; size], 65_536)
            .await
            .unwrap();
    }

    let listed = volumes
        .list_volumes_with_usage(&tenant, OWNER)
        .await
        .unwrap();
    assert_eq!(listed[0].used_bytes, Some(15_345));
    let quota = volumes
        .get_quota_reading(&tenant, OWNER, &ZaruTier::Free)
        .await
        .unwrap();
    assert_eq!(quota.usage.total_bytes_used, 15_345);
    assert!(!quota.usage_incomplete);
}

#[tokio::test]
async fn an_entry_of_a_newer_epoch_refuses_the_older_holders_write() {
    let Some((a, b)) = filers() else { return };
    let old_holder = SeaweedFSAdapter::new(&a);
    let new_holder = SeaweedFSAdapter::new(&b);
    let root = format!("/aegis-write-back-e2e/{}", uuid::Uuid::new_v4());
    old_holder.create_directory(&root).await.unwrap();
    let deadline = || Instant::now() + Duration::from_secs(20);
    let file = |name: &str, data: &[u8]| Mutation::File {
        path: format!("{root}/{name}"),
        mode: 0o644,
        mtime: 1_700_000_000,
        content: Content::Inline(data.to_vec()),
    };

    // The new holder, at epoch 8, writes one file.
    let answers = new_holder
        .apply(LeaseEpoch(8), vec![file("taken", b"new")], deadline())
        .await
        .unwrap();
    assert_eq!(answers, vec![Applied::Done]);

    // The old holder, at epoch 7, flushes late: refused over the new
    // holder's file, applied where nothing is.
    let answers = old_holder
        .apply(
            LeaseEpoch(7),
            vec![file("taken", b"old"), file("free", b"old")],
            deadline(),
        )
        .await
        .unwrap();
    assert_eq!(answers, vec![Applied::Fenced, Applied::Done]);
    assert_eq!(
        read_all(&new_holder, &format!("{root}/taken"), 3).await,
        b"new"
    );

    // The holder's own later writes at its epoch go on.
    let answers = new_holder
        .apply(LeaseEpoch(8), vec![file("taken", b"newer")], deadline())
        .await
        .unwrap();
    assert_eq!(answers, vec![Applied::Done]);
    assert_eq!(
        read_all(&old_holder, &format!("{root}/taken"), 5).await,
        b"newer"
    );
}

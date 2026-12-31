// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
use std::path::PathBuf;

use async_trait::async_trait;

use super::*;
use crate::domain::events::StorageEvent;
use crate::domain::fsal::{AegisFSAL, EventPublisher};
use crate::domain::repository::VolumeRepository;
use crate::domain::volume::{StorageClass, Volume, VolumeBackend, VolumeOwnership};
use crate::infrastructure::repositories::{
    InMemoryAgentRepository, InMemoryExecutionRepository, InMemoryVolumeRepository,
};
use crate::infrastructure::storage::LocalHostStorageProvider;

const OWNER: &str = "u-uploads";
const PATH: &str = "film.bin";
const FILM: &[u8] = b"0123456789";
const PLAN: u64 = 1024;

struct NoEvents;

#[async_trait]
impl EventPublisher for NoEvents {
    async fn publish_storage_event(&self, _: StorageEvent) {}
}

/// A person's volume of `limit` bytes in a directory of this machine.
struct Person {
    _dir: tempfile::TempDir,
    root: PathBuf,
    volume: VolumeId,
    tenant: TenantId,
    service: Arc<FileOperationsService>,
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
        let fsal = Arc::new(AegisFSAL::new(
            Arc::new(LocalHostStorageProvider::new(dir.path()).unwrap()),
            volumes as Arc<dyn VolumeRepository>,
            Arc::new(parking_lot::RwLock::new(HashMap::new())),
            Arc::new(NoEvents),
        ));
        let service = Arc::new(FileOperationsService::new(
            fsal,
            Arc::new(InMemoryExecutionRepository::new()),
            Arc::new(InMemoryAgentRepository::new()),
        ));
        Self {
            _dir: dir,
            root,
            volume: id,
            tenant,
            service,
        }
    }

    async fn begin(&self, bytes: u64) -> Result<FileUpload, UploadError> {
        self.service
            .begin_file(&self.volume, &self.tenant, OWNER, PATH, bytes, PLAN)
            .await
    }

    /// Send the bytes of [`FILM`] from `offset` to `end` as one piece, which
    /// arrives three bytes at a time.
    async fn send(
        &self,
        upload_id: Uuid,
        offset: usize,
        end: usize,
    ) -> Result<u64, UploadPieceError> {
        let piece = UploadPiece {
            upload_id,
            path: PATH,
            offset: offset as u64,
            total: FILM.len() as u64,
            data: &[],
        };
        let mut upload = self
            .service
            .begin_piece(&self.volume, &self.tenant, OWNER, &piece, PLAN)
            .await
            .expect("the piece is begun");
        let mut parts = FILM[offset..end].chunks(3).peekable();
        loop {
            let part = parts.next().unwrap_or_default();
            let last = parts.peek().is_none();
            let received = upload.take(part, last).await?;
            if last {
                return Ok(received);
            }
        }
    }

    fn film(&self) -> Option<Vec<u8>> {
        std::fs::read(self.root.join(PATH)).ok()
    }

    fn names(&self) -> Vec<String> {
        std::fs::read_dir(&self.root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    }
}

fn places(limits: UploadLimits) -> UploadPlaces {
    UploadPlaces::with_limits(limits)
}

/// One upload at once for a person, four for the core.
fn one_each() -> UploadLimits {
    UploadLimits {
        per_person: 1,
        per_core: 4,
        asked_per_person: 8,
        wait: Duration::from_millis(50),
    }
}

#[tokio::test]
async fn a_file_of_several_parts_is_the_file_and_appears_with_the_last() {
    let person = Person::with_volume_of(1024).await;
    std::fs::write(person.root.join(PATH), b"old").unwrap();

    let mut upload = person.begin(10).await.unwrap();
    upload.take(&FILM[..4], false).await.unwrap();
    upload.take(&FILM[4..8], false).await.unwrap();
    assert_eq!(person.film().as_deref(), Some(&b"old"[..]));
    upload.take(&FILM[8..], true).await.unwrap();
    drop(upload);

    assert_eq!(person.film().as_deref(), Some(FILM));
    assert_eq!(person.names(), [PATH], "something is left over");
}

#[tokio::test]
async fn a_file_of_one_part_is_the_file() {
    let person = Person::with_volume_of(1024).await;
    for data in [FILM, b""] {
        let mut upload = person.begin(data.len() as u64).await.unwrap();
        upload.take(data, true).await.unwrap();
        assert_eq!(person.film().as_deref(), Some(data));
    }
}

#[tokio::test]
async fn an_upload_that_is_stopped_leaves_nothing() {
    let person = Person::with_volume_of(1024).await;
    let mut upload = person.begin(10).await.unwrap();
    upload.take(&FILM[..4], false).await.unwrap();
    assert_eq!(person.names().len(), 1, "nothing was gathered");
    drop(upload);

    tokio::time::timeout(Duration::from_secs(10), async {
        while !person.names().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the stopped upload left something");
}

#[tokio::test]
async fn an_upload_without_a_volume_or_room_is_not_begun() {
    let person = Person::with_volume_of(9).await;
    assert!(matches!(
        person.begin(10).await,
        Err(UploadError::File(FileOperationsError::QuotaExceeded { .. }))
    ));

    let service = &person.service;
    let elsewhere = VolumeId::new();
    assert!(matches!(
        service
            .begin_file(&elsewhere, &person.tenant, OWNER, PATH, 1, PLAN)
            .await,
        Err(UploadError::File(FileOperationsError::NotFound(_)))
    ));
    assert!(matches!(
        service
            .begin_file(&person.volume, &person.tenant, "u-other", PATH, 1, PLAN)
            .await,
        Err(UploadError::File(FileOperationsError::Unauthorized))
    ));
    assert!(person.names().is_empty());
}

#[tokio::test]
async fn a_piece_arrives_in_parts_and_may_be_sent_again() {
    let person = Person::with_volume_of(1024).await;
    let id = Uuid::new_v4();
    for (offset, end) in [(0, 4), (0, 4), (4, 10), (4, 10)] {
        let received = person.send(id, offset, end).await.unwrap();
        assert_eq!(received, end as u64);
    }
    assert_eq!(person.film().as_deref(), Some(FILM));
    assert_eq!(person.names(), [PATH], "something is left over");
}

#[tokio::test]
async fn a_piece_sent_again_needs_no_room_for_the_file_that_is_there() {
    let person = Person::with_volume_of(10).await;
    let id = Uuid::new_v4();
    for (offset, end) in [(0, 4), (4, 10), (4, 10)] {
        assert_eq!(person.send(id, offset, end).await.unwrap(), end as u64);
    }
}

#[tokio::test]
async fn a_piece_with_a_gap_before_it_is_refused_where_it_starts() {
    let person = Person::with_volume_of(1024).await;
    let refused = person.send(Uuid::new_v4(), 2, 10).await;
    assert!(
        matches!(
            refused,
            Err(UploadPieceError::OutOfOrder {
                offset: 2,
                received: 0
            })
        ),
        "{refused:?}"
    );
    assert!(person.names().is_empty());
}

#[tokio::test]
async fn a_person_has_so_many_places_and_another_person_their_own() {
    let places = places(one_each());
    let first = places.place("a").await.unwrap();
    assert!(matches!(places.place("a").await, Err(UploadError::Busy)));
    assert!(places.place("b").await.is_ok());

    drop(first);
    assert!(places.place("a").await.is_ok());
}

#[tokio::test]
async fn the_core_has_so_many_places_for_everybody() {
    let places = places(UploadLimits {
        per_core: 1,
        ..one_each()
    });
    let first = places.place("a").await.unwrap();
    assert!(matches!(places.place("b").await, Err(UploadError::Busy)));

    drop(first);
    assert!(places.place("b").await.is_ok());
}

#[tokio::test]
async fn an_upload_waits_for_a_place_and_only_so_many_wait() {
    let places = places(UploadLimits {
        asked_per_person: 2,
        wait: Duration::from_secs(10),
        ..one_each()
    });
    let first = places.place("a").await.unwrap();
    let second = places.place("a");
    tokio::pin!(second);
    assert!(futures::poll!(second.as_mut()).is_pending());
    let third = tokio::time::timeout(Duration::from_secs(5), places.place("a")).await;
    assert!(matches!(third, Ok(Err(UploadError::Busy))));

    drop(first);
    assert!(second.await.is_ok());
}

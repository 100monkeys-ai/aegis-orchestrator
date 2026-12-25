// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A volume file path never leaves its volume
//!
//! Regression (zaru ITEM-1516, AEGIS ADR-079 SD2): `PathSanitizer` read
//! `%2e%2e` and `..\x` as ordinary names, and the SeaweedFS provider built
//! each filer URL by joining strings, so the URL parser read `%2e%2e` as a
//! parent folder and `\` as a separator. With a token holding `volume:read`,
//! `GET /v1/volumes/<own>/files?path=%252e%252e` listed `/aegis/volumes/`,
//! the volume ids of every tenant, and the same prefix read, wrote, deleted
//! and moved another tenant's files.
//!
//! These tests drive `FileOperationsService` as the volume file routes call
//! it, over a real FSAL and the real SeaweedFS provider pointed at a stand-in
//! filer that answers every request with an error the test must never see:
//! each traversal form is refused as an invalid path, and the filer is asked
//! nothing.
//!
//! # Architecture
//!
//! - **Layer:** Core System
//! - **Purpose:** Path containment of the volume file API's service

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;

use aegis_orchestrator_core::application::file_operations_service::{
    FileOperationsError, FileOperationsService, MovePathError,
};
use aegis_orchestrator_core::domain::events::StorageEvent;
use aegis_orchestrator_core::domain::fsal::{AegisFSAL, EventPublisher};
use aegis_orchestrator_core::domain::repository::VolumeRepository;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::volume::{
    FilerEndpoint, StorageClass, Volume, VolumeBackend, VolumeId, VolumeOwnership,
};
use aegis_orchestrator_core::infrastructure::repositories::{
    InMemoryAgentRepository, InMemoryExecutionRepository, InMemoryVolumeRepository,
};
use aegis_orchestrator_core::infrastructure::storage::SeaweedFSAdapter;

struct NoEvents;

#[async_trait]
impl EventPublisher for NoEvents {
    async fn publish_storage_event(&self, _: StorageEvent) {}
}

const OWNER: &str = "u-1516";

fn tenant() -> TenantId {
    TenantId::for_consumer_user(OWNER).unwrap()
}

/// The traversal forms of the report: segments whose dots are
/// percent-encoded, which a URL parser reads as `..` and `.`, and
/// backslashes, which it reads as separators.
const TRAVERSALS: &[&str] = &[
    "%2e%2e",
    "%2e%2e/victim-volume/secret.txt",
    "%2E%2e/victim-volume/secret.txt",
    ".%2e/victim-volume/secret.txt",
    "%2e./victim-volume/secret.txt",
    "dir/%2e%2e/%2e%2e/victim-volume/secret.txt",
    "%2e/secret.txt",
    "..\\victim-volume\\secret.txt",
    "dir\\..\\..\\victim-volume\\secret.txt",
];

/// The service over one persistent SeaweedFS volume of `OWNER`, whose filer
/// is a stand-in that refuses everything.
struct World {
    server: mockito::ServerGuard,
    volume_id: VolumeId,
    service: FileOperationsService,
}

impl World {
    async fn new() -> Self {
        let server = mockito::Server::new_async().await;
        let volumes = Arc::new(InMemoryVolumeRepository::new());
        let id = VolumeId::new();
        let mut volume = Volume::new(
            "workspace".to_string(),
            tenant(),
            StorageClass::persistent(),
            VolumeBackend::seaweedfs(
                FilerEndpoint::new(server.url()).unwrap(),
                format!("/aegis/volumes/{id}"),
            ),
            1024 * 1024,
            VolumeOwnership::persistent(OWNER),
        )
        .unwrap();
        volume.id = id;
        volume.mark_available().unwrap();
        volumes.save(&volume).await.unwrap();
        let fsal = Arc::new(AegisFSAL::new(
            Arc::new(SeaweedFSAdapter::new(server.url())),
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
            server,
            volume_id: id,
            service,
        }
    }

    /// Every request the filer could be sent, each answered with an error
    /// and expected never.
    async fn filer_asked_nothing(&mut self) -> Vec<mockito::Mock> {
        let mut mocks = Vec::new();
        for method in ["HEAD", "GET", "PUT", "POST", "DELETE"] {
            mocks.push(
                self.server
                    .mock(method, mockito::Matcher::Any)
                    .with_status(599)
                    .expect(0)
                    .create_async()
                    .await,
            );
        }
        mocks
    }
}

fn assert_refused(result: Result<(), FileOperationsError>, operation: &str, path: &str) {
    assert!(
        matches!(result, Err(FileOperationsError::InvalidPath(_))),
        "{operation} of {path:?} was not refused as an invalid path: {result:?}"
    );
}

/// The file error of a refused move: a traversal is refused as a path, before
/// anyone looks whether the target is taken.
fn file_error(refused: MovePathError) -> FileOperationsError {
    match refused {
        MovePathError::File(error) => error,
        MovePathError::Taken(path) => panic!("a move was refused because {path:?} is taken"),
    }
}

async fn assert_filer_asked_nothing(mocks: Vec<mockito::Mock>) {
    for mock in mocks {
        mock.assert_async().await;
    }
}

#[tokio::test]
async fn a_listing_of_a_traversal_is_refused_and_asks_the_filer_nothing() {
    let mut world = World::new().await;
    let mocks = world.filer_asked_nothing().await;
    for path in TRAVERSALS {
        let result = world
            .service
            .list_directory(&world.volume_id, &tenant(), OWNER, path)
            .await
            .map(|_| ());
        assert_refused(result, "a listing", path);
    }
    assert_filer_asked_nothing(mocks).await;
}

#[tokio::test]
async fn a_read_of_a_traversal_is_refused_and_asks_the_filer_nothing() {
    let mut world = World::new().await;
    let mocks = world.filer_asked_nothing().await;
    for path in TRAVERSALS {
        let read = world
            .service
            .read_file(&world.volume_id, &tenant(), OWNER, path)
            .await
            .map(|_| ());
        assert_refused(read, "a read", path);
        let attributes = world
            .service
            .get_attributes(&world.volume_id, &tenant(), OWNER, path)
            .await
            .map(|_| ());
        assert_refused(attributes, "a stat", path);
    }
    assert_filer_asked_nothing(mocks).await;
}

#[tokio::test]
async fn a_write_or_mkdir_at_a_traversal_is_refused_and_asks_the_filer_nothing() {
    let mut world = World::new().await;
    let mocks = world.filer_asked_nothing().await;
    for path in TRAVERSALS {
        let write = world
            .service
            .write_file(&world.volume_id, &tenant(), OWNER, path, b"planted", 1024)
            .await;
        assert_refused(write, "a write", path);
        let mkdir = world
            .service
            .create_directory(&world.volume_id, &tenant(), OWNER, path)
            .await;
        assert_refused(mkdir, "a mkdir", path);
    }
    assert_filer_asked_nothing(mocks).await;
}

#[tokio::test]
async fn a_delete_or_move_of_a_traversal_is_refused_and_asks_the_filer_nothing() {
    let mut world = World::new().await;
    let mocks = world.filer_asked_nothing().await;
    for path in TRAVERSALS {
        let delete = world
            .service
            .delete_path(&world.volume_id, &tenant(), OWNER, path)
            .await;
        assert_refused(delete, "a delete", path);
        let move_from = world
            .service
            .move_path(&world.volume_id, &tenant(), OWNER, path, "mine.txt", false)
            .await
            .map_err(file_error);
        assert_refused(move_from, "a move from", path);
        let move_to = world
            .service
            .move_path(&world.volume_id, &tenant(), OWNER, "mine.txt", path, false)
            .await
            .map_err(file_error);
        assert_refused(move_to, "a move to", path);
    }
    assert_filer_asked_nothing(mocks).await;
}

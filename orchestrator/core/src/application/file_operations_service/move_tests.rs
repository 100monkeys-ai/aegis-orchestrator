// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A move never replaces what is at its target unless it is told to
//! (aegis-architecture ITEM-97), on a volume in a directory of this machine.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;

use super::{FileOperationsError, FileOperationsService, MovePathError};
use crate::domain::events::StorageEvent;
use crate::domain::fsal::{AegisFSAL, EventPublisher};
use crate::domain::repository::VolumeRepository;
use crate::domain::tenant::TenantId;
use crate::domain::volume::{StorageClass, Volume, VolumeBackend, VolumeId, VolumeOwnership};
use crate::infrastructure::repositories::{
    InMemoryAgentRepository, InMemoryExecutionRepository, InMemoryVolumeRepository,
};
use crate::infrastructure::storage::LocalHostStorageProvider;

const OWNER: &str = "u-item-97-move";

struct NoEvents;

#[async_trait]
impl EventPublisher for NoEvents {
    async fn publish_storage_event(&self, _: StorageEvent) {}
}

/// A volume of [`OWNER`] that holds `a.txt`, `b.txt` and the folder `old`
/// with `old/c.txt`, each file holding its own name.
struct Person {
    _dir: tempfile::TempDir,
    root: PathBuf,
    volume: VolumeId,
    tenant: TenantId,
    service: FileOperationsService,
}

impl Person {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let tenant = TenantId::for_consumer_user(OWNER).unwrap();
        let id = VolumeId::new();
        let mut volume = Volume::new(
            "papers".to_string(),
            tenant.clone(),
            StorageClass::persistent(),
            VolumeBackend::HostPath {
                path: PathBuf::from(format!("/hosts/{id}")),
            },
            1024,
            VolumeOwnership::persistent(OWNER),
        )
        .unwrap();
        volume.id = id;
        volume.mark_available().unwrap();
        let volumes = Arc::new(InMemoryVolumeRepository::new());
        volumes.save(&volume).await.unwrap();
        let root = dir.path().join(format!("hosts/{id}"));
        std::fs::create_dir_all(root.join("old")).unwrap();
        for name in ["a.txt", "b.txt", "old/c.txt"] {
            std::fs::write(root.join(name), name).unwrap();
        }
        let fsal = Arc::new(AegisFSAL::new(
            Arc::new(LocalHostStorageProvider::new(dir.path()).unwrap()),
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
            root,
            volume: id,
            tenant,
            service,
        }
    }

    async fn moves(&self, from: &str, to: &str, replace: bool) -> Result<(), MovePathError> {
        self.service
            .move_path(&self.volume, &self.tenant, OWNER, from, to, replace)
            .await
    }

    fn text(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(self.root.join(path)).ok()
    }
}

#[tokio::test]
async fn a_move_onto_a_file_is_refused_and_changes_neither() {
    let person = Person::new().await;

    let refused = person.moves("/a.txt", "/b.txt", false).await;

    assert!(
        matches!(&refused, Err(MovePathError::Taken(path)) if path == "/b.txt"),
        "{refused:?}"
    );
    assert_eq!(person.text("a.txt").as_deref(), Some("a.txt"));
    assert_eq!(person.text("b.txt").as_deref(), Some("b.txt"));
}

#[tokio::test]
async fn a_move_told_to_replace_replaces_the_file() {
    let person = Person::new().await;

    person.moves("/a.txt", "/b.txt", true).await.unwrap();

    assert_eq!(person.text("a.txt"), None);
    assert_eq!(person.text("b.txt").as_deref(), Some("a.txt"));
}

#[tokio::test]
async fn a_folder_is_never_replaced() {
    let person = Person::new().await;

    for replace in [false, true] {
        let refused = person.moves("/a.txt", "/old", replace).await;
        assert!(
            matches!(refused, Err(MovePathError::Taken(_))),
            "{refused:?}"
        );
    }
    assert_eq!(person.text("a.txt").as_deref(), Some("a.txt"));
    assert_eq!(person.text("old/c.txt").as_deref(), Some("old/c.txt"));
}

#[tokio::test]
async fn a_move_to_a_free_name_needs_no_word_and_a_missing_source_is_not_found() {
    let person = Person::new().await;

    person.moves("/a.txt", "/old/a.txt", false).await.unwrap();
    assert_eq!(person.text("old/a.txt").as_deref(), Some("a.txt"));

    let missing = person.moves("/a.txt", "/d.txt", false).await;
    assert!(
        matches!(
            missing,
            Err(MovePathError::File(FileOperationsError::NotFound(_)))
        ),
        "{missing:?}"
    );
}

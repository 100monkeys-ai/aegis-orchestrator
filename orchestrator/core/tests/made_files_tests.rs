// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a run made for a person stays theirs when the run's own volume is
//! deleted (AEGIS ADR-005 I8), over a real FSAL on a local directory.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;

use aegis_orchestrator_core::application::file_operations_service::{
    FileOperationsError, FileOperationsService, FilePlace, KeepsMadeFiles, MadeFiles,
};
use aegis_orchestrator_core::application::user_volume_service::UserVolumeService;
use aegis_orchestrator_core::application::volume_manager::StandardVolumeService;
use aegis_orchestrator_core::domain::agent::AgentId;
use aegis_orchestrator_core::domain::events::StorageEvent;
use aegis_orchestrator_core::domain::execution::{Execution, ExecutionInput, ProducedFile};
use aegis_orchestrator_core::domain::fsal::{AegisFSAL, EventPublisher};
use aegis_orchestrator_core::domain::repository::{ExecutionRepository, VolumeRepository};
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
const REPORT: &str = "/workspace/Müller 1/report.pdf";
/// Bytes no text holds.
const PDF: &[u8] = b"%PDF-1.7\n\xe2\xe3\xcf\xd3\x00\xff";

struct NoEvents;

#[async_trait]
impl EventPublisher for NoEvents {
    async fn publish_storage_event(&self, _: StorageEvent) {}
}

/// A person whose own `chat-attachments` volume takes `room` bytes.
struct World {
    _dir: tempfile::TempDir,
    root: PathBuf,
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
        let storage = Arc::new(LocalHostStorageProvider::new(&root).unwrap());
        let fsal = Arc::new(AegisFSAL::new(
            storage.clone(),
            volumes.clone(),
            Arc::new(parking_lot::RwLock::new(HashMap::new())),
            Arc::new(NoEvents),
        ));
        let files = Arc::new(FileOperationsService::new(
            fsal,
            executions.clone(),
            Arc::new(InMemoryAgentRepository::new()),
        ));
        let bus = Arc::new(EventBus::with_default_capacity());
        let volume_service = StandardVolumeService::new(
            volumes.clone(),
            storage,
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
        self.files
            .read_file_for_execution(run.id, &self.tenant, "Müller 1/report.pdf")
            .await
            .map(|content| content.data)
    }

    async fn place(&self, run: &Execution) -> FilePlace {
        self.files
            .place_of_made_file(run.id, &self.tenant, "Müller 1/report.pdf")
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

#[tokio::test]
async fn a_run_nobody_started_leaves_nothing_in_anybodys_files() {
    let w = World::with_room_for(1024).await;
    let (mut run, _) = w.run(PDF).await;
    run.initiating_user_sub = None;

    w.made.keep(&run).await;

    let own = std::fs::read_dir(w.root.join(format!("hosts/{}", w.own))).unwrap();
    assert_eq!(own.count(), 0);
}

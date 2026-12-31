// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A person's persistent volume and the execution registered for it
//!
//! A git repository binding's clone volume is a person's persistent volume.
//! The clone step, and a run that mounts the binding, register their own
//! execution for that volume in the gateway's volume registry, and the FUSE
//! gateway then asks the FSAL to authorise that execution. These tests hold
//! the FSAL to admitting exactly the execution the registry holds for a
//! persistent volume, and only while that registration holds; every other
//! execution, and every unregistered persistent volume, is refused.
//!
//! A volume a workflow run owns is held to the same rule: the run itself, and
//! each execution holding a registration of the volume. Through the file
//! service the mounts call, a registered execution is held to the path rules
//! it was registered with.
//!
//! The calls go through `AegisFSAL::create_directory`, the path a FUSE
//! `mkdir` takes (the clone's `could not create work tree dir` was this call
//! refused).
//!
//! # Architecture
//!
//! - **Layer:** Core System
//! - **Purpose:** Regression tests for persistent volume authorisation

use aegis_orchestrator_core::application::nfs_gateway::{NfsVolumeRegistry, VolumeRegistration};
use aegis_orchestrator_core::domain::events::{StorageEvent, TransportType};
use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::fsal::{
    AegisFSAL, EventPublisher, FsalAccessPolicy, FsalError,
};
use aegis_orchestrator_core::domain::repository::VolumeRepository;
use aegis_orchestrator_core::domain::volume::{
    FilerEndpoint, StorageClass, TenantId, Volume, VolumeBackend, VolumeId, VolumeOwnership,
};
use aegis_orchestrator_core::infrastructure::aegis_runtime_proto::fsal_service_server::FsalService;
use aegis_orchestrator_core::infrastructure::aegis_runtime_proto::{
    FsalAccessPolicy as ProtoPolicy, FsalMutateRequest, FsalReaddirRequest,
};
use aegis_orchestrator_core::infrastructure::repositories::InMemoryVolumeRepository;
use aegis_orchestrator_core::infrastructure::storage::LocalHostStorageProvider;
use aegis_orchestrator_core::presentation::grpc::server::FsalGrpcService;
use async_trait::async_trait;
use parking_lot::RwLock;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

struct NoEvents;

#[async_trait]
impl EventPublisher for NoEvents {
    async fn publish_storage_event(&self, _: StorageEvent) {}
}

/// Keeps the transport each event names.
#[derive(Default)]
struct Transports(parking_lot::Mutex<Vec<Option<TransportType>>>);

#[async_trait]
impl EventPublisher for Transports {
    async fn publish_storage_event(&self, event: StorageEvent) {
        self.0.lock().push(event.transport());
    }
}

fn all_paths() -> FsalAccessPolicy {
    FsalAccessPolicy {
        read: vec!["/**".to_string()],
        write: vec!["/**".to_string()],
    }
}

/// One volume, the registry, and the FSAL reading it.
struct Fixture {
    _root: tempfile::TempDir,
    volume_id: VolumeId,
    registry: NfsVolumeRegistry,
    fsal: Arc<AegisFSAL>,
}

impl Fixture {
    /// Over a person's persistent volume.
    async fn new() -> Self {
        Self::owned_by(VolumeOwnership::persistent("alice")).await
    }

    async fn owned_by(ownership: VolumeOwnership) -> Self {
        Self::publishing(ownership, Arc::new(NoEvents)).await
    }

    /// Its storage events go to `events`.
    async fn publishing(ownership: VolumeOwnership, events: Arc<dyn EventPublisher>) -> Self {
        let root = tempfile::tempdir().unwrap();
        let mut volume = Volume::new(
            "git-repo-binding".to_string(),
            TenantId::default(),
            StorageClass::persistent(),
            VolumeBackend::SeaweedFS {
                filer_endpoint: FilerEndpoint::new("http://filer:8888").unwrap(),
                remote_path: "/binding".to_string(),
            },
            500 * 1024 * 1024,
            ownership,
        )
        .unwrap();
        volume.mark_available().unwrap();
        let volume_id = volume.id;

        let repository = Arc::new(InMemoryVolumeRepository::new());
        repository.save(&volume).await.unwrap();

        let registry = NfsVolumeRegistry::new();
        let fsal = AegisFSAL::new(
            Arc::new(LocalHostStorageProvider::new(root.path()).unwrap()),
            repository as Arc<dyn VolumeRepository>,
            Arc::new(RwLock::new(HashMap::new())),
            events,
        )
        .with_volume_context_lookup(Arc::new(registry.clone()));

        Self {
            _root: root,
            volume_id,
            registry,
            fsal: Arc::new(fsal),
        }
    }

    /// Registers `execution_id` for the volume, as the clone step does.
    fn register(&self, execution_id: ExecutionId) {
        self.register_in(execution_id, None, FsalAccessPolicy::default());
    }

    /// Registers `execution_id`, of the workflow run `run`, with `policy`.
    fn register_in(
        &self,
        execution_id: ExecutionId,
        run: Option<uuid::Uuid>,
        policy: FsalAccessPolicy,
    ) {
        self.registry.register(VolumeRegistration {
            volume_id: self.volume_id,
            execution_id,
            workflow_execution_id: run,
            run_repository: None,
            container_uid: 0,
            container_gid: 0,
            policy,
            mount_point: PathBuf::from("/workspace"),
            remote_path: "/binding".to_string(),
        });
    }

    /// The FUSE gateway's `mkdir` of `/repo` for `execution_id`.
    async fn mkdir(&self, execution_id: ExecutionId) -> Result<(), FsalError> {
        self.fsal
            .create_directory(
                execution_id,
                self.volume_id,
                "/repo",
                &all_paths(),
                None,
                None,
                None,
            )
            .await
    }
}

/// The execution the registry holds for a persistent volume is admitted.
#[tokio::test]
async fn registered_execution_is_admitted_to_a_persistent_volume() {
    let fixture = Fixture::new().await;
    let clone_step = ExecutionId::new();
    fixture.register(clone_step);

    let result = fixture.mkdir(clone_step).await;
    assert!(
        result.is_ok(),
        "the execution registered for the persistent volume was refused: {result:?}"
    );
}

/// Any other execution is refused while the volume is registered to one.
#[tokio::test]
async fn another_execution_is_refused_a_registered_persistent_volume() {
    let fixture = Fixture::new().await;
    fixture.register(ExecutionId::new());

    let result = fixture.mkdir(ExecutionId::new()).await;
    assert!(
        matches!(result, Err(FsalError::UnauthorizedAccess { .. })),
        "an execution not registered for the persistent volume was admitted: {result:?}"
    );
}

/// A persistent volume no execution is registered for is refused.
#[tokio::test]
async fn unregistered_persistent_volume_is_refused() {
    let fixture = Fixture::new().await;

    let result = fixture.mkdir(ExecutionId::new()).await;
    assert!(
        matches!(result, Err(FsalError::UnauthorizedAccess { .. })),
        "an unregistered persistent volume was admitted: {result:?}"
    );
}

/// The admission ends with the registration.
#[tokio::test]
async fn admission_ends_when_the_registration_is_removed() {
    let fixture = Fixture::new().await;
    let clone_step = ExecutionId::new();
    fixture.register(clone_step);
    fixture.registry.deregister(fixture.volume_id);

    let result = fixture.mkdir(clone_step).await;
    assert!(
        matches!(result, Err(FsalError::UnauthorizedAccess { .. })),
        "a persistent volume was admitted after its registration was removed: {result:?}"
    );
}

/// A run's volume admits the execution registered for it, and no other,
/// whoever else holds a registration of it.
#[tokio::test]
async fn a_runs_volume_admits_only_the_executions_registered_for_it() {
    let run = uuid::Uuid::new_v4();
    let fixture = Fixture::owned_by(VolumeOwnership::workflow(run)).await;
    let step = ExecutionId::new();
    fixture.register_in(step, Some(run), all_paths());

    let other = fixture.mkdir(ExecutionId::new()).await;
    assert!(
        matches!(other, Err(FsalError::UnauthorizedAccess { .. })),
        "an execution not registered for the run's volume was admitted: {other:?}"
    );
    let own = fixture.mkdir(step).await;
    assert!(
        own.is_ok(),
        "the execution registered for the run's volume was refused: {own:?}"
    );
}

/// The run itself is admitted to its volume, registered or not.
#[tokio::test]
async fn a_run_is_admitted_to_its_own_volume() {
    let run = uuid::Uuid::new_v4();
    let fixture = Fixture::owned_by(VolumeOwnership::workflow(run)).await;

    let result = fixture
        .fsal
        .create_directory(
            ExecutionId::new(),
            fixture.volume_id,
            "/repo",
            &all_paths(),
            None,
            None,
            Some(run),
        )
        .await;
    assert!(result.is_ok(), "the run was refused its volume: {result:?}");
}

/// The host's FUSE daemon is the file service's one caller, so what it does is
/// recorded as done over FUSE, as with the mounts core serves itself (AEGIS
/// ADR-107 D8).
#[tokio::test]
async fn what_the_file_service_does_is_recorded_as_done_over_fuse() {
    let run = uuid::Uuid::new_v4();
    let events = Arc::new(Transports::default());
    let fixture = Fixture::publishing(VolumeOwnership::workflow(run), events.clone()).await;
    std::fs::create_dir(fixture._root.path().join("binding")).expect("the volume's folder");
    let step = ExecutionId::new();
    fixture.register_in(step, Some(run), all_paths());

    let listed = FsalGrpcService::new(fixture.fsal.clone())
        .readdir(tonic::Request::new(FsalReaddirRequest {
            execution_id: step.0.to_string(),
            volume_id: fixture.volume_id.0.to_string(),
            path: "/".to_string(),
            policy: Some(ProtoPolicy {
                read_paths: vec!["/**".to_string()],
                write_paths: Vec::new(),
            }),
            workflow_execution_id: run.to_string(),
            request_id: uuid::Uuid::new_v4().to_string(),
        }))
        .await;
    assert!(listed.is_ok(), "the listing was refused: {listed:?}");
    let seen = events.0.lock().clone();
    assert!(!seen.is_empty(), "the listing was not recorded");
    assert!(
        seen.iter().all(|t| *t == Some(TransportType::Fuse)),
        "{seen:?}"
    );
}

/// ITEM-646: a mount's `rmdir` reaches the file service, which removes only an
/// empty folder: one with a file in it is refused, FAILED_PRECONDITION, and
/// keeps the file.
#[tokio::test]
async fn the_file_service_removes_only_an_empty_folder() {
    let run = uuid::Uuid::new_v4();
    let fixture = Fixture::owned_by(VolumeOwnership::workflow(run)).await;
    let step = ExecutionId::new();
    fixture.register_in(step, Some(run), all_paths());
    let folder = fixture._root.path().join("binding/d");
    std::fs::create_dir_all(&folder).expect("the folder");
    std::fs::write(folder.join("f"), b"kept").expect("its file");
    let service = FsalGrpcService::new(fixture.fsal.clone());
    let rmdir = || {
        service.delete_directory(tonic::Request::new(FsalMutateRequest {
            execution_id: step.0.to_string(),
            volume_id: fixture.volume_id.0.to_string(),
            path: "/d".to_string(),
            policy: Some(ProtoPolicy {
                read_paths: vec!["/**".to_string()],
                write_paths: vec!["/**".to_string()],
            }),
            workflow_execution_id: run.to_string(),
            request_id: uuid::Uuid::new_v4().to_string(),
        }))
    };

    let refused = rmdir().await.err().map(|status| status.code());
    assert_eq!(refused, Some(tonic::Code::FailedPrecondition));
    assert_eq!(std::fs::read(folder.join("f")).unwrap(), b"kept");

    std::fs::remove_file(folder.join("f")).unwrap();
    let removed = rmdir().await;
    assert!(removed.is_ok(), "an empty folder was refused: {removed:?}");
    assert!(!folder.exists());
}

/// The file service holds a registered execution to the path rules of its
/// registration, whatever rules the request names; a request that names no
/// path to write (a read-only mount) writes none.
#[tokio::test]
async fn the_file_service_keeps_the_registered_path_rules() {
    let run = uuid::Uuid::new_v4();
    let fixture = Fixture::owned_by(VolumeOwnership::workflow(run)).await;
    let step = ExecutionId::new();
    fixture.register_in(
        step,
        Some(run),
        FsalAccessPolicy {
            read: vec!["/in/**".to_string()],
            write: vec!["/in/**".to_string()],
        },
    );
    let service = FsalGrpcService::new(fixture.fsal.clone());
    let everything = |write: bool| {
        Some(ProtoPolicy {
            read_paths: vec!["/**".to_string()],
            write_paths: if write {
                vec!["/**".to_string()]
            } else {
                Vec::new()
            },
        })
    };
    let mkdir = |path: &str, write: bool| {
        tonic::Request::new(FsalMutateRequest {
            execution_id: step.0.to_string(),
            volume_id: fixture.volume_id.0.to_string(),
            path: path.to_string(),
            policy: everything(write),
            workflow_execution_id: run.to_string(),
            request_id: uuid::Uuid::new_v4().to_string(),
        })
    };
    let readdir = |path: &str| {
        tonic::Request::new(FsalReaddirRequest {
            execution_id: step.0.to_string(),
            volume_id: fixture.volume_id.0.to_string(),
            path: path.to_string(),
            policy: everything(true),
            workflow_execution_id: run.to_string(),
            request_id: uuid::Uuid::new_v4().to_string(),
        })
    };

    let inside = service.create_directory(mkdir("/in", true)).await;
    assert!(inside.is_ok(), "a registered path was refused: {inside:?}");
    let inside = service.readdir(readdir("/in")).await;
    assert!(inside.is_ok(), "a registered path was refused: {inside:?}");

    let outside = [
        service.create_directory(mkdir("/out", true)).await.err(),
        service.readdir(readdir("/")).await.err(),
        service.create_directory(mkdir("/in/a", false)).await.err(),
    ];
    for (index, answer) in outside.into_iter().enumerate() {
        assert_eq!(
            answer.map(|status| status.code()),
            Some(tonic::Code::PermissionDenied),
            "call {index} went beyond the registered rules or the request's own"
        );
    }
}

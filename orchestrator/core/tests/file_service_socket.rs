// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The file service on a socket file
//!
//! The host's FUSE daemon reads and writes a mount's files through the
//! orchestrator's `FsalService` (AEGIS ADR-107). Both run on one host, so the
//! service can be served on a socket file in a directory of the two. These
//! tests hold what the daemon needs of it: a client made before the
//! orchestrator listens reaches it once it does, and again after it was
//! replaced.
//!
//! # Architecture
//!
//! - **Layer:** Core System
//! - **Purpose:** Tests of the file service over a socket file

use aegis_orchestrator_core::domain::events::StorageEvent;
use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::fsal::{AegisFSAL, EventPublisher, FsalAccessPolicy};
use aegis_orchestrator_core::domain::repository::VolumeRepository;
use aegis_orchestrator_core::domain::volume::{
    FilerEndpoint, StorageClass, TenantId, Volume, VolumeBackend, VolumeId, VolumeOwnership,
};
use aegis_orchestrator_core::infrastructure::fuse::fsal_backend::FsalBackend;
use aegis_orchestrator_core::infrastructure::fuse::grpc_backend::GrpcFsalBackend;
use aegis_orchestrator_core::infrastructure::repositories::InMemoryVolumeRepository;
use aegis_orchestrator_core::infrastructure::storage::LocalHostStorageProvider;
use aegis_orchestrator_core::infrastructure::unix_socket;
use aegis_orchestrator_core::presentation::grpc::server::serve_file_service;
use async_trait::async_trait;
use parking_lot::RwLock;
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

struct NoEvents;

#[async_trait]
impl EventPublisher for NoEvents {
    async fn publish_storage_event(&self, _: StorageEvent) {}
}

/// An execution's own volume holding the directory `/repo`, and its FSAL.
async fn volume_of(execution: ExecutionId, root: &Path) -> (Arc<AegisFSAL>, VolumeId) {
    let mut volume = Volume::new(
        "workspace".to_string(),
        TenantId::default(),
        StorageClass::persistent(),
        VolumeBackend::SeaweedFS {
            filer_endpoint: FilerEndpoint::new("http://filer:8888").unwrap(),
            remote_path: "/workspace".to_string(),
        },
        1024 * 1024,
        VolumeOwnership::execution(execution),
    )
    .unwrap();
    volume.mark_available().unwrap();
    let repository = Arc::new(InMemoryVolumeRepository::new());
    repository.save(&volume).await.unwrap();
    let fsal = Arc::new(AegisFSAL::new(
        Arc::new(LocalHostStorageProvider::new(root).unwrap()),
        repository as Arc<dyn VolumeRepository>,
        Arc::new(RwLock::new(HashMap::new())),
        Arc::new(NoEvents),
    ));
    let everything = FsalAccessPolicy {
        read: vec!["/**".to_string()],
        write: vec!["/**".to_string()],
    };
    fsal.create_directory(execution, volume.id, "/repo", &everything, None, None, None)
        .await
        .unwrap();
    (fsal, volume.id)
}

/// The service on `path` until the sender is used, and its task.
fn serve(
    fsal: Arc<AegisFSAL>,
    path: &Path,
) -> (
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    let socket = unix_socket::listen(path).unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        let shutdown = async {
            let _ = stopped.await;
        };
        serve_file_service(fsal, socket, shutdown).await.unwrap();
    });
    (stop, task)
}

#[tokio::test]
async fn a_client_finds_the_service_on_its_socket_now_and_after_a_restart() {
    let files = tempfile::tempdir().unwrap();
    // The service refuses a directory every user of the host may enter, which
    // is what `tempfile::tempdir` makes under the usual umask.
    let door = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let path = door.path().join("core.sock");
    let execution = ExecutionId::new();
    let (fsal, volume) = volume_of(execution, files.path()).await;

    // The daemon may start before the orchestrator: no socket is no end.
    let backend = GrpcFsalBackend::connect(&format!("unix://{}", path.display()))
        .await
        .unwrap();
    let ask = || backend.getattr(execution, volume, "/repo", 1000, 1000, None);
    assert!(ask().await.is_err(), "nobody listens yet");

    for start in 0..2 {
        let (stop, task) = serve(fsal.clone(), &path);
        let mut found = ask().await;
        for _ in 0..100 {
            if found.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            found = ask().await;
        }
        assert!(found.is_ok(), "start {start}: {:?}", found.err());
        let _ = stop.send(());
        task.await.unwrap();
    }
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The removal of a git repository binding over PostgreSQL
//! (aegis-architecture ITEM-372): the Studio sessions opened on it are ended
//! and kept, the binding goes with its volume, and what else happens to it at
//! the same moment comes wholly before or wholly after.
//!
//! Every migration, in a PostgreSQL database of its own (`test_db`:
//! `AEGIS_TEST_POSTGRES_URL` and `AEGIS_TEST_PGBOUNCER_URL`; without them it
//! does nothing and says so, and in CI it fails).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use aegis_orchestrator_core::application::git_binding_clean_up::GitBindingCleanUp;
use aegis_orchestrator_core::application::git_clone_executor::{
    EphemeralCliEngine, GitCloneExecutor,
};
use aegis_orchestrator_core::application::git_repo_service::{GitRepoError, GitRepoService};
use aegis_orchestrator_core::application::user_volume_service::{
    UserVolumeError, UserVolumeService,
};
use aegis_orchestrator_core::application::volume_manager::{StandardVolumeService, VolumeDeletion};
use aegis_orchestrator_core::domain::canvas::{
    CanvasSession, CanvasSessionRepository, CanvasSessionStatus, ConversationId, WorkspaceMode,
};
use aegis_orchestrator_core::domain::events::{GitRepoEvent, StorageEvent};
use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::fsal::{AegisFSAL, EventPublisher};
use aegis_orchestrator_core::domain::git_repo::{
    CloneStrategy, GitRef, GitRepoBinding, GitRepoBindingId, GitRepoBindingRepository,
    GitRepoStatus,
};
use aegis_orchestrator_core::domain::repository::VolumeRepository;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::volume::{
    StorageClass, StorageTierLimits, Volume, VolumeBackend, VolumeOwnership, VolumeStatus,
};
use aegis_orchestrator_core::domain::volume_mount::{
    MountKind, MountingWork, VolumeMountRepository,
};
use aegis_orchestrator_core::infrastructure::event_bus::{DomainEvent, EventBus, EventReceiver};
use aegis_orchestrator_core::infrastructure::repositories::postgres_volume::PostgresVolumeRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_volume_mount::PgVolumeMountRepository;
use aegis_orchestrator_core::infrastructure::repositories::{
    PostgresCanvasSessionRepository, PostgresGitRepoBindingRepository,
};
use aegis_orchestrator_core::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
use aegis_orchestrator_core::infrastructure::storage::TestStorageProvider;
use async_trait::async_trait;

#[path = "../src/infrastructure/repositories/test_db.rs"]
mod test_db;
use test_db::TestDb;

const OWNER: &str = "owner-sub";

struct NoopPublisher;

#[async_trait]
impl EventPublisher for NoopPublisher {
    async fn publish_storage_event(&self, _event: StorageEvent) {}
}

/// How often `BindingDeleted` has been published for `binding`.
fn published(events: &mut EventReceiver, binding: GitRepoBindingId) -> usize {
    let mut count = 0;
    while let Ok(event) = events.try_recv() {
        if let DomainEvent::GitRepo(GitRepoEvent::BindingDeleted { id, .. }) = event {
            count += usize::from(id == binding);
        }
    }
    count
}

struct Fixture {
    db: TestDb,
    tenant: TenantId,
    bindings: Arc<PostgresGitRepoBindingRepository>,
    volumes: Arc<PostgresVolumeRepository>,
    sessions: PostgresCanvasSessionRepository,
    event_bus: Arc<EventBus>,
    people: Arc<UserVolumeService>,
    service: GitRepoService,
}

async fn fixture() -> Option<Fixture> {
    let db = TestDb::migrated_direct().await?;
    let slug = "tenant-owner";
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ($1, $1, $1, $1) ON CONFLICT DO NOTHING",
    )
    .bind(slug)
    .execute(&db.pool)
    .await
    .unwrap();

    let event_bus = Arc::new(EventBus::new(64));
    let storage = Arc::new(TestStorageProvider::new());
    let bindings = Arc::new(PostgresGitRepoBindingRepository::new(db.pool.clone()));
    let volumes = Arc::new(PostgresVolumeRepository::new(db.pool.clone()));
    let volume_service = StandardVolumeService::new(
        volumes.clone(),
        storage.clone(),
        event_bus.clone(),
        "http://localhost:8888".to_string(),
        "seaweedfs",
    )
    .unwrap();
    let people = Arc::new(
        UserVolumeService::new(
            volumes.clone(),
            Arc::new(volume_service),
            event_bus.clone(),
            StorageTierLimits::default(),
        )
        .with_git_bindings(bindings.clone()),
    );
    let secrets = Arc::new(SecretsManager::from_store(
        Arc::new(TestSecretStore::new()),
        event_bus.clone(),
    ));
    let fsal = Arc::new(AegisFSAL::new(
        storage,
        volumes.clone(),
        Arc::new(parking_lot::RwLock::new(HashMap::new())),
        Arc::new(NoopPublisher),
    ));
    let clones = Arc::new(GitCloneExecutor::new(
        secrets.clone(),
        fsal,
        None::<Arc<EphemeralCliEngine>>,
    ));
    let service = GitRepoService::new(
        bindings.clone(),
        people.clone(),
        clones,
        secrets,
        event_bus.clone(),
    );
    Some(Fixture {
        tenant: TenantId::from_string(slug).unwrap(),
        sessions: PostgresCanvasSessionRepository::new(db.pool.clone()),
        db,
        bindings,
        volumes,
        event_bus,
        people,
        service,
    })
}

impl Fixture {
    /// `OWNER`'s binding `label` with its volume, both stored.
    async fn binding(&self, label: &str) -> GitRepoBinding {
        let mut volume = Volume::new(
            format!("git-{label}"),
            self.tenant.clone(),
            StorageClass::persistent(),
            VolumeBackend::HostPath {
                path: format!("/aegis/volumes/tenant-owner/{label}").into(),
            },
            1024,
            VolumeOwnership::persistent(OWNER),
        )
        .unwrap();
        volume.mark_available().unwrap();
        self.volumes.save(&volume).await.unwrap();
        let binding = GitRepoBinding::new(
            self.tenant.clone(),
            None,
            "https://example.com/acme/app.git".to_string(),
            GitRef::default(),
            None,
            volume.id,
            label.to_string(),
            CloneStrategy::Libgit2,
            false,
            None,
            None,
            None,
        );
        self.bindings.save(&binding).await.unwrap();
        binding
    }

    async fn volume_status(&self, binding: &GitRepoBinding) -> VolumeStatus {
        let volume = self.volumes.find_by_id(binding.volume_id).await.unwrap();
        volume.expect("the volume's row").status
    }

    /// Return once `count` connections to this database wait for a lock.
    async fn until_waiting(&self, count: i64) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity \
                 WHERE datname = current_database() AND wait_event_type = 'Lock'",
            )
            .fetch_one(&self.db.pool)
            .await
            .unwrap();
            if waiting >= count {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{waiting} of {count} wait for a lock"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// A Studio session on `binding`, as it is before it is stored.
    fn session(&self, binding: &GitRepoBinding) -> CanvasSession {
        CanvasSession::new(
            self.tenant.clone(),
            ConversationId(uuid::Uuid::new_v4()),
            binding.volume_id,
            WorkspaceMode::GitLinked {
                binding_id: binding.id,
            },
            Some(binding.id),
            None,
        )
        .unwrap()
    }
}

/// A repository with one ended and one open Studio session is removed: both
/// sessions are ended, can still be listed, and name the repository's label.
#[tokio::test]
async fn a_repository_with_studio_sessions_is_removed() {
    let Some(fx) = fixture().await else {
        return;
    };
    let binding = fx.binding("app").await;
    let mut ended = fx.session(&binding);
    ended.terminate();
    let mut open = fx.session(&binding);
    open.mark_ready();
    fx.sessions.save(&ended).await.unwrap();
    fx.sessions.save(&open).await.unwrap();
    let mut events = fx.event_bus.subscribe();

    let deletion = fx
        .service
        .delete_binding(&binding.id, &fx.tenant, OWNER)
        .await
        .unwrap();
    assert_eq!(deletion, VolumeDeletion::Deleted);

    assert!(fx.bindings.find_by_id(&binding.id).await.unwrap().is_none());
    let counted = fx.bindings.count_by_owner(&fx.tenant, OWNER).await.unwrap();
    assert_eq!(counted, 0);
    let volume = fx.volumes.find_by_id(binding.volume_id).await.unwrap();
    assert_eq!(volume.unwrap().status, VolumeStatus::Deleted);

    let listed = fx
        .sessions
        .find_by_owner(&fx.tenant, OWNER, true)
        .await
        .unwrap();
    assert_eq!(listed.len(), 2, "{listed:?}");
    for session in listed {
        assert_eq!(session.status, CanvasSessionStatus::Terminated);
        assert_eq!(session.git_binding_id, None);
        assert_eq!(
            session.workspace_mode,
            WorkspaceMode::Persistent {
                volume_label: "app".to_string()
            }
        );
    }

    assert_eq!(published(&mut events, binding.id), 1);
    fx.db.drop().await;
}

/// Two removals of one repository at the same moment, or a removal and the
/// clean-up: the binding goes once, and that is published once.
#[tokio::test]
async fn a_repository_removed_twice_at_once_is_published_once() {
    for with_the_clean_up in [true, false] {
        let Some(fx) = fixture().await else {
            return;
        };
        let binding = fx.binding("app").await;
        if with_the_clean_up {
            sqlx::query("UPDATE volumes SET status = '\"deleting\"'::jsonb WHERE id = $1")
                .bind(binding.volume_id.0)
                .execute(&fx.db.pool)
                .await
                .unwrap();
        }
        let clean_up = GitBindingCleanUp::new(fx.bindings.clone(), fx.event_bus.clone());
        let mut events = fx.event_bus.subscribe();
        let remove = || async {
            let answer = fx
                .service
                .delete_binding(&binding.id, &fx.tenant, OWNER)
                .await;
            assert!(
                matches!(answer, Ok(_) | Err(GitRepoError::BindingNotFound)),
                "{answer:?}"
            );
        };

        // Both have read the binding before either can take it.
        let mut held = fx.db.pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM git_repo_bindings WHERE id = $1 FOR UPDATE")
            .bind(binding.id.0)
            .execute(&mut *held)
            .await
            .unwrap();
        let first = async {
            if with_the_clean_up {
                clean_up.run().await;
            } else {
                remove().await;
            }
        };
        let let_go = async {
            fx.until_waiting(2).await;
            held.commit().await.unwrap();
        };
        tokio::join!(first, remove(), let_go);

        assert_eq!(
            published(&mut events, binding.id),
            1,
            "with the clean-up: {with_the_clean_up}"
        );
        assert!(fx.bindings.find_by_id(&binding.id).await.unwrap().is_none());
        fx.db.drop().await;
    }
}

/// A clone that begins at the moment of a removal, and is stored first, keeps
/// the repository: the removal is answered busy and leaves the volume as it
/// is.
#[tokio::test]
async fn a_clone_stored_first_keeps_the_repository() {
    let Some(fx) = fixture().await else {
        return;
    };
    let binding = fx.binding("app").await;
    let mut events = fx.event_bus.subscribe();
    let mut clone = fx.db.pool.begin().await.unwrap();
    sqlx::query("UPDATE git_repo_bindings SET status = 'Cloning' WHERE id = $1")
        .bind(binding.id.0)
        .execute(&mut *clone)
        .await
        .unwrap();

    let store = async {
        fx.until_waiting(1).await;
        clone.commit().await.unwrap();
    };
    let (answer, ()) = tokio::join!(
        fx.service.delete_binding(&binding.id, &fx.tenant, OWNER),
        store
    );
    assert!(
        matches!(answer, Err(GitRepoError::BindingBusy(_))),
        "{answer:?}"
    );
    assert!(fx.bindings.find_by_id(&binding.id).await.unwrap().is_some());
    assert_eq!(fx.volume_status(&binding).await, VolumeStatus::Available);
    assert_eq!(published(&mut events, binding.id), 0);
    fx.db.drop().await;
}

/// A clone that begins at the moment its volume is deleted, and is stored
/// first, keeps the volume: the delete is answered busy.
#[tokio::test]
async fn a_clone_stored_first_keeps_the_volume() {
    let Some(fx) = fixture().await else {
        return;
    };
    let binding = fx.binding("app").await;
    let mut clone = fx.db.pool.begin().await.unwrap();
    sqlx::query("UPDATE git_repo_bindings SET status = 'Cloning' WHERE id = $1")
        .bind(binding.id.0)
        .execute(&mut *clone)
        .await
        .unwrap();

    let store = async {
        fx.until_waiting(1).await;
        clone.commit().await.unwrap();
    };
    let (answer, ()) = tokio::join!(fx.people.delete_volume(&binding.volume_id, OWNER), store);
    assert!(
        matches!(answer, Err(UserVolumeError::RepositoryBusy(_))),
        "{answer:?}"
    );
    assert_eq!(fx.volume_status(&binding).await, VolumeStatus::Available);
    fx.db.drop().await;
}

/// A repository whose volume running work mounts is not removed, nor is its
/// volume deleted: both refusals name the work, and nothing changes. Once the
/// work is gone the repository is removed.
#[tokio::test]
async fn a_repository_whose_volume_is_mounted_stays() {
    let Some(fx) = fixture().await else {
        return;
    };
    let binding = fx.binding("app").await;
    let mut events = fx.event_bus.subscribe();
    let mounts = PgVolumeMountRepository::new(fx.db.pool.clone());
    let work = MountingWork {
        execution_id: ExecutionId::new(),
        kind: MountKind::ContainerStep,
        time_limit: Some(Duration::from_secs(3600)),
    };
    let mounted = mounts.record(work, &[binding.volume_id]).await.unwrap();

    let removal = fx
        .service
        .delete_binding(&binding.id, &fx.tenant, OWNER)
        .await;
    assert!(
        matches!(removal, Err(GitRepoError::VolumeHeld(_))),
        "{removal:?}"
    );
    let deletion = fx.people.delete_volume(&binding.volume_id, OWNER).await;
    assert!(
        matches!(deletion, Err(UserVolumeError::VolumeHeld(_))),
        "{deletion:?}"
    );
    assert!(fx.bindings.find_by_id(&binding.id).await.unwrap().is_some());
    assert_eq!(fx.volume_status(&binding).await, VolumeStatus::Available);
    assert_eq!(published(&mut events, binding.id), 0);

    mounts.remove(&[mounted[0].id]).await.unwrap();
    let removal = fx
        .service
        .delete_binding(&binding.id, &fx.tenant, OWNER)
        .await;
    assert!(
        matches!(removal, Ok(VolumeDeletion::Deleted)),
        "{removal:?}"
    );
    fx.db.drop().await;
}

/// A delete of the volume that comes first is waited for by the clone, which
/// then runs no git step.
#[tokio::test]
async fn a_volumes_delete_that_comes_first_keeps_the_clone_out() {
    let Some(fx) = fixture().await else {
        return;
    };
    let binding = fx.binding("app").await;
    // The delete has the binding's row and waits for the volume's.
    let mut held = fx.db.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM volumes WHERE id = $1 FOR UPDATE")
        .bind(binding.volume_id.0)
        .execute(&mut *held)
        .await
        .unwrap();

    let clone = async {
        fx.until_waiting(1).await;
        fx.service.clone_repo(&binding.id).await
    };
    let let_go = async {
        fx.until_waiting(2).await;
        held.commit().await.unwrap();
    };
    let (deletion, cloned, ()) = tokio::join!(
        fx.people.delete_volume(&binding.volume_id, OWNER),
        clone,
        let_go
    );
    assert_eq!(deletion.unwrap(), VolumeDeletion::Deleted);
    assert!(
        matches!(cloned, Err(GitRepoError::BindingNotFound)),
        "{cloned:?}"
    );
    assert_eq!(fx.volume_status(&binding).await, VolumeStatus::Deleted);
    let stored = fx.bindings.find_by_id(&binding.id).await.unwrap().unwrap();
    assert!(
        matches!(stored.status, GitRepoStatus::Failed { .. }),
        "{:?}",
        stored.status
    );
    fx.db.drop().await;
}

/// A repository whose volume cannot be read is answered as one that is not
/// there, to everybody, and stays.
#[tokio::test]
async fn a_repository_whose_volume_cannot_be_read_is_not_found() {
    let Some(fx) = fixture().await else {
        return;
    };
    let binding = fx.binding("app").await;
    sqlx::query("UPDATE volumes SET backend = '{\"type\": \"unknown\"}'::jsonb WHERE id = $1")
        .bind(binding.volume_id.0)
        .execute(&fx.db.pool)
        .await
        .unwrap();

    for person in ["somebody-else", OWNER] {
        let answer = fx
            .service
            .delete_binding(&binding.id, &fx.tenant, person)
            .await;
        assert!(
            matches!(answer, Err(GitRepoError::BindingNotFound)),
            "{person}: {answer:?}"
        );
    }
    assert!(fx.bindings.find_by_id(&binding.id).await.unwrap().is_some());
    fx.db.drop().await;
}

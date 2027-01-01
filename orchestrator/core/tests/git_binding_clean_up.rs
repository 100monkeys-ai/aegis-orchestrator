// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The clean-up of the git repository bindings whose volume is deleted or in
//! deletion (aegis-architecture ITEM-372).
//!
//! All but the first test run every migration in a PostgreSQL database of
//! their own (`test_db`: `AEGIS_TEST_POSTGRES_URL` and
//! `AEGIS_TEST_PGBOUNCER_URL`; without them they do nothing and say so, and
//! in CI they fail).

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aegis_orchestrator_core::application::git_binding_clean_up::GitBindingCleanUp;
use aegis_orchestrator_core::application::volume_manager::{StandardVolumeService, VolumeService};
use aegis_orchestrator_core::domain::canvas::{
    CanvasSession, CanvasSessionRepository, CanvasSessionStatus, ConversationId, WorkspaceMode,
};
use aegis_orchestrator_core::domain::events::GitRepoEvent;
use aegis_orchestrator_core::domain::git_repo::{
    BindingsOfDeletedVolumes, CloneStrategy, GitRef, GitRepoBinding, GitRepoBindingId,
    GitRepoBindingRepository,
};
use aegis_orchestrator_core::domain::repository::{RepositoryError, VolumeRepository};
use aegis_orchestrator_core::domain::shared_kernel::VolumeId;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::volume::{
    StorageClass, Volume, VolumeBackend, VolumeOwnership, VolumeStatus,
};
use aegis_orchestrator_core::infrastructure::event_bus::{DomainEvent, EventBus, EventReceiver};
use aegis_orchestrator_core::infrastructure::repositories::postgres_volume::PostgresVolumeRepository;
use aegis_orchestrator_core::infrastructure::repositories::{
    PostgresCanvasSessionRepository, PostgresGitRepoBindingRepository,
};
use aegis_orchestrator_core::infrastructure::storage::TestStorageProvider;
use async_trait::async_trait;
use sqlx::PgPool;

#[path = "../src/infrastructure/repositories/test_db.rs"]
mod test_db;
use test_db::TestDb;

const OWNER: &str = "owner-sub";

/// The bindings whose `BindingDeleted` has been published.
fn deleted(events: &mut EventReceiver) -> Vec<GitRepoBindingId> {
    let mut ids = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let DomainEvent::GitRepo(GitRepoEvent::BindingDeleted { id, .. }) = event {
            ids.push(id);
        }
    }
    ids
}

/// Three bindings: the first cannot be removed, the second is not one to
/// remove any more, the third is removed.
struct Three {
    ids: [GitRepoBindingId; 3],
    asked: Mutex<Vec<GitRepoBindingId>>,
}

#[async_trait]
impl BindingsOfDeletedVolumes for Three {
    async fn find(&self, _limit: i64) -> Result<Vec<GitRepoBindingId>, RepositoryError> {
        Ok(self.ids.to_vec())
    }

    async fn remove(&self, id: &GitRepoBindingId) -> Result<Option<VolumeId>, RepositoryError> {
        self.asked.lock().unwrap().push(*id);
        if *id == self.ids[0] {
            return Err(RepositoryError::Database("not reachable".to_string()));
        }
        Ok((*id == self.ids[2]).then(VolumeId::new))
    }
}

/// Each binding is taken by itself: one that fails does not hold up the
/// others, and only a removed one is published.
#[tokio::test]
async fn one_binding_that_fails_does_not_hold_up_the_others() {
    let ids = [(); 3].map(|()| GitRepoBindingId::new());
    let store = Arc::new(Three {
        ids,
        asked: Mutex::new(Vec::new()),
    });
    let event_bus = Arc::new(EventBus::new(64));
    let mut events = event_bus.subscribe();

    let removed = GitBindingCleanUp::new(store.clone(), event_bus).run().await;

    assert_eq!(removed, 1);
    assert_eq!(*store.asked.lock().unwrap(), ids);
    assert_eq!(deleted(&mut events), [ids[2]]);
}

async fn tenant(pool: &PgPool, slug: &str) -> TenantId {
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ($1, $1, $1, $1) ON CONFLICT DO NOTHING",
    )
    .bind(slug)
    .execute(pool)
    .await
    .unwrap();
    TenantId::from_string(slug).unwrap()
}

struct Fixture {
    db: TestDb,
    tenant: TenantId,
    bindings: Arc<PostgresGitRepoBindingRepository>,
    volumes: Arc<PostgresVolumeRepository>,
    event_bus: Arc<EventBus>,
    clean_up: GitBindingCleanUp,
}

async fn fixture() -> Option<Fixture> {
    let db = TestDb::migrated_direct().await?;
    let bindings = Arc::new(PostgresGitRepoBindingRepository::new(db.pool.clone()));
    let event_bus = Arc::new(EventBus::new(64));
    Some(Fixture {
        tenant: tenant(&db.pool, "tenant-owner").await,
        volumes: Arc::new(PostgresVolumeRepository::new(db.pool.clone())),
        clean_up: GitBindingCleanUp::new(bindings.clone(), event_bus.clone()),
        bindings,
        event_bus,
        db,
    })
}

impl Fixture {
    /// A binding `label` of the fixture's tenant on a volume of
    /// `volume_tenant` in `status`, both stored.
    async fn binding_on(
        &self,
        label: &str,
        volume_tenant: &TenantId,
        status: VolumeStatus,
    ) -> GitRepoBinding {
        let mut volume = Volume::new(
            format!("git-{label}"),
            volume_tenant.clone(),
            StorageClass::persistent(),
            VolumeBackend::HostPath {
                path: Default::default(),
            },
            1024,
            VolumeOwnership::persistent(OWNER),
        )
        .unwrap();
        // Where the node makes the volume, and the only place a delete removes.
        volume.backend = VolumeBackend::HostPath {
            path: volume.node_files_root().into(),
        };
        volume.status = status;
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

    async fn binding(&self, label: &str, status: VolumeStatus) -> GitRepoBinding {
        self.binding_on(label, &self.tenant, status).await
    }

    async fn is_there(&self, binding: &GitRepoBinding) -> bool {
        let found = self.bindings.find_by_id(&binding.id).await.unwrap();
        found.is_some()
    }

    async fn counted(&self) -> u32 {
        self.bindings
            .count_by_owner(&self.tenant, OWNER)
            .await
            .unwrap()
    }
}

/// A binding left behind goes, whether its volume is in deletion or deleted,
/// and counts against the limit neither before nor after; one whose volume is
/// in use stays and counts.
#[tokio::test]
async fn a_pass_removes_the_bindings_of_deleted_volumes() {
    let Some(fx) = fixture().await else {
        return;
    };
    let available = fx.binding("available", VolumeStatus::Available).await;
    let attached = fx.binding("attached", VolumeStatus::Attached).await;
    let mut events = fx.event_bus.subscribe();
    for status in [VolumeStatus::Deleting, VolumeStatus::Deleted] {
        let left = fx.binding("left", status).await;
        assert_eq!(fx.counted().await, 2, "{status:?}, before the pass");

        assert_eq!(fx.clean_up.run().await, 1, "{status:?}");
        assert!(!fx.is_there(&left).await, "{status:?}");
        assert_eq!(fx.counted().await, 2, "{status:?}");
        assert_eq!(deleted(&mut events), [left.id], "{status:?}");
        let volume = fx.volumes.find_by_id(left.volume_id).await.unwrap();
        assert_eq!(volume.unwrap().status, status, "the volume is left as is");
    }

    assert_eq!(fx.clean_up.run().await, 0);
    for in_use in [&available, &attached] {
        assert_eq!(fx.bindings.remove(&in_use.id).await.unwrap(), None);
        assert!(fx.is_there(in_use).await, "{}", in_use.label);
    }
    fx.db.drop().await;
}

/// While the storage refuses, the binding goes and the files stay owed.
#[tokio::test]
async fn a_binding_goes_while_its_files_are_still_owed() {
    let Some(fx) = fixture().await else {
        return;
    };
    let storage = Arc::new(TestStorageProvider::new());
    storage.refuse_deletes.store(true, Ordering::SeqCst);
    let volume_service = StandardVolumeService::new(
        fx.volumes.clone(),
        storage.clone(),
        fx.event_bus.clone(),
        "http://localhost:8888".to_string(),
        "seaweedfs",
    )
    .unwrap();
    let left = fx.binding("left", VolumeStatus::Deleting).await;

    assert_eq!(fx.clean_up.run().await, 1);
    assert_eq!(volume_service.cleanup_expired_volumes().await.unwrap(), 0);
    assert!(!fx.is_there(&left).await);
    let volume = fx.volumes.find_by_id(left.volume_id).await.unwrap();
    assert_eq!(volume.unwrap().status, VolumeStatus::Deleting);

    storage.refuse_deletes.store(false, Ordering::SeqCst);
    assert_eq!(volume_service.cleanup_expired_volumes().await.unwrap(), 1);
    let volume = fx.volumes.find_by_id(left.volume_id).await.unwrap();
    assert_eq!(volume.unwrap().status, VolumeStatus::Deleted);
    fx.db.drop().await;
}

/// A repository removed and linked again under the same label: the earlier
/// binding goes, the present one stays.
#[tokio::test]
async fn a_binding_made_anew_under_the_same_label_stays() {
    let Some(fx) = fixture().await else {
        return;
    };
    let earlier = fx.binding("app", VolumeStatus::Deleted).await;
    let present = fx.binding("app", VolumeStatus::Available).await;

    assert_eq!(fx.clean_up.run().await, 1);
    assert!(!fx.is_there(&earlier).await);
    assert!(fx.is_there(&present).await);
    fx.db.drop().await;
}

/// A binding stays while a clone or a refresh of it runs, and goes at the
/// first pass after that has ended.
#[tokio::test]
async fn a_binding_stays_while_a_clone_or_refresh_of_it_runs() {
    let Some(fx) = fixture().await else {
        return;
    };
    let mut left = fx.binding("left", VolumeStatus::Deleting).await;
    for start in [GitRepoBinding::start_clone, GitRepoBinding::start_refresh] {
        start(&mut left);
        fx.bindings.save(&left).await.unwrap();
        assert_eq!(fx.clean_up.run().await, 0, "{:?}", left.status);
        assert_eq!(fx.bindings.remove(&left.id).await.unwrap(), None);
        assert!(fx.is_there(&left).await, "{:?}", left.status);
    }

    left.fail_refresh("stopped".to_string());
    fx.bindings.save(&left).await.unwrap();
    assert_eq!(fx.clean_up.run().await, 1);
    assert!(!fx.is_there(&left).await);
    fx.db.drop().await;
}

/// A pass does not wait for a transaction that only refers to the volume, as
/// one storing a Studio session does.
#[tokio::test]
async fn a_pass_does_not_wait_for_a_reference_to_the_volume() {
    let Some(fx) = fixture().await else {
        return;
    };
    let left = fx.binding("left", VolumeStatus::Deleting).await;
    let mut other = fx.db.pool.begin().await.unwrap();
    // The lock a foreign key's check takes.
    sqlx::query("SELECT id FROM volumes WHERE id = $1 FOR KEY SHARE")
        .bind(left.volume_id.0)
        .execute(&mut *other)
        .await
        .unwrap();

    let removed = tokio::time::timeout(Duration::from_secs(10), fx.clean_up.run()).await;
    assert_eq!(removed.ok(), Some(1), "the pass waited");
    other.rollback().await.unwrap();
    assert!(!fx.is_there(&left).await);
    fx.db.drop().await;
}

/// A binding whose volume cannot be read stays, and so does one whose volume
/// is another tenant's, each with an error; the others go all the same.
#[tokio::test]
async fn a_binding_stays_where_its_volume_does_not_say_it_is_deleted() {
    let Some(fx) = fixture().await else {
        return;
    };
    let other = tenant(&fx.db.pool, "tenant-other").await;
    let unreadable = fx.binding("unreadable", VolumeStatus::Deleting).await;
    sqlx::query("UPDATE volumes SET backend = '{\"type\": \"unknown\"}'::jsonb WHERE id = $1")
        .bind(unreadable.volume_id.0)
        .execute(&fx.db.pool)
        .await
        .unwrap();
    let elsewhere = fx
        .binding_on("elsewhere", &other, VolumeStatus::Deleted)
        .await;
    let good = fx.binding("good", VolumeStatus::Deleting).await;

    assert_eq!(fx.clean_up.run().await, 1);
    for stays in [&unreadable, &elsewhere] {
        let answer = fx.bindings.remove(&stays.id).await;
        assert!(answer.is_err(), "{}: {answer:?}", stays.label);
        assert!(fx.is_there(stays).await, "{}", stays.label);
    }
    assert!(!fx.is_there(&good).await);
    fx.db.drop().await;
}

/// A binding with a Studio session goes too, and the session is kept, ended.
#[tokio::test]
async fn a_pass_ends_the_studio_sessions_of_a_binding_it_removes() {
    let Some(fx) = fixture().await else {
        return;
    };
    let left = fx.binding("left", VolumeStatus::Deleting).await;
    let sessions = PostgresCanvasSessionRepository::new(fx.db.pool.clone());
    let session = CanvasSession::new(
        fx.tenant.clone(),
        ConversationId(uuid::Uuid::new_v4()),
        left.volume_id,
        WorkspaceMode::GitLinked {
            binding_id: left.id,
        },
        Some(left.id),
        None,
    )
    .unwrap();
    sessions.save(&session).await.unwrap();

    assert_eq!(fx.clean_up.run().await, 1);
    assert!(!fx.is_there(&left).await);
    let kept = sessions.find_by_id(&session.id).await.unwrap().unwrap();
    assert_eq!(kept.status, CanvasSessionStatus::Terminated);
    assert_eq!(kept.git_binding_id, None);
    fx.db.drop().await;
}

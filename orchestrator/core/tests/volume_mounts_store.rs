// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A mounted volume is not deleted, over PostgreSQL (AEGIS ADR-032, Update
//! of 2026-12-23).
//!
//! Every migration, in a PostgreSQL database of its own (`test_db`:
//! `AEGIS_TEST_POSTGRES_URL` and `AEGIS_TEST_PGBOUNCER_URL`; without them it
//! does nothing and says so, and in CI it fails).

use aegis_orchestrator_core::application::user_volume_service::{
    UserVolumeError, UserVolumeService,
};
use aegis_orchestrator_core::application::volume_manager::{
    StandardVolumeService, VolumeDeletion, VolumeService,
};
use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::volume::{
    StorageClass, StorageTierLimits, TenantId, VolumeId, VolumeOwnership, VolumeStatus,
};
use aegis_orchestrator_core::domain::volume_mount::{
    MountKind, MountRefused, MountingWork, RecordedMount, VolumeHeld, VolumeMountRepository,
};
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::postgres_volume::PostgresVolumeRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_volume_mount::PgVolumeMountRepository;
use aegis_orchestrator_core::infrastructure::storage::TestStorageProvider;
use std::sync::Arc;
use std::time::Duration;

#[path = "../src/infrastructure/repositories/test_db.rs"]
mod test_db;
use test_db::TestDb;

const OWNER: &str = "someone";
const HOUR: Option<Duration> = Some(Duration::from_secs(3600));

struct Fixture {
    db: TestDb,
    storage: Arc<TestStorageProvider>,
    mounts: Arc<PgVolumeMountRepository>,
    volumes: Arc<StandardVolumeService>,
    people: UserVolumeService,
}

impl Fixture {
    async fn new() -> Option<Self> {
        let db = TestDb::migrated().await?;
        for tenant in ["u-test", "u-other"] {
            sqlx::query(
                "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
                 VALUES ($1, $1, $1, $1) ON CONFLICT DO NOTHING",
            )
            .bind(tenant)
            .execute(&db.pool)
            .await
            .expect("a tenant");
        }
        let storage = Arc::new(TestStorageProvider::new());
        let event_bus = Arc::new(EventBus::new(64));
        let mounts = Arc::new(PgVolumeMountRepository::new(db.pool.clone()));
        let stored = Arc::new(PostgresVolumeRepository::new(db.pool.clone()));
        let volumes = StandardVolumeService::new(
            stored.clone(),
            storage.clone(),
            event_bus.clone(),
            "http://localhost:8888".to_string(),
            "seaweedfs",
        )
        .expect("a volume service")
        .with_volume_mounts(mounts.clone());
        let volumes = Arc::new(volumes);
        let people = UserVolumeService::new(
            stored,
            volumes.clone(),
            event_bus,
            StorageTierLimits::default(),
        )
        .with_volume_mounts(mounts.clone());
        Some(Self {
            db,
            storage,
            mounts,
            volumes,
            people,
        })
    }

    async fn volume(&self) -> VolumeId {
        self.volumes
            .create_volume(
                format!("volume-{}", uuid::Uuid::new_v4().simple()),
                TenantId::from_string("u-test").unwrap(),
                StorageClass::ephemeral_hours(6),
                10,
                VolumeOwnership::persistent(OWNER),
            )
            .await
            .expect("a volume")
    }

    async fn status(&self, volume: VolumeId) -> VolumeStatus {
        let volume = self.volumes.get_volume(volume).await;
        volume.expect("the volume").status
    }

    async fn has_files(&self, volume: VolumeId) -> bool {
        let path = format!("/aegis/volumes/u-test/{volume}");
        self.storage.directories.lock().await.contains_key(&path)
    }

    /// A running harness child of `tenant`.
    async fn child(&self, tenant: &str) -> ExecutionId {
        let id = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO harness_executions (id, tenant_id, parent, security_context_name, \
             profile, image, task, working_volume_id, node_id, state, usage, started_at) \
             VALUES ($1, $2, '{}', 'zaru-pro', '{}', 'image', 'task', $1, 'node', 'running', \
             '{}', now())",
        )
        .bind(id)
        .bind(tenant)
        .execute(&self.db.pool)
        .await
        .expect("a harness child");
        ExecutionId(id)
    }

    async fn ends(&self, child: ExecutionId) {
        sqlx::query(
            "UPDATE harness_executions SET state = 'failed', ended_at = now() WHERE id = $1",
        )
        .bind(child.0)
        .execute(&self.db.pool)
        .await
        .expect("the child ends");
    }

    /// A workflow run of `u-test` on record, running.
    async fn run(&self) -> uuid::Uuid {
        let workflow: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO workflows (tenant_id, name, version, yaml_source, domain_json, \
             temporal_def_json) VALUES ('u-test', $1, '1.0.0', 'kind: Workflow', '{}', '{}') \
             RETURNING id",
        )
        .bind(format!("w-{}", uuid::Uuid::new_v4().simple()))
        .fetch_one(&self.db.pool)
        .await
        .expect("a workflow");
        sqlx::query_scalar(
            "INSERT INTO workflow_executions (tenant_id, workflow_id, temporal_workflow_id, \
             temporal_run_id, input_params) VALUES ('u-test', $1, 'w', 'r', '{}') RETURNING id",
        )
        .bind(workflow)
        .fetch_one(&self.db.pool)
        .await
        .expect("a run")
    }

    /// A volume the run `run` owns, with the 24 hours a run's shared volume
    /// is made with.
    async fn volume_of_run(&self, run: uuid::Uuid) -> VolumeId {
        self.volumes
            .create_volume(
                format!("workspace-{run}"),
                TenantId::from_string("u-test").unwrap(),
                StorageClass::ephemeral_hours(24),
                10,
                VolumeOwnership::workflow(run),
            )
            .await
            .expect("a volume")
    }

    async fn change(&self, sql: &str, volume: VolumeId) {
        sqlx::query(sql)
            .bind(volume.0)
            .execute(&self.db.pool)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }

    /// Put `child` on record as mounting `volume`.
    async fn mount(
        &self,
        child: ExecutionId,
        time_limit: Option<Duration>,
        volume: VolumeId,
    ) -> RecordedMount {
        let recorded = self.mounts.record(work(child, time_limit), &[volume]).await;
        recorded.expect("the mount is recorded")[0]
    }

    async fn mounted(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM volume_mounts")
            .fetch_one(&self.db.pool)
            .await
            .expect("the mounts are counted")
    }

    /// How the refused delete of `volume` says it is held.
    async fn held(&self, volume: VolumeId) -> VolumeHeld {
        let refused = self.volumes.delete_volume(volume).await;
        refused
            .expect_err("the volume is mounted")
            .downcast::<VolumeHeld>()
            .expect("refused because the volume is held")
    }
}

fn work(execution_id: ExecutionId, time_limit: Option<Duration>) -> MountingWork {
    MountingWork {
        execution_id,
        kind: MountKind::HarnessChild,
        time_limit,
    }
}

#[tokio::test]
async fn a_delete_of_a_mounted_volume_is_refused_changes_nothing_and_names_the_callers_own() {
    let Some(fx) = Fixture::new().await else {
        return;
    };
    let volume = fx.volume().await;
    let (own, other) = (fx.child("u-test").await, fx.child("u-other").await);
    fx.mount(own, HOUR, volume).await;
    fx.mount(other, HOUR, volume).await;

    let refused = fx.held(volume).await;
    assert_eq!(fx.status(volume).await, VolumeStatus::Available);
    assert!(fx.has_files(volume).await);
    assert_eq!(fx.mounted().await, 2);

    let told = refused.told_to(&TenantId::from_string("u-test").unwrap());
    assert!(told.contains(&own.0.to_string()), "{told}");
    assert!(told.contains("harness child"), "{told}");
    assert!(!told.contains(&other.0.to_string()), "{told}");
    assert!(told.contains("1 not named here"), "{told}");
    assert!(!refused.to_string().contains(&own.0.to_string()));
    fx.db.drop().await;
}

/// A person's own delete is refused in the same words, and is taken once the
/// work has ended.
#[tokio::test]
async fn a_persons_mounted_volume_is_not_deleted_until_the_work_has_ended() {
    let Some(fx) = Fixture::new().await else {
        return;
    };
    let volume = fx.volume().await;
    let child = fx.child("u-test").await;
    fx.mount(child, HOUR, volume).await;

    match fx.people.delete_volume(&volume, OWNER).await {
        Err(UserVolumeError::VolumeHeld(told)) => {
            assert!(told.contains(&child.0.to_string()), "{told}")
        }
        other => panic!("not refused as held: {other:?}"),
    }
    assert_eq!(fx.status(volume).await, VolumeStatus::Available);

    fx.ends(child).await;
    let deletion = fx.people.delete_volume(&volume, OWNER).await.unwrap();
    assert_eq!(deletion, VolumeDeletion::Deleted);
    let again = fx.people.delete_volume(&volume, OWNER).await;
    assert!(
        matches!(again, Err(UserVolumeError::NotFound(_))),
        "{again:?}"
    );
    fx.db.drop().await;
}

#[tokio::test]
async fn of_two_mounts_the_one_that_is_left_still_holds_the_volume() {
    let Some(fx) = Fixture::new().await else {
        return;
    };
    let volume = fx.volume().await;
    // Two containers of one work: one execution id, a row each.
    let child = fx.child("u-test").await;
    let first = fx.mount(child, HOUR, volume).await;
    let second = fx.mount(child, HOUR, volume).await;

    assert_eq!(fx.mounts.remove(&[first.id]).await.unwrap(), [first]);
    fx.held(volume).await;
    fx.mounts.remove(&[second.id]).await.unwrap();
    fx.volumes
        .delete_volume(volume)
        .await
        .expect("nothing holds it any more");
    assert_eq!(fx.status(volume).await, VolumeStatus::Deleted);
    fx.db.drop().await;
}

#[tokio::test]
async fn a_crashed_holder_stops_counting_when_its_work_ends_or_its_time_passes() {
    let Some(fx) = Fixture::new().await else {
        return;
    };
    let (ended, late, unlimited) = (fx.volume().await, fx.volume().await, fx.volume().await);
    let gone = fx.child("u-test").await;
    let running = fx.child("u-test").await;
    fx.mount(gone, HOUR, ended).await;
    fx.mount(running, HOUR, late).await;
    fx.mount(running, None, unlimited).await;
    for volume in [ended, late, unlimited] {
        fx.held(volume).await;
    }

    fx.ends(gone).await;
    let lapse = "UPDATE volume_mounts SET counts_until = now() WHERE volume_id = $1";
    fx.change(lapse, late).await;
    for volume in [ended, late] {
        let deleted = fx.volumes.delete_volume(volume).await;
        assert!(deleted.is_ok(), "{deleted:?}");
    }
    fx.held(unlimited).await;
    assert_eq!(fx.mounts.sweep().await.unwrap().len(), 2);
    assert_eq!(fx.mounted().await, 1, "work with no limit still counts");

    fx.ends(running).await;
    fx.volumes
        .delete_volume(unlimited)
        .await
        .expect("the work with no limit ended");
    fx.db.drop().await;
}

/// Ten minutes past the limit, not at it: the container is still stopping.
#[tokio::test]
async fn a_mount_counts_for_ten_minutes_past_its_works_limit() {
    let Some(fx) = Fixture::new().await else {
        return;
    };
    let volume = fx.volume().await;
    let child = fx.child("u-test").await;
    fx.mount(child, HOUR, volume).await;
    let seconds: f64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM counts_until - mounted_at)::float8 FROM volume_mounts \
         WHERE volume_id = $1",
    )
    .bind(volume.0)
    .fetch_one(&fx.db.pool)
    .await
    .unwrap();
    assert_eq!(seconds, 4200.0);
    fx.db.drop().await;
}

#[tokio::test]
async fn the_expiry_sweep_leaves_a_mounted_volume_for_a_later_pass() {
    let Some(fx) = Fixture::new().await else {
        return;
    };
    let volume = fx.volume().await;
    let child = fx.child("u-test").await;
    fx.mount(child, HOUR, volume).await;
    let expire = "UPDATE volumes SET expires_at = now() - interval '1 hour' WHERE id = $1";
    fx.change(expire, volume).await;

    assert_eq!(fx.volumes.cleanup_expired_volumes().await.unwrap(), 0);
    assert_eq!(fx.status(volume).await, VolumeStatus::Available);
    assert!(fx.has_files(volume).await);

    fx.ends(child).await;
    assert_eq!(fx.volumes.cleanup_expired_volumes().await.unwrap(), 1);
    assert_eq!(fx.status(volume).await, VolumeStatus::Deleted);
    assert_eq!(fx.mounted().await, 0, "the row that lapsed is swept");
    fx.db.drop().await;
}

/// A run that states 80 hours is in its thirtieth and waits between two
/// steps, for a review, so nothing mounts its shared volume, whose 24 hours
/// have passed (aegis-architecture ITEM-652). The volume stays until its run
/// is on record as ended, however it ended; the volume of a run on no record
/// goes at its time.
#[tokio::test]
async fn the_expiry_sweep_leaves_the_volume_of_a_run_that_has_not_ended() {
    let Some(fx) = Fixture::new().await else {
        return;
    };
    let ends = ["completed", "failed", "cancelled", "timed_out"];
    let mut waiting = Vec::new();
    for _ in ends {
        let run = fx.run().await;
        waiting.push((run, fx.volume_of_run(run).await));
    }
    let unrecorded = fx.volume_of_run(uuid::Uuid::new_v4()).await;
    let thirtieth_hour = "UPDATE volumes SET created_at = now() - interval '30 hours', \
                          expires_at = now() - interval '6 hours' WHERE id = $1";
    for (_, volume) in &waiting {
        fx.change(thirtieth_hour, *volume).await;
    }
    fx.change(thirtieth_hour, unrecorded).await;

    assert_eq!(fx.volumes.cleanup_expired_volumes().await.unwrap(), 1);
    assert_eq!(fx.status(unrecorded).await, VolumeStatus::Deleted);
    for (_, volume) in &waiting {
        assert_eq!(fx.status(*volume).await, VolumeStatus::Available);
        assert!(fx.has_files(*volume).await);
    }

    for ((run, volume), end) in waiting.iter().zip(ends) {
        sqlx::query("UPDATE workflow_executions SET status = $2 WHERE id = $1")
            .bind(*run)
            .bind(end)
            .execute(&fx.db.pool)
            .await
            .expect("the run ends");
        assert_eq!(
            fx.volumes.cleanup_expired_volumes().await.unwrap(),
            1,
            "{end}"
        );
        assert_eq!(fx.status(*volume).await, VolumeStatus::Deleted, "{end}");
        assert!(!fx.has_files(*volume).await, "{end}");
    }
    fx.db.drop().await;
}

/// A volume in deletion keeps its files while work still mounts it, for the
/// clean-up and for whoever asks for its files to go now.
#[tokio::test]
async fn a_volume_in_deletion_keeps_its_files_while_work_mounts_it() {
    let Some(fx) = Fixture::new().await else {
        return;
    };
    let volume = fx.volume().await;
    let child = fx.child("u-test").await;
    fx.mount(child, HOUR, volume).await;
    let set_elsewhere = "UPDATE volumes SET status = '\"deleting\"'::jsonb WHERE id = $1";
    fx.change(set_elsewhere, volume).await;

    assert_eq!(fx.volumes.cleanup_expired_volumes().await.unwrap(), 0);
    let now = fx.volumes.finish_volume_deletion(volume).await.unwrap();
    assert_eq!(now, VolumeDeletion::Owed);
    assert_eq!(fx.status(volume).await, VolumeStatus::Deleting);
    assert!(fx.has_files(volume).await);

    fx.ends(child).await;
    assert_eq!(fx.volumes.cleanup_expired_volumes().await.unwrap(), 1);
    assert_eq!(fx.status(volume).await, VolumeStatus::Deleted);
    assert!(!fx.has_files(volume).await);
    fx.db.drop().await;
}

#[tokio::test]
async fn a_volume_that_is_deleted_or_missing_is_not_mounted_and_none_of_the_others_is() {
    let Some(fx) = Fixture::new().await else {
        return;
    };
    let (kept, deleted) = (fx.volume().await, fx.volume().await);
    fx.volumes.delete_volume(deleted).await.unwrap();
    let child = work(fx.child("u-test").await, HOUR);

    let refused = fx.mounts.record(child, &[kept, deleted]).await;
    assert!(
        matches!(refused, Err(MountRefused::BeingDeleted(id)) if id == deleted),
        "{refused:?}"
    );
    let refused = fx.mounts.record(child, &[kept, VolumeId::new()]).await;
    assert!(
        matches!(refused, Err(MountRefused::Unknown(_))),
        "{refused:?}"
    );
    assert_eq!(fx.mounted().await, 0);
    fx.db.drop().await;
}

#[tokio::test]
async fn a_mount_and_a_delete_of_one_volume_never_both_succeed() {
    let Some(fx) = Fixture::new().await else {
        return;
    };
    let child = work(fx.child("u-test").await, HOUR);
    for round in 0..25 {
        let volume = fx.volume().await;
        let volumes = [volume];
        let (mounted, deleted) = tokio::join!(
            fx.mounts.record(child, &volumes),
            fx.volumes.delete_volume(volume)
        );
        assert!(
            mounted.is_ok() != deleted.is_ok(),
            "round {round}: mounted {mounted:?}, deleted {deleted:?}"
        );
        let expected = if deleted.is_ok() {
            VolumeStatus::Deleted
        } else {
            VolumeStatus::Available
        };
        assert_eq!(fx.status(volume).await, expected);
    }
    fx.db.drop().await;
}

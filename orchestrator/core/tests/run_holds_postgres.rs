// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A run's hold on a repository, the start of a refresh and the lock of a
//! volume's git steps, as every node reads them in PostgreSQL (AEGIS ADR-136,
//! fourth Update of 2026-12-31). Each store of a test stands for one node:
//! they share the database and nothing else.
//!
//! Every migration, in a PostgreSQL database of its own (`test_db`:
//! `AEGIS_TEST_POSTGRES_URL` and `AEGIS_TEST_PGBOUNCER_URL`; without them it
//! does nothing and says so, and in CI it fails).

use std::time::Duration;

use aegis_orchestrator_core::domain::git_repo::{
    CloneStrategy, GitRef, GitRepoBinding, GitRepoBindingRepository,
};
use aegis_orchestrator_core::domain::repository::VolumeRepository;
use aegis_orchestrator_core::domain::run_hold::{GitStepLocks, RefreshClaim, RunHoldStore, Taken};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::volume::{
    StorageClass, Volume, VolumeBackend, VolumeOwnership,
};
use aegis_orchestrator_core::infrastructure::repositories::postgres_volume::PostgresVolumeRepository;
use aegis_orchestrator_core::infrastructure::repositories::{
    PostgresGitRepoBindingRepository, PostgresGitStepLocks, PostgresRunHoldStore,
};
use sqlx::PgPool;
use uuid::Uuid;

#[path = "../src/infrastructure/repositories/test_db.rs"]
mod test_db;
use test_db::TestDb;

const TENANT: &str = "tenant-holds";
/// How long a hold counts whose run never came on record.
const UNRECORDED: Duration = Duration::from_secs(3600);

/// One database with a Ready repository in it.
struct Cluster {
    db: TestDb,
    binding: GitRepoBinding,
}

impl Cluster {
    async fn new() -> Option<Self> {
        let db = TestDb::migrated_direct().await?;
        sqlx::query(
            "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
             VALUES ($1, $1, $1, $1) ON CONFLICT DO NOTHING",
        )
        .bind(TENANT)
        .execute(&db.pool)
        .await
        .unwrap();
        let binding = stored_repository(&db.pool).await;
        Some(Self { db, binding })
    }

    /// The holds as one node reads them.
    fn node(&self) -> PostgresRunHoldStore {
        PostgresRunHoldStore::new(self.db.pool.clone(), UNRECORDED)
    }

    fn step_locks(&self) -> PostgresGitStepLocks {
        PostgresGitStepLocks::new(self.db.pool.clone())
    }

    /// A workflow run `id` on record, running, of a workflow named after it.
    async fn workflow_run(&self, id: Uuid) -> String {
        let name = format!("w-{id}");
        let workflow: Uuid = sqlx::query_scalar(
            "INSERT INTO workflows (tenant_id, name, version, yaml_source, domain_json, \
             temporal_def_json) VALUES ($1, $2, '1.0.0', 'kind: Workflow', '{}', '{}') \
             RETURNING id",
        )
        .bind(TENANT)
        .bind(&name)
        .fetch_one(&self.db.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO workflow_executions (id, tenant_id, workflow_id, temporal_workflow_id, \
             temporal_run_id, input_params) VALUES ($1, $2, $3, 'w', 'r', '{}')",
        )
        .bind(id)
        .bind(TENANT)
        .bind(workflow)
        .execute(&self.db.pool)
        .await
        .unwrap();
        name
    }

    async fn run(&self, sql: &str, id: Uuid) {
        sqlx::query(sql)
            .bind(id)
            .execute(&self.db.pool)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }

    async fn status(&self) -> String {
        sqlx::query_scalar("SELECT status FROM git_repo_bindings WHERE id = $1")
            .bind(self.binding.id.0)
            .fetch_one(&self.db.pool)
            .await
            .unwrap()
    }
}

/// A Ready repository in `TENANT`, on a volume of its own.
async fn stored_repository(pool: &PgPool) -> GitRepoBinding {
    let tenant = TenantId::from_string(TENANT).unwrap();
    let mut volume = Volume::new(
        "git-app".to_string(),
        tenant.clone(),
        StorageClass::persistent(),
        VolumeBackend::HostPath {
            path: "/aegis/volumes/app".into(),
        },
        1024,
        VolumeOwnership::Persistent {
            owner: "person-sub".to_string(),
        },
    )
    .unwrap();
    volume.mark_available().unwrap();
    PostgresVolumeRepository::new(pool.clone())
        .save(&volume)
        .await
        .unwrap();
    let mut binding = GitRepoBinding::new(
        tenant,
        None,
        "https://example.com/acme/app.git".to_string(),
        GitRef::default(),
        None,
        volume.id,
        "app".to_string(),
        CloneStrategy::Libgit2,
        false,
        None,
        None,
        None,
    );
    binding.complete_clone("0".repeat(40), 0, None);
    PostgresGitRepoBindingRepository::new(pool.clone())
        .save(&binding)
        .await
        .unwrap();
    binding
}

/// The second run is refused on a node that never saw the first, and is told
/// which run holds the repository; a state of the first run mounts there.
#[tokio::test]
async fn a_second_run_is_refused_on_another_node_and_told_which_run_holds_it() {
    let Some(cluster) = Cluster::new().await else {
        return;
    };
    let id = cluster.binding.id;
    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    let name = cluster.workflow_run(first).await;
    let (one, other) = (cluster.node(), cluster.node());

    assert!(matches!(one.take(&id, first).await.unwrap(), Taken::New));
    match other.take(&id, second).await.unwrap() {
        Taken::ByAnother(hold) => {
            assert_eq!(hold.run, first);
            assert_eq!(hold.name.as_deref(), Some(name.as_str()));
            assert!(hold
                .named()
                .starts_with(&format!("{name}, run {first}, begun ")));
        }
        taken => panic!("the second run was answered {taken:?}"),
    }
    assert!(matches!(
        other.take(&id, first).await.unwrap(),
        Taken::Renewed
    ));
    let holder = other.holder(&id, None).await.unwrap().expect("a holder");
    assert_eq!(holder.run, first);
    assert!(other.holder(&id, Some(first)).await.unwrap().is_none());
    cluster.db.drop().await;
}

/// Two runs that start at the same moment on two nodes: one holds.
#[tokio::test]
async fn two_runs_starting_at_once_on_two_nodes_get_one_hold() {
    let Some(cluster) = Cluster::new().await else {
        return;
    };
    let id = cluster.binding.id;
    let (one, other) = (cluster.node(), cluster.node());
    for _ in 0..10 {
        let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
        let (a, b) = tokio::join!(one.take(&id, first), other.take(&id, second));
        let taken = [a.unwrap(), b.unwrap()];
        let new = taken.iter().filter(|t| matches!(t, Taken::New)).count();
        let refused = taken
            .iter()
            .filter(|t| matches!(t, Taken::ByAnother(_)))
            .count();
        assert_eq!((new, refused), (1, 1), "{taken:?}");
        one.release_run(first).await.unwrap();
        one.release_run(second).await.unwrap();
    }
    cluster.db.drop().await;
}

/// A run on record as ended holds nothing, whichever node heard its end, and
/// whether any did.
#[tokio::test]
async fn a_run_on_record_as_ended_holds_nothing() {
    let Some(cluster) = Cluster::new().await else {
        return;
    };
    let id = cluster.binding.id;
    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    cluster.workflow_run(first).await;
    let (one, other) = (cluster.node(), cluster.node());
    assert!(matches!(one.take(&id, first).await.unwrap(), Taken::New));
    assert!(matches!(
        other.take(&id, second).await.unwrap(),
        Taken::ByAnother(_)
    ));

    cluster
        .run(
            "UPDATE workflow_executions SET status = 'completed' WHERE id = $1",
            first,
        )
        .await;
    assert!(other.holder(&id, None).await.unwrap().is_none());
    assert!(matches!(other.take(&id, second).await.unwrap(), Taken::New));
    let holder = one.holder(&id, None).await.unwrap().expect("a holder");
    assert_eq!(holder.run, second);
    cluster.db.drop().await;
}

/// The end of a run heard on one node frees what it took on another.
#[tokio::test]
async fn an_end_heard_on_any_node_frees_the_runs_holds() {
    let Some(cluster) = Cluster::new().await else {
        return;
    };
    let id = cluster.binding.id;
    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    cluster.workflow_run(first).await;
    let (one, other) = (cluster.node(), cluster.node());
    assert!(matches!(one.take(&id, first).await.unwrap(), Taken::New));

    assert_eq!(other.release_run(first).await.unwrap(), 1);
    assert_eq!(other.release_run(first).await.unwrap(), 0);
    assert!(matches!(other.take(&id, second).await.unwrap(), Taken::New));
    cluster.db.drop().await;
}

/// Nothing of a hold lies in a node's memory: a node that starts while a run
/// goes on refuses another run.
#[tokio::test]
async fn a_node_started_anew_still_refuses_another_run() {
    let Some(cluster) = Cluster::new().await else {
        return;
    };
    let id = cluster.binding.id;
    let first = Uuid::new_v4();
    cluster.workflow_run(first).await;
    {
        let before = cluster.node();
        assert!(matches!(before.take(&id, first).await.unwrap(), Taken::New));
    }

    let anew = cluster.node();
    match anew.take(&id, Uuid::new_v4()).await.unwrap() {
        Taken::ByAnother(hold) => assert_eq!(hold.run, first),
        taken => panic!("another run was answered {taken:?}"),
    }
    cluster.db.drop().await;
}

/// A start holds the repository before its run is on record, for as long as
/// a start can take, and no longer.
#[tokio::test]
async fn a_hold_whose_run_never_came_on_record_lapses() {
    let Some(cluster) = Cluster::new().await else {
        return;
    };
    let id = cluster.binding.id;
    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    let (one, other) = (cluster.node(), cluster.node());
    assert!(matches!(one.take(&id, first).await.unwrap(), Taken::New));
    assert!(matches!(
        other.take(&id, second).await.unwrap(),
        Taken::ByAnother(_)
    ));

    cluster
        .run(
            "UPDATE git_repo_run_holds SET held_at = now() - interval '2 hours' \
             WHERE run_id = $1",
            first,
        )
        .await;
    assert!(matches!(other.take(&id, second).await.unwrap(), Taken::New));
    cluster.db.drop().await;
}

/// Two refreshes begun at the same moment on two nodes: one begins, and the
/// other is told that one is going. No run is given the repository meanwhile.
#[tokio::test]
async fn two_refreshes_at_once_from_two_nodes_begin_one() {
    let Some(cluster) = Cluster::new().await else {
        return;
    };
    let id = cluster.binding.id;
    let (one, other) = (cluster.node(), cluster.node());

    let (a, b) = tokio::join!(
        one.begin_refresh(&id, false),
        other.begin_refresh(&id, false)
    );
    let claims = [a.unwrap(), b.unwrap()];
    let begun = claims
        .iter()
        .filter(|c| matches!(c, RefreshClaim::Begun))
        .count();
    let going = claims
        .iter()
        .filter(|c| matches!(c, RefreshClaim::Going))
        .count();
    assert_eq!((begun, going), (1, 1), "{claims:?}");
    assert_eq!(cluster.status().await, "Refreshing");

    assert!(matches!(
        one.take(&id, Uuid::new_v4()).await.unwrap(),
        Taken::Busy(status) if status == "refreshing"
    ));
    // The node that deals with a refresh its process left takes it up.
    assert!(matches!(
        other.begin_refresh(&id, true).await.unwrap(),
        RefreshClaim::Begun
    ));
    cluster.db.drop().await;
}

/// A refresh does not begin while a run holds the repository, on any node.
#[tokio::test]
async fn a_refresh_does_not_begin_while_a_run_holds_the_repository() {
    let Some(cluster) = Cluster::new().await else {
        return;
    };
    let id = cluster.binding.id;
    let first = Uuid::new_v4();
    cluster.workflow_run(first).await;
    let (one, other) = (cluster.node(), cluster.node());
    assert!(matches!(one.take(&id, first).await.unwrap(), Taken::New));

    match other.begin_refresh(&id, false).await.unwrap() {
        RefreshClaim::ByRun(hold) => assert_eq!(hold.run, first),
        claim => panic!("the refresh was answered {claim:?}"),
    }
    assert_eq!(cluster.status().await, "Ready");
    cluster.db.drop().await;
}

/// One git step on a volume at a time, on all nodes; the lock of a node that
/// died lapses.
#[tokio::test]
async fn a_git_step_on_a_volume_runs_on_one_node_at_a_time() {
    let Some(cluster) = Cluster::new().await else {
        return;
    };
    let volume = cluster.binding.volume_id;
    let (one, other) = (cluster.step_locks(), cluster.step_locks());
    let (first, second, third) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let lapse = Duration::from_secs(600);

    assert!(one.take(volume, first, lapse).await.unwrap());
    assert!(!other.take(volume, second, lapse).await.unwrap());
    // Only its holder gives a lock back.
    other.release(volume, second).await.unwrap();
    assert!(!other.take(volume, second, lapse).await.unwrap());
    one.release(volume, first).await.unwrap();
    assert!(other.take(volume, second, lapse).await.unwrap());

    sqlx::query("UPDATE git_step_locks SET lapses_at = now() - interval '1 second'")
        .execute(&cluster.db.pool)
        .await
        .unwrap();
    assert!(one.take(volume, third, lapse).await.unwrap());
    assert!(!other.take(volume, second, lapse).await.unwrap());
    cluster.db.drop().await;
}

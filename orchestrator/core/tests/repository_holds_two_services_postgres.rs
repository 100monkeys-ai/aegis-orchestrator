// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Two git repository services over one PostgreSQL database, as two nodes run
//! them (AEGIS ADR-136, fourth Update of 2026-12-31): a run's hold, the start
//! of a refresh and the lock of a volume's git steps count on both. The
//! stores alone are tested in `run_holds_postgres`.
//!
//! Every migration, in a PostgreSQL database of its own (`test_db`:
//! `AEGIS_TEST_POSTGRES_URL` and `AEGIS_TEST_PGBOUNCER_URL`; without them it
//! does nothing and says so, and in CI it fails).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use aegis_orchestrator_core::application::git_clone_executor::{
    CloneError, EphemeralCliEngine, Fetched, GitCloneExecutor,
};
use aegis_orchestrator_core::application::git_repo_service::{
    GitRepoError, GitRepoService, RunRepositories, RunRepositoryError, INTERRUPTED_AFTER,
};
use aegis_orchestrator_core::application::nfs_gateway::NfsVolumeRegistry;
use aegis_orchestrator_core::application::user_volume_service::UserVolumeService;
use aegis_orchestrator_core::application::volume_manager::StandardVolumeService;
use aegis_orchestrator_core::domain::events::StorageEvent;
use aegis_orchestrator_core::domain::fsal::{AegisFSAL, EventPublisher};
use aegis_orchestrator_core::domain::git_repo::{
    CloneStrategy, GitRef, GitRepoBinding, GitRepoBindingId, GitRepoBindingRepository,
    RunRepository,
};
use aegis_orchestrator_core::domain::repository::VolumeRepository;
use aegis_orchestrator_core::domain::runtime::{
    ContainerStepConfig, ContainerStepError, ContainerStepResult, ContainerStepRunner,
};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::volume::{
    FilerEndpoint, StorageClass, StorageTierLimits, Volume, VolumeBackend, VolumeOwnership,
};
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::postgres_volume::PostgresVolumeRepository;
use aegis_orchestrator_core::infrastructure::repositories::{
    PostgresGitRepoBindingRepository, PostgresGitStepLocks, PostgresRunHoldStore,
};
use aegis_orchestrator_core::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
use aegis_orchestrator_core::infrastructure::storage::TestStorageProvider;
use async_trait::async_trait;
use tokio::sync::Semaphore;
use uuid::Uuid;

#[path = "../src/infrastructure/repositories/test_db.rs"]
mod test_db;
use test_db::TestDb;

const TENANT: &str = "tenant-two-services";
const OWNER: &str = "owner-sub";
/// How long a test waits for what has to happen.
const SOON: Duration = Duration::from_secs(30);

struct NoEvents;

#[async_trait]
impl EventPublisher for NoEvents {
    async fn publish_storage_event(&self, _event: StorageEvent) {}
}

/// Runs no container: a step begins, waits until the test lets one end, and
/// prints a commit. Shared by the nodes, it counts the steps of all.
struct GatedRunner {
    begun: AtomicUsize,
    gate: Semaphore,
}

impl GatedRunner {
    fn begun(&self) -> usize {
        self.begun.load(Ordering::SeqCst)
    }

    fn let_one_end(&self) {
        self.gate.add_permits(1);
    }

    /// Return once `count` steps have begun.
    async fn until_begun(&self, count: usize) {
        let deadline = tokio::time::Instant::now() + SOON;
        while self.begun() < count {
            assert!(
                tokio::time::Instant::now() < deadline,
                "{} of {count} steps have begun",
                self.begun()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

#[async_trait]
impl ContainerStepRunner for GatedRunner {
    async fn run_step(
        &self,
        _config: ContainerStepConfig,
    ) -> Result<ContainerStepResult, ContainerStepError> {
        self.begun.fetch_add(1, Ordering::SeqCst);
        self.gate.acquire().await.expect("the gate").forget();
        Ok(ContainerStepResult {
            exit_code: 0,
            stdout: format!("{}\n", "a".repeat(40)),
            stderr: String::new(),
            duration_ms: 1,
            collected: Vec::new(),
        })
    }
}

/// One core node: what it has in memory is its own.
struct Node {
    service: Arc<GitRepoService>,
    clones: Arc<GitCloneExecutor>,
}

/// What the nodes share: the database, the disk and the container engine.
struct Cluster {
    db: TestDb,
    tenant: TenantId,
    runner: Arc<GatedRunner>,
    dirs: tempfile::TempDir,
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
        Some(Self {
            db,
            tenant: TenantId::from_string(TENANT).unwrap(),
            runner: Arc::new(GatedRunner {
                begun: AtomicUsize::new(0),
                gate: Semaphore::new(0),
            }),
            dirs: tempfile::tempdir().unwrap(),
        })
    }

    /// A node started now, with the stores the daemon gives it.
    fn node(&self) -> Node {
        let pool = &self.db.pool;
        let event_bus = Arc::new(EventBus::new(64));
        let storage = Arc::new(TestStorageProvider::new());
        let volumes = Arc::new(PostgresVolumeRepository::new(pool.clone()));
        let volume_service = StandardVolumeService::new(
            volumes.clone(),
            storage.clone(),
            event_bus.clone(),
            "http://localhost:8888".to_string(),
            "seaweedfs",
        )
        .unwrap();
        let people = Arc::new(UserVolumeService::new(
            volumes.clone(),
            Arc::new(volume_service),
            event_bus.clone(),
            StorageTierLimits::default(),
        ));
        let secrets = Arc::new(SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            event_bus.clone(),
        ));
        let fsal = Arc::new(AegisFSAL::new(
            storage,
            volumes,
            Arc::new(parking_lot::RwLock::new(HashMap::new())),
            Arc::new(NoEvents),
        ));
        let engine = EphemeralCliEngine::new(
            self.runner.clone() as Arc<dyn ContainerStepRunner>,
            Arc::new(NfsVolumeRegistry::new()),
        )
        .with_step_locks(Arc::new(PostgresGitStepLocks::new(pool.clone())));
        let clones = Arc::new(GitCloneExecutor::new(
            secrets.clone(),
            fsal,
            Some(Arc::new(engine)),
        ));
        let service = GitRepoService::new(
            Arc::new(PostgresGitRepoBindingRepository::new(pool.clone())),
            people,
            clones.clone(),
            secrets,
            event_bus,
        )
        .with_run_holds(Arc::new(PostgresRunHoldStore::new(
            pool.clone(),
            INTERRUPTED_AFTER,
        )))
        .shared();
        Node { service, clones }
    }

    /// `OWNER`'s Ready repository `app` at `url`, on a volume of `backend`.
    async fn repository(
        &self,
        url: String,
        backend: VolumeBackend,
        strategy: CloneStrategy,
    ) -> (GitRepoBinding, Volume) {
        let mut volume = Volume::new(
            "git-app".to_string(),
            self.tenant.clone(),
            StorageClass::persistent(),
            backend,
            64 * 1024 * 1024,
            VolumeOwnership::persistent(OWNER),
        )
        .unwrap();
        volume.mark_available().unwrap();
        PostgresVolumeRepository::new(self.db.pool.clone())
            .save(&volume)
            .await
            .unwrap();
        let mut binding = GitRepoBinding::new(
            self.tenant.clone(),
            None,
            url,
            GitRef::Branch("main".to_string()),
            None,
            volume.id,
            "app".to_string(),
            strategy,
            false,
            None,
            None,
            None,
        );
        binding.complete_clone("0".repeat(40), 0, None);
        PostgresGitRepoBindingRepository::new(self.db.pool.clone())
            .save(&binding)
            .await
            .unwrap();
        (binding, volume)
    }

    /// A repository whose tree is a clone on this disk. Answers the tree.
    async fn repository_on_disk(&self) -> (GitRepoBinding, PathBuf) {
        let root = self.dirs.path();
        let seed = root.join("seed");
        std::fs::create_dir(&seed).unwrap();
        git(&seed, &["init", "--quiet", "--initial-branch=main"]);
        std::fs::write(seed.join("README.md"), "first line\n").unwrap();
        git(&seed, &["add", "README.md"]);
        git(&seed, &["commit", "--quiet", "-m", "first"]);
        git(root, &["clone", "--quiet", "--bare", "seed", "remote.git"]);
        git(root, &["clone", "--quiet", "remote.git", "tree"]);
        let tree = root.join("tree");
        let (binding, _) = self
            .repository(
                format!("file://{}", root.join("remote.git").display()),
                VolumeBackend::HostPath { path: tree.clone() },
                CloneStrategy::Libgit2,
            )
            .await;
        (binding, tree)
    }

    /// A repository on a volume whose git steps the runner runs.
    async fn repository_on_a_volume(&self) -> (GitRepoBinding, Volume) {
        self.repository(
            "https://example.com/acme/app.git".to_string(),
            VolumeBackend::SeaweedFS {
                filer_endpoint: FilerEndpoint::new("http://filer:8888").unwrap(),
                remote_path: "/aegis/seaweedfs/app".to_string(),
            },
            CloneStrategy::EphemeralCli {
                reason: "a volume of the cluster".to_string(),
            },
        )
        .await
    }

    /// A workflow run on record, running. Answers it and its workflow's name.
    async fn workflow_run(&self) -> (Uuid, String) {
        let run = Uuid::new_v4();
        let name = format!("w-{run}");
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
        .bind(run)
        .bind(TENANT)
        .bind(workflow)
        .execute(&self.db.pool)
        .await
        .unwrap();
        (run, name)
    }

    async fn status(&self, binding: &GitRepoBinding) -> String {
        sqlx::query_scalar("SELECT status FROM git_repo_bindings WHERE id = $1")
            .bind(binding.id.0)
            .fetch_one(&self.db.pool)
            .await
            .unwrap()
    }
}

/// Run `git` in `dir` with no configuration of the machine's.
fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn entry(binding: &GitRepoBinding) -> RunRepository {
    RunRepository {
        binding_id: binding.id,
        branch: None,
        author: None,
        label: None,
        git_ref: None,
        started_from: None,
        tree_reset: None,
        purge: None,
        test_globs: None,
        tests: None,
    }
}

/// A refresh as `OWNER` asks for it.
async fn refresh(node: Node, id: GitRepoBindingId, tenant: TenantId) -> Result<(), GitRepoError> {
    node.service.refresh_repo(&id, &tenant, OWNER).await
}

/// One git step on `volume`.
async fn fetch(
    node: Node,
    binding: GitRepoBinding,
    volume: Volume,
) -> Result<Fetched<String>, CloneError> {
    node.clones.fetch_ephemeral(&binding, &volume, None).await
}

/// While a run on record holds a repository, every node refuses a second run
/// and a refresh, and names the run: the node that prepared it, another one,
/// and one started since. What the first run has not committed stays. Once the
/// run is on record as ended, which no node has heard, the next run starts.
#[tokio::test]
async fn a_second_run_is_refused_by_every_service_until_the_first_is_on_record_as_ended() {
    let Some(cluster) = Cluster::new().await else {
        return;
    };
    let (binding, tree) = cluster.repository_on_disk().await;
    let (first, name) = cluster.workflow_run().await;
    let (one, other) = (cluster.node(), cluster.node());
    one.service
        .prepare_for_run(&cluster.tenant, Some(OWNER), first, &[entry(&binding)])
        .await
        .unwrap_or_else(|e| panic!("the first run was not prepared: {e}"));
    let uncommitted = tree.join("uncommitted.txt");
    std::fs::write(&uncommitted, "the first run's work\n").unwrap();

    let anew = cluster.node();
    for (which, node) in [("one", &one), ("other", &other), ("anew", &anew)] {
        let second = Uuid::new_v4();
        match node
            .service
            .prepare_for_run(&cluster.tenant, Some(OWNER), second, &[entry(&binding)])
            .await
        {
            Err(RunRepositoryError::Refused(sentence)) => assert!(
                sentence.starts_with(&format!(
                    "repository 'app' is in use by another run ({name}, run {first}, begun "
                )),
                "{which}: {sentence}"
            ),
            answer => panic!("{which} answered the second run {answer:?}"),
        }
        match node
            .service
            .refresh_repo(&binding.id, &cluster.tenant, OWNER)
            .await
        {
            Err(GitRepoError::HeldByRun { by, .. }) => assert!(
                by.starts_with(&format!("a run ({name}, run {first}, begun ")),
                "{which}: {by}"
            ),
            answer => panic!("{which} answered the refresh {answer:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(&uncommitted).unwrap(),
            "the first run's work\n",
            "{which}"
        );
    }
    assert_eq!(cluster.status(&binding).await, "Ready");

    sqlx::query("UPDATE workflow_executions SET status = 'completed' WHERE id = $1")
        .bind(first)
        .execute(&cluster.db.pool)
        .await
        .unwrap();
    let (next, _) = cluster.workflow_run().await;
    other
        .service
        .prepare_for_run(&cluster.tenant, Some(OWNER), next, &[entry(&binding)])
        .await
        .unwrap_or_else(|e| panic!("the next run was not prepared: {e}"));
    cluster.db.drop().await;
}

/// Two refreshes asked of two services at once: one runs its git step, and
/// the other is told that the repository is busy while that step still runs.
#[tokio::test]
async fn two_refreshes_at_once_from_two_services_run_one_git_step() {
    let Some(cluster) = Cluster::new().await else {
        return;
    };
    let (binding, _) = cluster.repository_on_a_volume().await;
    let a = tokio::spawn(refresh(cluster.node(), binding.id, cluster.tenant.clone()));
    let b = tokio::spawn(refresh(cluster.node(), binding.id, cluster.tenant.clone()));

    // No step ends before the gate opens, so the first answer is the refusal.
    let (answer, going) = tokio::time::timeout(SOON, futures::future::select(a, b))
        .await
        .expect("neither refresh was refused")
        .factor_first();
    let answer = answer.unwrap();
    assert!(
        matches!(answer, Err(GitRepoError::BindingBusy(_))),
        "{answer:?}"
    );
    cluster.runner.until_begun(1).await;
    assert_eq!(cluster.status(&binding).await, "Refreshing");

    cluster.runner.let_one_end();
    going.await.unwrap().expect("the refresh that began");
    assert_eq!(cluster.runner.begun(), 1);
    assert_eq!(cluster.status(&binding).await, "Ready");
    cluster.db.drop().await;
}

/// A git step on a volume waits on one service while another runs one on it.
/// It begins when that one has ended, and also when that one's task is
/// dropped.
#[tokio::test]
async fn a_git_step_waits_while_another_service_runs_one_on_the_volume() {
    let Some(cluster) = Cluster::new().await else {
        return;
    };
    let (binding, volume) = cluster.repository_on_a_volume().await;
    let first = tokio::spawn(fetch(cluster.node(), binding.clone(), volume.clone()));
    cluster.runner.until_begun(1).await;
    let second = tokio::spawn(fetch(cluster.node(), binding.clone(), volume.clone()));
    // Long enough for the second to have asked for the lock more than once.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(cluster.runner.begun(), 1, "two steps ran on one volume");
    assert!(!second.is_finished());

    cluster.runner.let_one_end();
    first.await.unwrap().expect("the first step");
    cluster.runner.until_begun(2).await;

    let third = tokio::spawn(fetch(cluster.node(), binding, volume));
    second.abort();
    assert!(second.await.unwrap_err().is_cancelled());
    cluster.runner.until_begun(3).await;
    cluster.runner.let_one_end();
    third.await.unwrap().expect("the third step");
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM git_step_locks")
        .fetch_one(&cluster.db.pool)
        .await
        .unwrap();
    assert_eq!(left, 0, "a step that ended left its lock");
    cluster.db.drop().await;
}

/// The lock of a service that died keeps a step waiting until it lapses.
#[tokio::test]
async fn a_git_step_begins_once_the_lock_of_a_dead_service_has_lapsed() {
    let Some(cluster) = Cluster::new().await else {
        return;
    };
    let (binding, volume) = cluster.repository_on_a_volume().await;
    sqlx::query(
        "INSERT INTO git_step_locks (volume_id, holder, lapses_at) \
         VALUES ($1, $2, now() + interval '1 hour')",
    )
    .bind(volume.id.0)
    .bind(Uuid::new_v4())
    .execute(&cluster.db.pool)
    .await
    .unwrap();

    let step = tokio::spawn(fetch(cluster.node(), binding, volume));
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(cluster.runner.begun(), 0, "the step did not wait");

    sqlx::query("UPDATE git_step_locks SET lapses_at = now() - interval '1 second'")
        .execute(&cluster.db.pool)
        .await
        .unwrap();
    cluster.runner.until_begun(1).await;
    cluster.runner.let_one_end();
    step.await.unwrap().expect("the step");
    cluster.db.drop().await;
}

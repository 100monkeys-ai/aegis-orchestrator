// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A run names its repository by URL, and the platform keeps the binding
//!
//! AEGIS ADR-141 F2a, through the git repository service the start paths
//! call and through the workflow start. The repository is a bare repository
//! on the local disk, reached at `https://github.com/org/repo.git` by
//! the clone step's own git (its configuration rewrites that host to the
//! local directory), on a SeaweedFS-shaped volume whose git steps the host's
//! shell runs.
//!
//! | Scenario | Test |
//! |---|---|
//! | The person's binding of that URL and ref is reused, first | `a_url_with_a_binding_of_that_url_and_ref_reuses_it_before_any_credential_is_read` |
//! | None: made from the one GitHub credential, cloned, then prepared | `a_url_with_no_binding_is_bound_with_the_persons_one_github_credential_and_cloned` |
//! | No ref named: the repository's own default branch | `a_url_naming_no_ref_is_cloned_at_the_repositorys_own_default_branch` |
//! | No ref named: the binding on that branch is reused, one on main is not | `a_url_naming_no_ref_reuses_the_binding_on_the_default_branch_alone` |
//! | A repository that names no default branch | `a_url_naming_no_ref_of_a_repository_without_a_default_branch_is_refused` |
//! | No active GitHub credential | `a_url_is_refused_when_the_person_has_no_active_github_credential` |
//! | Two active GitHub credentials | `a_url_is_refused_when_the_person_has_two_active_github_credentials` |
//! | A URL the credential cannot reach: refused, its binding kept Failed with the reason | `a_url_the_clone_cannot_reach_is_refused_with_the_clones_sentence_and_keeps_its_binding_failed_with_it` |
//! | A run naming a binding whose clone failed: refused with the reason | `a_run_naming_a_binding_whose_clone_failed_is_refused_with_the_failures_reason` |
//! | The next run naming that URL clones it again, on its binding | `a_url_whose_clone_failed_is_cloned_again_on_its_binding_by_the_next_run` |
//! | Failed again: still one binding, Failed with the new reason | `a_url_whose_clone_failed_again_keeps_its_binding_failed_with_the_new_reason` |
//! | A Failed binding its owner deletes frees its volume | `a_binding_whose_clone_failed_frees_its_volume_when_its_owner_deletes_it` |
//! | `history: "full"`: an unshallow binding, every commit cloned | `a_url_asking_for_full_history_is_bound_unshallow_and_cloned_with_every_commit` |
//! | No history named: the clone is shallow, as before | `a_url_naming_no_history_is_cloned_shallow` |
//! | A shallow binding is not reused for full history | `a_shallow_binding_of_that_url_and_ref_is_not_reused_for_full_history` |
//! | The workflow start resolves before it prepares | `a_workflow_start_resolves_a_url_entry_before_its_repositories_are_prepared` |
//! | A refused URL starts nothing | `a_workflow_start_whose_url_is_refused_prepares_nothing_and_starts_nothing` |
//! | A git step that never ends fails its clone at the step timeout, its binding kept Failed | `a_git_step_that_never_ends_fails_its_clone_at_the_step_timeout` |
//! | A caller giving up leaves its clone to finish | `a_caller_that_gives_up_leaves_its_clone_to_finish` |
//! | A clone its process died in is retried, once | `a_clone_its_process_died_in_is_retried_and_becomes_ready` |
//! | Interrupted again after its retry: Failed, with the reason | `a_clone_interrupted_again_after_its_retry_is_failed_with_the_reason` |
//! | A refresh its process died in is retried | `a_refresh_its_process_died_in_is_retried_and_becomes_ready` |
//! | Two workspaces' interrupted clones: side by side, one at a time for each | `interrupted_clones_of_two_workspaces_are_retried_side_by_side` |
//! | A clone inside its step timeout is its process's | `a_clone_inside_its_step_timeout_is_left_to_the_process_running_it` |
//! | A removal while a clone or refresh runs is refused | `a_repository_is_not_removed_while_a_clone_or_refresh_of_it_runs` |
//! | So is a delete of its volume | `a_repositorys_volume_is_not_deleted_while_a_clone_or_refresh_of_it_runs` |
//! | A volume in deletion is neither cloned nor refreshed onto | `a_clone_or_refresh_does_not_start_on_a_volume_in_deletion` |

use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};

use aegis_orchestrator_core::application::git_clone_executor::{
    EphemeralCliEngine, EphemeralCliPaths, GitCloneExecutor,
};
use aegis_orchestrator_core::application::git_repo_service::GitRepoError;
use aegis_orchestrator_core::application::git_repo_service::{
    GitRepoService, PreparedRepository, RunMount, RunRepositories, RunRepositoryError,
};
use aegis_orchestrator_core::application::nfs_gateway::NfsVolumeRegistry;
use aegis_orchestrator_core::application::ports::{StartWorkflowParams, WorkflowEnginePort};
use aegis_orchestrator_core::application::start_workflow_execution::{
    StandardStartWorkflowExecutionUseCase, StartWorkflowExecutionRequest,
    StartWorkflowExecutionUseCase,
};
use aegis_orchestrator_core::application::temporal_mapper::TemporalWorkflowDefinition;
use aegis_orchestrator_core::application::user_volume_service::{
    UserVolumeError, UserVolumeService,
};
use aegis_orchestrator_core::application::volume_manager::{VolumeDeletion, VolumeService};
use aegis_orchestrator_core::domain::credential::{
    CredentialBindingId, CredentialBindingRepository, CredentialGrant, CredentialMetadata,
    CredentialProvider, CredentialScope, CredentialStatus, CredentialType, GrantTarget,
    OAuthPendingState, UserCredentialBinding,
};
use aegis_orchestrator_core::domain::execution::{ExecutionError, ServerChoice};
use aegis_orchestrator_core::domain::fsal::{AegisFSAL, EventPublisher};
use aegis_orchestrator_core::domain::git_repo::{
    parse_requested_repositories, CloneStrategy, GitRef, GitRepoBinding, GitRepoBindingId,
    GitRepoBindingRepository, GitRepoStatus, RequestedRepository, RunRepository,
};
use aegis_orchestrator_core::domain::iam::ZaruTier;
use aegis_orchestrator_core::domain::repository::{
    RepositoryError, VolumeRepository, WorkflowRepository,
};
use aegis_orchestrator_core::domain::runtime::{
    ContainerStepConfig, ContainerStepError, ContainerStepResult, ContainerStepRunner, InstanceId,
};
use aegis_orchestrator_core::domain::secrets::{SecretPath, SecretStore, SensitiveString};
use aegis_orchestrator_core::domain::shared_kernel::{TenantId, VolumeId};
use aegis_orchestrator_core::domain::volume::{
    AccessMode, FilerEndpoint, StorageClass, Volume, VolumeBackend, VolumeMount, VolumeOwnership,
    VolumeStatus,
};
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::{
    InMemoryVolumeRepository, InMemoryWorkflowExecutionRepository, InMemoryWorkflowRepository,
};
use aegis_orchestrator_core::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;

const PERSON: &str = "person-sub";
const URL: &str = "https://github.com/org/repo.git";
const MISSING_URL: &str = "https://github.com/org/missing.git";
const TOKEN: &str = "Mk21-stored-token";

// ===========================================================================
// The step runner: the step's own script, run by the host's shell, with a
// git configuration that rewrites the test host to the local disk
// ===========================================================================

struct ShellStepRunner {
    home: tempfile::TempDir,
    seen: Mutex<Vec<ContainerStepConfig>>,
    mode: Mutex<StepMode>,
}

/// How the runner's next steps go.
#[derive(Clone)]
enum StepMode {
    /// The step's script runs.
    Run,
    /// The step never ends on its own, as a git step on a mount that went
    /// away: like the platform's runner, a step given a timeout ends at it
    /// with `TimeoutExpired`, and one given none waits for ever.
    Hang,
    /// The step says it started, then waits for a permit before its script
    /// runs.
    Gated(Arc<tokio::sync::Notify>, Arc<tokio::sync::Semaphore>),
}

impl ShellStepRunner {
    /// A runner whose git reaches `https://github.com/org/<name>` at
    /// `<root>/<name>`.
    fn rewriting_to(root: &Path) -> Self {
        let home = tempfile::tempdir().expect("home for the step");
        std::fs::write(
            home.path().join(".gitconfig"),
            format!(
                "[url \"file://{}/\"]\n\tinsteadOf = https://github.com/org/\n",
                root.display()
            ),
        )
        .expect("the step's git configuration");
        Self {
            home,
            seen: Mutex::new(Vec::new()),
            mode: Mutex::new(StepMode::Run),
        }
    }

    fn steps(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    fn set_mode(&self, mode: StepMode) {
        *self.mode.lock().unwrap() = mode;
    }
}

#[async_trait]
impl ContainerStepRunner for ShellStepRunner {
    async fn run_step(
        &self,
        config: ContainerStepConfig,
    ) -> Result<ContainerStepResult, ContainerStepError> {
        self.seen.lock().unwrap().push(config.clone());
        let mode = self.mode.lock().unwrap().clone();
        match mode {
            StepMode::Run => {}
            StepMode::Hang => match config.resources.as_ref().and_then(|r| r.timeout) {
                Some(timeout) => {
                    tokio::time::sleep(timeout).await;
                    return Err(ContainerStepError::TimeoutExpired {
                        timeout_secs: timeout.as_secs(),
                    });
                }
                None => std::future::pending::<()>().await,
            },
            StepMode::Gated(started, release) => {
                started.notify_one();
                release.acquire().await.expect("the gate is open").forget();
            }
        }
        let mut argv: Vec<String> = config.entrypoint.clone().unwrap_or_default();
        argv.extend(config.command.iter().cloned());
        let home = self.home.path().to_path_buf();
        let env = config.env.clone();
        let stdin = config.stdin.as_ref().map(|b| b.expose().to_vec());
        tokio::task::spawn_blocking(move || {
            let mut cmd = Command::new(&argv[0]);
            cmd.args(&argv[1..])
                .env_clear()
                .env("PATH", std::env::var("PATH").unwrap_or_default())
                .env("HOME", &home)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_ALLOW_PROTOCOL", "file:https")
                .envs(env.iter())
                .stdin(if stdin.is_some() {
                    Stdio::piped()
                } else {
                    Stdio::null()
                })
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let started = std::time::Instant::now();
            let mut child = cmd
                .spawn()
                .map_err(|e| ContainerStepError::DockerError(format!("spawn: {e}")))?;
            if let Some(bytes) = stdin {
                let mut input = child.stdin.take().unwrap();
                input
                    .write_all(&bytes)
                    .map_err(|e| ContainerStepError::DockerError(format!("stdin: {e}")))?;
            }
            let out = child
                .wait_with_output()
                .map_err(|e| ContainerStepError::DockerError(format!("wait: {e}")))?;
            Ok(ContainerStepResult {
                exit_code: out.status.code().unwrap_or(-1),
                stdout: String::from_utf8_lossy(&out.stdout).to_string(),
                stderr: String::from_utf8_lossy(&out.stderr).to_string(),
                duration_ms: started.elapsed().as_millis() as u64,
                collected: Vec::new(),
            })
        })
        .await
        .map_err(|e| ContainerStepError::DockerError(format!("join: {e}")))?
    }
}

// ===========================================================================
// In-memory repositories
// ===========================================================================

#[derive(Default)]
struct Bindings {
    bindings: RwLock<HashMap<GitRepoBindingId, GitRepoBinding>>,
    /// Each binding's interruptions, kept as the table keeps them: counted
    /// by a claim, cleared by a save that leaves the binding neither
    /// `Cloning` nor `Refreshing`.
    interruptions: Mutex<HashMap<GitRepoBindingId, u32>>,
}

impl Bindings {
    fn all(&self) -> Vec<GitRepoBinding> {
        self.bindings.read().unwrap().values().cloned().collect()
    }

    fn get(&self, id: &GitRepoBindingId) -> GitRepoBinding {
        self.bindings
            .read()
            .unwrap()
            .get(id)
            .cloned()
            .expect("the binding")
    }

    /// Put `id`'s last change `ago` in the past, as time passing would.
    fn age(&self, id: &GitRepoBindingId, ago: chrono::Duration) {
        let mut map = self.bindings.write().unwrap();
        let binding = map.get_mut(id).expect("the binding");
        binding.updated_at = chrono::Utc::now() - ago;
    }
}

fn in_flight(status: &GitRepoStatus) -> bool {
    matches!(status, GitRepoStatus::Cloning | GitRepoStatus::Refreshing)
}

#[async_trait]
impl GitRepoBindingRepository for Bindings {
    async fn save(&self, binding: &GitRepoBinding) -> Result<(), RepositoryError> {
        if !in_flight(&binding.status) {
            self.interruptions.lock().unwrap().remove(&binding.id);
        }
        self.bindings
            .write()
            .unwrap()
            .insert(binding.id, binding.clone());
        Ok(())
    }
    async fn find_interrupted(
        &self,
        changed_before: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<GitRepoBinding>, RepositoryError> {
        Ok(self
            .bindings
            .read()
            .unwrap()
            .values()
            .filter(|b| in_flight(&b.status) && b.updated_at < changed_before)
            .cloned()
            .collect())
    }
    async fn claim_interrupted(
        &self,
        id: &GitRepoBindingId,
        seen: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<u32>, RepositoryError> {
        let mut map = self.bindings.write().unwrap();
        let Some(binding) = map.get_mut(id) else {
            return Ok(None);
        };
        if !in_flight(&binding.status) || binding.updated_at != seen {
            return Ok(None);
        }
        binding.updated_at = chrono::Utc::now();
        let mut interruptions = self.interruptions.lock().unwrap();
        let count = interruptions.entry(*id).or_insert(0);
        *count += 1;
        Ok(Some(*count))
    }
    async fn renew_lease(&self, _id: &GitRepoBindingId) -> Result<bool, RepositoryError> {
        Ok(false)
    }
    async fn find_by_id(
        &self,
        id: &GitRepoBindingId,
    ) -> Result<Option<GitRepoBinding>, RepositoryError> {
        Ok(self.bindings.read().unwrap().get(id).cloned())
    }
    async fn find_by_owner(
        &self,
        tenant_id: &TenantId,
        _owner: &str,
    ) -> Result<Vec<GitRepoBinding>, RepositoryError> {
        Ok(self
            .bindings
            .read()
            .unwrap()
            .values()
            .filter(|b| &b.tenant_id == tenant_id)
            .cloned()
            .collect())
    }
    async fn find_by_volume_id(
        &self,
        volume_id: &VolumeId,
    ) -> Result<Option<GitRepoBinding>, RepositoryError> {
        Ok(self
            .bindings
            .read()
            .unwrap()
            .values()
            .find(|b| &b.volume_id == volume_id)
            .cloned())
    }
    async fn find_by_webhook_lookup_hash(
        &self,
        hash: &str,
    ) -> Result<Option<GitRepoBinding>, RepositoryError> {
        Ok(self
            .bindings
            .read()
            .unwrap()
            .values()
            .find(|b| b.webhook_lookup_hash.as_deref() == Some(hash))
            .cloned())
    }
    async fn count_by_owner(
        &self,
        _tenant_id: &TenantId,
        _owner: &str,
    ) -> Result<u32, RepositoryError> {
        Ok(0)
    }
    async fn delete(&self, id: &GitRepoBindingId) -> Result<(), RepositoryError> {
        self.bindings.write().unwrap().remove(id);
        Ok(())
    }
}

#[derive(Default)]
struct Credentials(RwLock<HashMap<CredentialBindingId, UserCredentialBinding>>);

#[async_trait]
impl CredentialBindingRepository for Credentials {
    async fn save(&self, binding: &UserCredentialBinding) -> anyhow::Result<()> {
        self.0.write().unwrap().insert(binding.id, binding.clone());
        Ok(())
    }
    async fn find_by_id(
        &self,
        id: &CredentialBindingId,
    ) -> anyhow::Result<Option<UserCredentialBinding>> {
        Ok(self.0.read().unwrap().get(id).cloned())
    }
    async fn find_by_owner(
        &self,
        tenant_id: &TenantId,
        owner_user_id: &str,
    ) -> anyhow::Result<Vec<UserCredentialBinding>> {
        Ok(self
            .0
            .read()
            .unwrap()
            .values()
            .filter(|b| &b.tenant_id == tenant_id && b.owner_user_id == owner_user_id)
            .cloned()
            .collect())
    }
    async fn find_active_grants_for_target(
        &self,
        _: &TenantId,
        _: &str,
        _: &CredentialProvider,
        _: &GrantTarget,
    ) -> anyhow::Result<Vec<CredentialGrant>> {
        Ok(Vec::new())
    }
    async fn delete(&self, id: &CredentialBindingId) -> anyhow::Result<()> {
        self.0.write().unwrap().remove(id);
        Ok(())
    }
    async fn save_oauth_state(
        &self,
        _: &str,
        _: &CredentialBindingId,
        _: &str,
        _: &str,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn find_oauth_state(&self, _: &str) -> anyhow::Result<Option<OAuthPendingState>> {
        Ok(None)
    }
    async fn delete_oauth_state(&self, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn delete_expired_oauth_states(
        &self,
        _: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<u64> {
        Ok(0)
    }
}

/// Creates SeaweedFS-shaped volumes, as production's storage does.
struct SeaweedVolumes {
    repo: Arc<InMemoryVolumeRepository>,
}

#[async_trait]
impl VolumeService for SeaweedVolumes {
    async fn create_volume(
        &self,
        name: String,
        tenant_id: TenantId,
        storage_class: StorageClass,
        size_limit_mb: u64,
        ownership: VolumeOwnership,
    ) -> anyhow::Result<VolumeId> {
        let id = VolumeId::new();
        self.repo
            .save(&Volume {
                id,
                name,
                tenant_id,
                storage_class,
                backend: VolumeBackend::SeaweedFS {
                    filer_endpoint: FilerEndpoint::new("http://filer:8888").unwrap(),
                    remote_path: format!("/aegis/seaweedfs/{}", id.0),
                },
                size_limit_bytes: size_limit_mb * 1024 * 1024,
                status: VolumeStatus::Available,
                ownership,
                created_at: chrono::Utc::now(),
                attached_at: None,
                detached_at: None,
                expires_at: None,
                host_node_id: None,
            })
            .await?;
        Ok(id)
    }
    async fn get_volume(&self, id: VolumeId) -> anyhow::Result<Volume> {
        self.repo
            .find_by_id(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("not found"))
    }
    async fn list_volumes_by_tenant(&self, tenant_id: TenantId) -> anyhow::Result<Vec<Volume>> {
        Ok(self.repo.find_by_tenant(tenant_id).await?)
    }
    async fn list_volumes_by_ownership(
        &self,
        ownership: &VolumeOwnership,
    ) -> anyhow::Result<Vec<Volume>> {
        Ok(self.repo.find_by_ownership(ownership).await?)
    }
    async fn attach_volume(
        &self,
        _volume_id: VolumeId,
        _instance_id: InstanceId,
        _mount_point: PathBuf,
        _access_mode: AccessMode,
    ) -> anyhow::Result<VolumeMount> {
        unreachable!()
    }
    async fn detach_volume(
        &self,
        _volume_id: VolumeId,
        _instance_id: InstanceId,
    ) -> anyhow::Result<()> {
        unreachable!()
    }
    async fn delete_volume(&self, volume_id: VolumeId) -> anyhow::Result<()> {
        self.repo.delete(volume_id).await?;
        Ok(())
    }
    async fn get_volume_usage(&self, _volume_id: VolumeId) -> anyhow::Result<u64> {
        Ok(0)
    }
    async fn cleanup_expired_volumes(&self) -> anyhow::Result<usize> {
        Ok(0)
    }
    async fn create_volumes_for_execution(
        &self,
        _execution_id: aegis_orchestrator_core::domain::execution::ExecutionId,
        _tenant_id: TenantId,
        _volume_specs: &[aegis_orchestrator_core::domain::agent::VolumeSpec],
        _storage_mode: &str,
    ) -> anyhow::Result<Vec<Volume>> {
        Ok(vec![])
    }
    async fn persist_external_volume(
        &self,
        _volume_id: VolumeId,
        _name: String,
        _tenant_id: TenantId,
        _remote_path: String,
        _size_limit_bytes: u64,
        _ownership: VolumeOwnership,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

struct NoEvents;
#[async_trait]
impl EventPublisher for NoEvents {
    async fn publish_storage_event(
        &self,
        _e: aegis_orchestrator_core::domain::events::StorageEvent,
    ) {
    }
}

fn unused_storage_provider() -> Arc<dyn aegis_orchestrator_core::domain::storage::StorageProvider> {
    use aegis_orchestrator_core::domain::storage::{
        DirEntry, FileAttributes, FileHandle, OpenMode, StorageError, StorageProvider,
    };
    struct Unused;
    #[async_trait]
    impl StorageProvider for Unused {
        async fn create_directory(&self, _p: &str) -> Result<(), StorageError> {
            Ok(())
        }
        async fn delete_directory(&self, _p: &str) -> Result<(), StorageError> {
            Ok(())
        }
        async fn set_quota(&self, _p: &str, _b: u64) -> Result<(), StorageError> {
            Ok(())
        }
        async fn get_usage(&self, _p: &str) -> Result<u64, StorageError> {
            Ok(0)
        }
        async fn health_check(&self) -> Result<(), StorageError> {
            Ok(())
        }
        async fn open_file(&self, _p: &str, _m: OpenMode) -> Result<FileHandle, StorageError> {
            unreachable!()
        }
        async fn read_at(
            &self,
            _h: &FileHandle,
            _o: u64,
            _l: usize,
        ) -> Result<Vec<u8>, StorageError> {
            unreachable!()
        }
        async fn write_at(
            &self,
            _h: &FileHandle,
            _o: u64,
            _d: &[u8],
        ) -> Result<usize, StorageError> {
            unreachable!()
        }
        async fn close_file(&self, _h: &FileHandle) -> Result<(), StorageError> {
            unreachable!()
        }
        async fn stat(&self, _p: &str) -> Result<FileAttributes, StorageError> {
            unreachable!()
        }
        async fn readdir(&self, _p: &str) -> Result<Vec<DirEntry>, StorageError> {
            unreachable!()
        }
        async fn create_file(&self, _p: &str, _m: u32) -> Result<FileHandle, StorageError> {
            unreachable!()
        }
        async fn delete_file(&self, _p: &str) -> Result<(), StorageError> {
            unreachable!()
        }
        async fn rename(&self, _f: &str, _t: &str) -> Result<(), StorageError> {
            unreachable!()
        }
    }
    Arc::new(Unused)
}

// ===========================================================================
// Fixture
// ===========================================================================

/// Run `git` in `dir` with no configuration of the machine's.
fn git(dir: &Path, args: &[&str]) -> String {
    let home = dir.join(".git-test-home");
    std::fs::create_dir_all(&home).unwrap();
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("HOME", &home)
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
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct Fixture {
    service: Arc<GitRepoService>,
    people: Arc<UserVolumeService>,
    bindings: Arc<Bindings>,
    credentials: Arc<Credentials>,
    store: Arc<TestSecretStore>,
    volume_repo: Arc<InMemoryVolumeRepository>,
    runner: Arc<ShellStepRunner>,
    bare: PathBuf,
    workspace: PathBuf,
    tenant: TenantId,
    _dirs: tempfile::TempDir,
}

async fn fixture() -> Fixture {
    fixture_in(TenantId::consumer(), |service| service).await
}

/// [`fixture`], in the workspace `tenant` and with its service finished by
/// `wire`.
async fn fixture_in(
    tenant: TenantId,
    wire: impl FnOnce(GitRepoService) -> GitRepoService,
) -> Fixture {
    let dirs = tempfile::tempdir().unwrap();
    let remotes = dirs.path().join("remotes");
    let bare = remotes.join("repo.git");
    let seed = dirs.path().join("seed");
    std::fs::create_dir_all(&bare).unwrap();
    std::fs::create_dir_all(&seed).unwrap();
    git(&bare, &["init", "--bare", "--initial-branch=main"]);
    git(&seed, &["init", "--initial-branch=main"]);
    std::fs::write(seed.join("README.md"), "first line\n").unwrap();
    git(&seed, &["add", "README.md"]);
    git(&seed, &["commit", "-m", "first"]);
    git(&seed, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&seed, &["push", "origin", "main"]);

    let workspace = dirs.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let scratch = dirs.path().join("scratch").join("aegis-git");
    std::fs::create_dir_all(scratch.parent().unwrap()).unwrap();

    let event_bus = Arc::new(EventBus::new(64));
    let volume_repo = Arc::new(InMemoryVolumeRepository::new());
    let bindings = Arc::new(Bindings::default());
    let people = Arc::new(
        UserVolumeService::new(
            volume_repo.clone() as Arc<dyn VolumeRepository>,
            Arc::new(SeaweedVolumes {
                repo: volume_repo.clone(),
            }) as Arc<dyn VolumeService>,
            event_bus.clone(),
            aegis_orchestrator_core::domain::volume::StorageTierLimits::default(),
        )
        .with_git_bindings(bindings.clone()),
    );
    let store = Arc::new(TestSecretStore::new());
    let secrets_manager = Arc::new(SecretsManager::from_store(store.clone(), event_bus.clone()));
    let fsal = Arc::new(AegisFSAL::new(
        unused_storage_provider(),
        volume_repo.clone() as Arc<dyn VolumeRepository>,
        Arc::new(parking_lot::RwLock::new(HashMap::new())),
        Arc::new(NoEvents),
    ));
    let runner = Arc::new(ShellStepRunner::rewriting_to(&remotes));
    let engine = EphemeralCliEngine::new(
        runner.clone() as Arc<dyn ContainerStepRunner>,
        Arc::new(NfsVolumeRegistry::new()),
    )
    .with_paths(EphemeralCliPaths {
        workspace: workspace.display().to_string(),
        scratch: scratch.display().to_string(),
    });
    let clone_executor = Arc::new(GitCloneExecutor::new(
        secrets_manager.clone(),
        fsal,
        Some(Arc::new(engine)),
    ));
    let credentials = Arc::new(Credentials::default());
    let service = GitRepoService::new(
        bindings.clone() as Arc<dyn GitRepoBindingRepository>,
        people.clone(),
        clone_executor,
        secrets_manager,
        event_bus,
    )
    .with_credential_repo(credentials.clone() as Arc<dyn CredentialBindingRepository>);
    let service = wire(service).shared();
    Fixture {
        service,
        people,
        bindings,
        credentials,
        store,
        volume_repo,
        runner,
        bare,
        workspace,
        tenant,
        _dirs: dirs,
    }
}

impl Fixture {
    /// A credential binding of the person's, its token stored.
    async fn credential(&self, provider: &str, status: CredentialStatus) -> CredentialBindingId {
        let id = CredentialBindingId::new();
        let now = chrono::Utc::now();
        let secret_path = SecretPath::for_tenant(
            self.tenant.clone(),
            "kv",
            format!("users/{PERSON}/credentials/{}", id.0),
        );
        let mut secret = HashMap::new();
        secret.insert("value".to_string(), SensitiveString::new(TOKEN));
        self.store
            .write(&secret_path.effective_mount(), secret_path.path(), secret)
            .await
            .expect("store the secret");
        self.credentials
            .save(&UserCredentialBinding {
                id,
                owner_user_id: PERSON.to_string(),
                tenant_id: self.tenant.clone(),
                credential_type: CredentialType::Secret,
                provider: CredentialProvider::new(provider),
                secret_path,
                scope: CredentialScope::Personal,
                status,
                metadata: CredentialMetadata {
                    label: provider.to_string(),
                    tags: None,
                    service_url: None,
                    external_account_id: None,
                    oauth_scopes: None,
                    mailbox: None,
                    reach: None,
                    calendar: None,
                    credential_template: None,
                    secret_replaced_at: None,
                    app: None,
                },
                grants: Vec::new(),
                created_at: now,
                updated_at: now,
            })
            .await
            .expect("save the credential binding");
        id
    }

    /// A Ready binding of the person's of `url` on `git_ref`, never cloned.
    async fn existing_binding(&self, url: &str, git_ref: &str, label: &str) -> GitRepoBindingId {
        let volume = Volume::new(
            format!("git-{label}"),
            self.tenant.clone(),
            StorageClass::persistent(),
            VolumeBackend::SeaweedFS {
                filer_endpoint: FilerEndpoint::new("http://filer:8888").unwrap(),
                remote_path: format!("/aegis/seaweedfs/{label}"),
            },
            64 * 1024 * 1024,
            VolumeOwnership::persistent(PERSON),
        )
        .unwrap();
        self.volume_repo.save(&volume).await.unwrap();
        let mut binding = GitRepoBinding::new(
            self.tenant.clone(),
            None,
            url.to_string(),
            GitRef::Branch(git_ref.to_string()),
            None,
            volume.id,
            label.to_string(),
            CloneStrategy::EphemeralCli {
                reason: "SeaweedFS volume requires FUSE-mounted container".to_string(),
            },
            false,
            None,
            None,
            None,
        );
        binding.complete_clone("0".repeat(40), 0, None);
        let _ = binding.take_events();
        self.bindings.save(&binding).await.unwrap();
        binding.id
    }

    /// Resolve `value`'s entries for a run whose GitHub choice is `github`
    /// (Zaru ADR-0071 D1 (d)).
    async fn resolve(
        &self,
        value: Value,
        github: ServerChoice,
    ) -> Result<Vec<RunRepository>, RunRepositoryError> {
        let requested = parse_requested_repositories(&value)
            .unwrap_or_else(|e| panic!("{value} was not admitted: {e}"));
        self.service
            .resolve_requested(
                &self.tenant,
                Some(PERSON),
                ZaruTier::Pro,
                &github,
                requested,
            )
            .await
    }
}

fn refusal<T: std::fmt::Debug>(result: Result<T, RunRepositoryError>) -> String {
    match result {
        Err(RunRepositoryError::Refused(sentence)) => sentence,
        other => panic!("the URL was not refused: {other:?}"),
    }
}

// ===========================================================================
// The resolution: reuse, create, refuse
// ===========================================================================

#[tokio::test]
async fn a_url_with_a_binding_of_that_url_and_ref_reuses_it_before_any_credential_is_read() {
    let fx = fixture().await;
    // The run names a GitHub binding (Zaru ADR-0071 D1 (d)); the binding of
    // that URL, made with no credential, is reused with no git step.
    let github = fx.credential("github", CredentialStatus::Active).await;
    let on_release = fx
        .existing_binding("https://github.com/org/repo", "release", "repo-release")
        .await;
    let on_main = fx
        .existing_binding("https://github.com/org/repo", "main", "repo")
        .await;

    let entries = fx
        .resolve(
            json!([{ "url": URL, "branch": "feature/x" }]),
            ServerChoice::Bindings(vec![github]),
        )
        .await
        .unwrap_or_else(|e| panic!("the URL with a binding of it on main was refused: {e:?}"));

    assert_eq!(
        entries,
        vec![RunRepository {
            binding_id: on_main,
            branch: Some("feature/x".to_string()),
            author: None,
            label: None,
            git_ref: None,
            started_from: None,
            tree_reset: None,
            purge: None,
            test_globs: None,
            tests: None,
        }],
        "the URL did not resolve to the binding of that URL and ref (main), \
         the one on release being {on_release}"
    );
    assert_eq!(
        fx.bindings.all().len(),
        2,
        "a binding was made beside the reused one"
    );
    assert_eq!(fx.runner.steps(), 0, "a git step ran for a reused binding");
}

#[tokio::test]
async fn a_url_with_no_binding_is_bound_with_the_persons_one_github_credential_and_cloned() {
    let fx = fixture().await;
    let github = fx.credential("github", CredentialStatus::Active).await;
    // Neither of these is the one: another provider's, and an inactive GitHub one.
    fx.credential("gitlab", CredentialStatus::Active).await;
    fx.credential("github", CredentialStatus::Revoked).await;

    let entries = fx
        .resolve(
            json!([{ "url": URL }]),
            ServerChoice::Bindings(vec![github]),
        )
        .await
        .unwrap_or_else(|e| panic!("the URL with one active GitHub credential was refused: {e:?}"));

    let made = fx.bindings.all();
    assert_eq!(made.len(), 1, "not exactly one binding was made: {made:?}");
    let binding = &made[0];
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0].binding_id, binding.id,
        "the entry names another binding"
    );
    assert_eq!(
        entries[0].branch, None,
        "the entry gained a branch it was not given"
    );
    assert_eq!(
        binding.label, "repo",
        "the label is not the repository's name"
    );
    assert_eq!(binding.credential_binding_id, Some(github));
    assert_eq!(binding.repo_url.expose(), URL);
    assert_eq!(binding.git_ref, GitRef::Branch("main".to_string()));
    assert_eq!(
        binding.status,
        GitRepoStatus::Ready,
        "the clone was not awaited to Ready"
    );
    assert_eq!(
        binding.last_commit_sha.as_deref(),
        Some(git(&fx.bare, &["rev-parse", "refs/heads/main"]).as_str()),
        "the binding was not cloned from the repository's main"
    );

    // Then the run proceeds as with a binding_id.
    let run = uuid::Uuid::new_v4();
    let prepared = fx
        .service
        .prepare_for_run(&fx.tenant, Some(PERSON), run, &entries)
        .await
        .unwrap_or_else(|e| panic!("the made binding was not prepared for the run: {e:?}"));
    assert_eq!(prepared[0].label.as_deref(), Some("repo"));
    assert_eq!(prepared[0].git_ref.as_deref(), Some("main"));
}

/// A repository without a `main`, named with no ref, is cloned at its own
/// default branch; the binding is then on that branch by its name, for the
/// run, for a refresh and for the next run.
#[tokio::test]
async fn a_url_naming_no_ref_is_cloned_at_the_repositorys_own_default_branch() {
    let fx = fixture().await;
    git(&fx.bare, &["branch", "-m", "main", "team/trunk"]);
    let github = fx.credential("github", CredentialStatus::Active).await;
    let named = || {
        fx.resolve(
            json!([{ "url": URL }]),
            ServerChoice::Bindings(vec![github]),
        )
    };

    let entries = named()
        .await
        .unwrap_or_else(|e| panic!("a repository without a main was refused: {e:?}"));

    let binding = fx.bindings.get(&entries[0].binding_id);
    assert_eq!(binding.git_ref, GitRef::Branch("team/trunk".to_string()));
    assert_eq!(binding.remote_default_branch.as_deref(), Some("team/trunk"));
    assert_eq!(binding.status, GitRepoStatus::Ready);
    assert_eq!(
        binding.last_commit_sha.as_deref(),
        Some(git(&fx.bare, &["rev-parse", "refs/heads/team/trunk"]).as_str())
    );
    let tree = fx.workspace.join("repo");
    assert_eq!(
        git(&tree, &["symbolic-ref", "--short", "HEAD"]),
        "team/trunk"
    );

    fx.service
        .refresh_repo(&binding.id, &fx.tenant, PERSON)
        .await
        .unwrap_or_else(|e| panic!("the refresh failed: {e:?}"));
    let again = named()
        .await
        .unwrap_or_else(|e| panic!("the next run was refused: {e:?}"));
    assert_eq!(again[0].binding_id, binding.id);
    assert_eq!(fx.bindings.all().len(), 1, "a second binding was made");

    let prepared = fx
        .service
        .prepare_for_run(&fx.tenant, Some(PERSON), uuid::Uuid::new_v4(), &entries)
        .await
        .unwrap_or_else(|e| panic!("the binding was not prepared for the run: {e:?}"));
    assert_eq!(prepared[0].git_ref.as_deref(), Some("team/trunk"));
}

/// A binding on a `main` that is known not to be the repository's default
/// branch does not stand for "no ref named"; the one on the default branch
/// does. A run that names `main` still gets `main`.
#[tokio::test]
async fn a_url_naming_no_ref_reuses_the_binding_on_the_default_branch_alone() {
    let fx = fixture().await;
    let github = fx.credential("github", CredentialStatus::Active).await;
    let on_main = fx.existing_binding(URL, "main", "repo-main").await;
    let on_trunk = fx.existing_binding(URL, "trunk", "repo").await;
    for id in [on_main, on_trunk] {
        let mut binding = fx.bindings.get(&id);
        binding.keep_default_branch(Some("trunk".to_string()));
        fx.bindings.save(&binding).await.unwrap();
    }

    for (entry, wanted) in [
        (json!({ "url": URL }), on_trunk),
        (json!({ "url": URL, "ref": "main" }), on_main),
    ] {
        let entries = fx
            .resolve(json!([entry]), ServerChoice::Bindings(vec![github]))
            .await
            .unwrap_or_else(|e| panic!("{entry}: {e:?}"));
        assert_eq!(entries[0].binding_id, wanted, "{entry}");
    }
    assert_eq!(fx.runner.steps(), 0, "a git step ran for a reused binding");
}

#[tokio::test]
async fn a_url_naming_no_ref_of_a_repository_without_a_default_branch_is_refused() {
    let fx = fixture().await;
    git(&fx.bare, &["symbolic-ref", "HEAD", "refs/heads/gone"]);
    let github = fx.credential("github", CredentialStatus::Active).await;

    let sentence = refusal(
        fx.resolve(
            json!([{ "url": URL }]),
            ServerChoice::Bindings(vec![github]),
        )
        .await,
    );

    assert!(
        sentence
            .contains("the repository names no default branch; name a branch, a tag or a commit"),
        "{sentence}"
    );
}

/// A second commit on the bare repository's main, so a shallow clone and a
/// full one differ. Answers the new head.
fn second_commit(bare: &Path) -> String {
    let work = tempfile::tempdir().unwrap();
    git(work.path(), &["clone", bare.to_str().unwrap(), "w"]);
    let w = work.path().join("w");
    std::fs::write(w.join("README.md"), "first line\nsecond line\n").unwrap();
    git(&w, &["commit", "-am", "second"]);
    git(&w, &["push", "origin", "main"]);
    git(bare, &["rev-parse", "refs/heads/main"])
}

/// The clone step's command lines, joined.
fn clone_commands(fx: &Fixture) -> String {
    fx.runner
        .seen
        .lock()
        .unwrap()
        .iter()
        .flat_map(|c| c.command.iter().cloned())
        .collect::<Vec<_>>()
        .join("\n")
}

/// AEGIS ADR-157 Updates, L1: a delivery's ancestor gate reads the
/// repository's history, so an entry may ask for all of it.
#[tokio::test]
async fn a_url_asking_for_full_history_is_bound_unshallow_and_cloned_with_every_commit() {
    let fx = fixture().await;
    let head = second_commit(&fx.bare);
    let github = fx.credential("github", CredentialStatus::Active).await;

    fx.resolve(
        json!([{ "url": URL, "history": "full" }]),
        ServerChoice::Bindings(vec![github]),
    )
    .await
    .unwrap_or_else(|e| panic!("the URL asking for full history was refused: {e:?}"));

    let made = fx.bindings.all();
    assert_eq!(made.len(), 1, "not exactly one binding was made: {made:?}");
    assert!(!made[0].shallow, "the binding for full history is shallow");
    assert_eq!(made[0].last_commit_sha.as_deref(), Some(head.as_str()));
    assert!(
        !clone_commands(&fx).contains("--depth"),
        "the clone for full history was shallow: {}",
        clone_commands(&fx)
    );
    let tree = fx._dirs.path().join("ws").join("repo");
    assert_eq!(
        git(&tree, &["rev-list", "--count", "HEAD"]),
        "2",
        "the clone does not hold every commit"
    );
}

/// A regression test: an entry naming no history is cloned shallow, as
/// every clone was.
#[tokio::test]
async fn a_url_naming_no_history_is_cloned_shallow() {
    let fx = fixture().await;
    second_commit(&fx.bare);
    let github = fx.credential("github", CredentialStatus::Active).await;

    fx.resolve(
        json!([{ "url": URL }]),
        ServerChoice::Bindings(vec![github]),
    )
    .await
    .unwrap_or_else(|e| panic!("the URL was refused: {e:?}"));

    assert!(fx.bindings.all()[0].shallow, "the binding is not shallow");
    assert!(
        clone_commands(&fx).contains("--depth=1"),
        "the clone was not shallow: {}",
        clone_commands(&fx)
    );
    let tree = fx._dirs.path().join("ws").join("repo");
    assert_eq!(git(&tree, &["rev-list", "--count", "HEAD"]), "1");
}

/// A shallow binding of the same URL and ref cannot answer an ancestor
/// question, so an entry asking for full history makes its own.
#[tokio::test]
async fn a_shallow_binding_of_that_url_and_ref_is_not_reused_for_full_history() {
    let fx = fixture().await;
    let github = fx.credential("github", CredentialStatus::Active).await;
    let shallow = fx
        .existing_binding("https://github.com/org/repo", "main", "repo")
        .await;

    let entries = fx
        .resolve(
            json!([{ "url": URL, "history": "full" }]),
            ServerChoice::Bindings(vec![github]),
        )
        .await
        .unwrap_or_else(|e| panic!("the URL asking for full history was refused: {e:?}"));

    assert_ne!(
        entries[0].binding_id, shallow,
        "the shallow binding was reused for full history"
    );
    assert_eq!(
        fx.bindings.all().len(),
        2,
        "no binding was made beside the shallow one"
    );
}

#[tokio::test]
async fn a_url_is_refused_when_the_person_has_no_active_github_credential() {
    let fx = fixture().await;
    fx.credential("gitlab", CredentialStatus::Active).await;
    let revoked = fx.credential("github", CredentialStatus::Revoked).await;

    let sentence = refusal(
        fx.resolve(
            json!([{ "url": URL }]),
            ServerChoice::Bindings(vec![revoked]),
        )
        .await,
    );

    assert_eq!(sentence, "no active GitHub credential of yours");
    assert!(fx.bindings.all().is_empty(), "a binding was made");
    assert_eq!(fx.runner.steps(), 0, "a git step ran");
}

#[tokio::test]
async fn a_url_is_refused_when_the_person_has_two_active_github_credentials() {
    let fx = fixture().await;
    let first = fx.credential("github", CredentialStatus::Active).await;
    let second = fx.credential("github", CredentialStatus::Active).await;

    let sentence = refusal(
        fx.resolve(
            json!([{ "url": URL }]),
            ServerChoice::Bindings(vec![first, second]),
        )
        .await,
    );

    assert_eq!(
        sentence,
        "you have 2 active GitHub credentials, so which one reaches this repository is not known; link the repository with the one to use, then name its binding_id"
    );
    assert!(fx.bindings.all().is_empty(), "a binding was made");
    assert_eq!(fx.runner.steps(), 0, "a git step ran");
}

#[tokio::test]
async fn a_url_the_clone_cannot_reach_is_refused_with_the_clones_sentence_and_keeps_its_binding_failed_with_it(
) {
    let fx = fixture().await;
    let github = fx.credential("github", CredentialStatus::Active).await;

    let sentence = refusal(
        fx.resolve(
            json!([{ "url": MISSING_URL }]),
            ServerChoice::Bindings(vec![github]),
        )
        .await,
    );

    assert!(
        sentence.starts_with("git: ") && sentence.contains("missing.git"),
        "the refusal is not the clone's own sentence: {sentence}"
    );
    assert!(
        !sentence.contains(TOKEN),
        "the refusal holds the credential: {sentence}"
    );
    // The clone outlives its caller, so its failure is kept where anyone
    // can read it: the binding, Failed with the clone's own sentence, its
    // volume kept (ITEM-758: a failure handed only to a caller that had
    // gone was lost with its binding).
    let all = fx.bindings.all();
    assert_eq!(
        all.len(),
        1,
        "the binding the failed clone was made for was not kept: {all:?}"
    );
    assert_eq!(
        all[0].status,
        GitRepoStatus::Failed {
            error: sentence.clone()
        },
        "the binding does not hold the clone's failure and its reason"
    );
    assert!(
        fx.volume_repo
            .find_by_id(all[0].volume_id)
            .await
            .unwrap()
            .is_some(),
        "the failed binding's volume was removed"
    );
    assert_eq!(
        fx.runner.steps(),
        1,
        "a step ran beside the one clone (no run's container may start)"
    );
}

#[tokio::test]
async fn a_run_naming_a_binding_whose_clone_failed_is_refused_with_the_failures_reason() {
    let fx = fixture().await;
    let github = fx.credential("github", CredentialStatus::Active).await;
    let sentence = refusal(
        fx.resolve(
            json!([{ "url": MISSING_URL }]),
            ServerChoice::Bindings(vec![github]),
        )
        .await,
    );
    let failed = fx.bindings.all()[0].id;

    let refused = refusal(
        fx.service
            .prepare_for_run(
                &fx.tenant,
                Some(PERSON),
                uuid::Uuid::new_v4(),
                &[RunRepository {
                    binding_id: failed,
                    branch: None,
                    author: None,
                    label: None,
                    git_ref: None,
                    started_from: None,
                    tree_reset: None,
                    purge: None,
                    test_globs: None,
                    tests: None,
                }],
            )
            .await,
    );

    assert!(
        refused.contains("its clone failed") && refused.contains(&sentence),
        "the refusal does not say the clone failed and why: {refused}"
    );
}

#[tokio::test]
async fn a_url_whose_clone_failed_is_cloned_again_on_its_binding_by_the_next_run() {
    let fx = fixture().await;
    let github = fx.credential("github", CredentialStatus::Active).await;
    refusal(
        fx.resolve(
            json!([{ "url": MISSING_URL }]),
            ServerChoice::Bindings(vec![github]),
        )
        .await,
    );
    let failed = fx.bindings.all()[0].id;
    // The repository is there now.
    let missing = fx.bare.parent().unwrap().join("missing.git");
    git(
        fx.bare.parent().unwrap(),
        &[
            "clone",
            "--bare",
            "--quiet",
            fx.bare.to_str().unwrap(),
            missing.to_str().unwrap(),
        ],
    );

    let entries = fx
        .resolve(
            json!([{ "url": MISSING_URL }]),
            ServerChoice::Bindings(vec![github]),
        )
        .await
        .unwrap_or_else(|e| panic!("the next run's URL was not resolved: {e:?}"));

    assert_eq!(
        entries[0].binding_id, failed,
        "the next run was not given the failed clone's own binding"
    );
    let all = fx.bindings.all();
    assert_eq!(all.len(), 1, "a second binding was made: {all:?}");
    assert_eq!(
        all[0].status,
        GitRepoStatus::Ready,
        "the failed clone was not cloned again"
    );
}

#[tokio::test]
async fn a_binding_whose_clone_failed_frees_its_volume_when_its_owner_deletes_it() {
    let fx = fixture().await;
    let github = fx.credential("github", CredentialStatus::Active).await;
    refusal(
        fx.resolve(
            json!([{ "url": MISSING_URL }]),
            ServerChoice::Bindings(vec![github]),
        )
        .await,
    );
    let failed = fx.bindings.all()[0].clone();
    assert!(
        matches!(failed.status, GitRepoStatus::Failed { .. }),
        "the clone did not fail: {:?}",
        failed.status
    );

    // A failed clone that is never retried leaks no storage: deleting its
    // binding, as its owner may, removes the volume the binding kept.
    fx.service
        .delete_binding(&failed.id, &fx.tenant, PERSON)
        .await
        .unwrap_or_else(|e| panic!("the Failed binding could not be deleted: {e:?}"));

    assert!(
        fx.bindings.all().is_empty(),
        "the Failed binding was not deleted: {:?}",
        fx.bindings.all()
    );
    assert!(
        fx.volume_repo
            .find_by_id(failed.volume_id)
            .await
            .unwrap()
            .is_none(),
        "the Failed binding's volume was left behind"
    );
}

#[tokio::test]
async fn a_url_whose_clone_failed_again_keeps_its_binding_failed_with_the_new_reason() {
    let fx = fixture().await;
    let github = fx.credential("github", CredentialStatus::Active).await;
    for _ in 0..2 {
        refusal(
            fx.resolve(
                json!([{ "url": MISSING_URL }]),
                ServerChoice::Bindings(vec![github]),
            )
            .await,
        );
    }

    let all = fx.bindings.all();
    assert_eq!(all.len(), 1, "the retry made a binding of its own: {all:?}");
    assert!(
        matches!(&all[0].status, GitRepoStatus::Failed { error } if error.contains("missing.git")),
        "the binding does not hold the retry's failure: {:?}",
        all[0].status
    );
    assert_eq!(fx.runner.steps(), 2, "the second run did not clone again");
}

// ===========================================================================
// A clone the request or the process gives up on
// ===========================================================================

/// A binding of the person's of `URL` on main, with no credential, its
/// clone (or, with `refreshing`, its refresh) started by a process and its
/// last change two hours ago: past every git step's timeout, so no live
/// process is running it.
async fn interrupted_binding(fx: &Fixture, refreshing: bool) -> GitRepoBindingId {
    interrupted_binding_in(fx, &fx.tenant, refreshing).await
}

/// [`interrupted_binding`], in the workspace `tenant`.
async fn interrupted_binding_in(
    fx: &Fixture,
    tenant: &TenantId,
    refreshing: bool,
) -> GitRepoBindingId {
    let volume = Volume::new(
        "git-repo".to_string(),
        tenant.clone(),
        StorageClass::persistent(),
        VolumeBackend::SeaweedFS {
            filer_endpoint: FilerEndpoint::new("http://filer:8888").unwrap(),
            remote_path: "/aegis/seaweedfs/repo".to_string(),
        },
        64 * 1024 * 1024,
        VolumeOwnership::persistent(PERSON),
    )
    .unwrap();
    fx.volume_repo.save(&volume).await.unwrap();
    let mut binding = GitRepoBinding::new(
        tenant.clone(),
        None,
        URL.to_string(),
        GitRef::Branch("main".to_string()),
        None,
        volume.id,
        "repo".to_string(),
        CloneStrategy::EphemeralCli {
            reason: "SeaweedFS volume requires FUSE-mounted container".to_string(),
        },
        false,
        None,
        None,
        None,
    );
    binding.start_clone();
    if refreshing {
        binding.complete_clone("0".repeat(40), 0, None);
        binding.start_refresh();
    }
    let _ = binding.take_events();
    fx.bindings.save(&binding).await.unwrap();
    fx.bindings.age(&binding.id, chrono::Duration::hours(2));
    binding.id
}

#[tokio::test(start_paused = true)]
async fn a_git_step_that_never_ends_fails_its_clone_at_the_step_timeout() {
    let fx = fixture().await;
    let github = fx.credential("github", CredentialStatus::Active).await;
    fx.runner.set_mode(StepMode::Hang);

    let ended = tokio::time::timeout(
        Duration::from_secs(6 * 3600),
        fx.resolve(
            json!([{ "url": URL }]),
            ServerChoice::Bindings(vec![github]),
        ),
    )
    .await;

    let Ok(result) = ended else {
        panic!(
            "a git step that never ends held its clone for six hours, its binding {:?}",
            fx.bindings
                .all()
                .iter()
                .map(|b| b.status.clone())
                .collect::<Vec<_>>()
        );
    };
    let sentence = refusal(result);
    assert!(
        sentence.contains("timed out"),
        "the refusal does not say the git step timed out: {sentence}"
    );
    let all = fx.bindings.all();
    assert!(
        all.len() == 1
            && matches!(&all[0].status, GitRepoStatus::Failed { error } if error.contains("timed out")),
        "the binding of the clone that timed out is not Failed with the reason: {all:?}"
    );
}

#[tokio::test]
async fn a_caller_that_gives_up_leaves_its_clone_to_finish() {
    let fx = fixture().await;
    let github = fx.credential("github", CredentialStatus::Active).await;
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    fx.runner
        .set_mode(StepMode::Gated(started.clone(), release.clone()));

    tokio::select! {
        result = fx.resolve(json!([{ "url": URL }]), ServerChoice::Bindings(vec![github])) => {
            panic!("the resolution ended before its clone step started: {result:?}")
        }
        _ = started.notified() => {}
    }
    // The caller gave up mid-clone: its request is gone. The step goes on.
    release.add_permits(1);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let all = fx.bindings.all();
        if all.len() == 1 && all[0].status == GitRepoStatus::Ready {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the clone its caller gave up on did not finish: {:?}",
            all.iter().map(|b| b.status.clone()).collect::<Vec<_>>()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn a_clone_its_process_died_in_is_retried_and_becomes_ready() {
    let fx = fixture().await;
    let id = interrupted_binding(&fx, false).await;
    // What the dead process's clone left on the volume.
    std::fs::create_dir_all(fx.workspace.join("repo").join(".git")).unwrap();
    std::fs::write(fx.workspace.join("repo").join("partial"), "half").unwrap();

    fx.service
        .reconcile_interrupted()
        .await
        .unwrap_or_else(|e| panic!("the reconciliation failed: {e:?}"));

    let binding = fx.bindings.get(&id);
    assert_eq!(
        binding.status,
        GitRepoStatus::Ready,
        "the interrupted clone was not retried to Ready"
    );
    assert_eq!(
        binding.last_commit_sha.as_deref(),
        Some(git(&fx.bare, &["rev-parse", "refs/heads/main"]).as_str()),
        "the retried clone is not the repository's main"
    );
    assert!(
        !fx.workspace.join("repo").join("partial").exists(),
        "the retried clone kept what the interrupted one left"
    );
}

#[tokio::test]
async fn a_clone_interrupted_again_after_its_retry_is_failed_with_the_reason() {
    let fx = fixture().await;
    let id = interrupted_binding(&fx, false).await;
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    fx.runner
        .set_mode(StepMode::Gated(started.clone(), release.clone()));

    // The retry's process dies mid-clone too.
    tokio::select! {
        result = fx.service.reconcile_interrupted() => {
            panic!("the reconciliation ended before its retry's step started: {result:?}")
        }
        _ = started.notified() => {}
    }
    fx.bindings.age(&id, chrono::Duration::hours(2));
    fx.runner.set_mode(StepMode::Run);

    fx.service
        .reconcile_interrupted()
        .await
        .unwrap_or_else(|e| panic!("the reconciliation failed: {e:?}"));

    match fx.bindings.get(&id).status {
        GitRepoStatus::Failed { error } => assert!(
            error.contains("interrupted"),
            "the Failed binding does not say its clone was interrupted: {error}"
        ),
        other => panic!("a clone interrupted twice is {other:?}, not Failed"),
    }
    assert_eq!(fx.runner.steps(), 1, "the clone was retried more than once");
}

#[tokio::test]
async fn a_refresh_its_process_died_in_is_retried_and_becomes_ready() {
    let fx = fixture().await;
    let github = fx.credential("github", CredentialStatus::Active).await;
    let entries = fx
        .resolve(
            json!([{ "url": URL }]),
            ServerChoice::Bindings(vec![github]),
        )
        .await
        .unwrap_or_else(|e| panic!("the URL was refused: {e:?}"));
    let id = entries[0].binding_id;
    let mut binding = fx.bindings.get(&id);
    binding.start_refresh();
    let _ = binding.take_events();
    fx.bindings.save(&binding).await.unwrap();
    fx.bindings.age(&id, chrono::Duration::hours(2));
    let head = second_commit(&fx.bare);

    fx.service
        .reconcile_interrupted()
        .await
        .unwrap_or_else(|e| panic!("the reconciliation failed: {e:?}"));

    let binding = fx.bindings.get(&id);
    assert_eq!(
        binding.status,
        GitRepoStatus::Ready,
        "the interrupted refresh was not retried to Ready"
    );
    assert_eq!(
        binding.last_commit_sha.as_deref(),
        Some(head.as_str()),
        "the retried refresh did not fetch the repository's main"
    );
}

#[tokio::test]
async fn interrupted_clones_of_two_workspaces_are_retried_side_by_side() {
    let fx = fixture().await;
    let another = TenantId::new("another").unwrap();
    for _ in 0..2 {
        interrupted_binding(&fx, false).await;
    }
    let of_another = interrupted_binding_in(&fx, &another, false).await;
    fx.runner.set_mode(StepMode::Hang);

    let two_steps = async {
        while fx.runner.steps() < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Time for a third one, which would be the first workspace's second.
        tokio::time::sleep(Duration::from_millis(300)).await;
    };
    tokio::select! {
        result = fx.service.reconcile_interrupted() => {
            panic!("the reconciliation ended though no step did: {result:?}")
        }
        waited = tokio::time::timeout(Duration::from_secs(10), two_steps) => {
            waited.expect("a clone that does not end holds up another workspace's")
        }
    }
    assert_eq!(fx.runner.steps(), 2, "one at a time for each workspace");
    let taken = fx.bindings.interruptions.lock().unwrap();
    assert_eq!(taken.len(), 2);
    assert!(taken.contains_key(&of_another));
}

#[tokio::test]
async fn a_clone_inside_its_step_timeout_is_left_to_the_process_running_it() {
    let fx = fixture().await;
    let id = interrupted_binding(&fx, false).await;
    fx.bindings.age(&id, chrono::Duration::minutes(5));

    fx.service
        .reconcile_interrupted()
        .await
        .unwrap_or_else(|e| panic!("the reconciliation failed: {e:?}"));

    assert_eq!(
        fx.bindings.get(&id).status,
        GitRepoStatus::Cloning,
        "a clone another process may still be running was taken from it"
    );
    assert_eq!(fx.runner.steps(), 0, "a step ran");
}

/// A removal asked for while a clone or a refresh runs is answered busy and
/// changes nothing; asked for again once that has ended, it removes the
/// binding and its volume.
#[tokio::test]
async fn a_repository_is_not_removed_while_a_clone_or_refresh_of_it_runs() {
    for refreshing in [false, true] {
        let fx = fixture().await;
        let github = fx.credential("github", CredentialStatus::Active).await;
        let entries = fx
            .resolve(
                json!([{ "url": URL }]),
                ServerChoice::Bindings(vec![github]),
            )
            .await
            .unwrap_or_else(|e| panic!("the URL was refused: {e:?}"));
        let id = entries[0].binding_id;
        let volume_id = fx.bindings.get(&id).volume_id;

        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        fx.runner
            .set_mode(StepMode::Gated(started.clone(), release.clone()));
        let service = fx.service.clone();
        let tenant = fx.tenant.clone();
        let step = tokio::spawn(async move {
            if refreshing {
                service.refresh_repo(&id, &tenant, PERSON).await
            } else {
                service.clone_repo(&id).await
            }
        });
        started.notified().await;

        let answer = fx.service.delete_binding(&id, &fx.tenant, PERSON).await;
        assert!(
            matches!(answer, Err(GitRepoError::BindingBusy(_))),
            "refreshing {refreshing}: {answer:?}"
        );
        let volume = fx.volume_repo.find_by_id(volume_id).await.unwrap();
        assert_eq!(
            volume.map(|v| v.status),
            Some(VolumeStatus::Available),
            "refreshing {refreshing}"
        );

        release.add_permits(8);
        step.await
            .unwrap()
            .unwrap_or_else(|e| panic!("refreshing {refreshing}: {e:?}"));
        assert_eq!(fx.bindings.get(&id).status, GitRepoStatus::Ready);
        fx.service
            .delete_binding(&id, &fx.tenant, PERSON)
            .await
            .unwrap_or_else(|e| panic!("refreshing {refreshing}: {e:?}"));
        assert!(fx.bindings.all().is_empty());
        let volume = fx.volume_repo.find_by_id(volume_id).await.unwrap();
        assert!(volume.is_none(), "refreshing {refreshing}: {volume:?}");
    }
}

/// A delete of a repository's volume, asked for while a clone or a refresh
/// runs, is answered busy in the words of a removal and changes nothing;
/// asked for again once that has ended, it deletes the volume.
#[tokio::test]
async fn a_repositorys_volume_is_not_deleted_while_a_clone_or_refresh_of_it_runs() {
    for refreshing in [false, true] {
        let fx = fixture().await;
        let github = fx.credential("github", CredentialStatus::Active).await;
        let entries = fx
            .resolve(
                json!([{ "url": URL }]),
                ServerChoice::Bindings(vec![github]),
            )
            .await
            .unwrap_or_else(|e| panic!("the URL was refused: {e:?}"));
        let id = entries[0].binding_id;
        let volume_id = fx.bindings.get(&id).volume_id;

        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        fx.runner
            .set_mode(StepMode::Gated(started.clone(), release.clone()));
        let service = fx.service.clone();
        let tenant = fx.tenant.clone();
        let step = tokio::spawn(async move {
            if refreshing {
                service.refresh_repo(&id, &tenant, PERSON).await
            } else {
                service.clone_repo(&id).await
            }
        });
        started.notified().await;

        let others = fx.people.delete_volume(&volume_id, "another-person").await;
        assert!(
            matches!(others, Err(UserVolumeError::Unauthorized)),
            "refreshing {refreshing}: {others:?}"
        );
        let volumes = fx.people.delete_volume(&volume_id, PERSON).await;
        let removal = fx.service.delete_binding(&id, &fx.tenant, PERSON).await;
        assert!(
            matches!(volumes, Err(UserVolumeError::RepositoryBusy(_))),
            "refreshing {refreshing}: {volumes:?}"
        );
        assert_eq!(
            volumes.unwrap_err().to_string(),
            removal.unwrap_err().to_string(),
            "refreshing {refreshing}"
        );
        let volume = fx.volume_repo.find_by_id(volume_id).await.unwrap();
        assert_eq!(
            volume.map(|v| v.status),
            Some(VolumeStatus::Available),
            "refreshing {refreshing}"
        );

        release.add_permits(8);
        step.await
            .unwrap()
            .unwrap_or_else(|e| panic!("refreshing {refreshing}: {e:?}"));
        assert_eq!(fx.bindings.get(&id).status, GitRepoStatus::Ready);
        let deletion = fx
            .people
            .delete_volume(&volume_id, PERSON)
            .await
            .unwrap_or_else(|e| panic!("refreshing {refreshing}: {e:?}"));
        assert_eq!(deletion, VolumeDeletion::Deleted);
        let volume = fx.volume_repo.find_by_id(volume_id).await.unwrap();
        assert!(volume.is_none(), "refreshing {refreshing}: {volume:?}");
    }
}

/// A clone or a refresh that finds its volume in deletion, or deleted, runs
/// no git step and leaves the binding Failed.
#[tokio::test]
async fn a_clone_or_refresh_does_not_start_on_a_volume_in_deletion() {
    for refreshing in [false, true] {
        for status in [VolumeStatus::Deleting, VolumeStatus::Deleted] {
            let fx = fixture().await;
            let id = interrupted_binding(&fx, refreshing).await;
            let volume_id = fx.bindings.get(&id).volume_id;
            let mut volume = fx
                .volume_repo
                .find_by_id(volume_id)
                .await
                .unwrap()
                .expect("the volume");
            volume.status = status;
            fx.volume_repo.save(&volume).await.unwrap();

            fx.service
                .reconcile_interrupted()
                .await
                .unwrap_or_else(|e| panic!("the reconciliation failed: {e:?}"));

            let case = format!("refreshing {refreshing}, {status:?}");
            assert_eq!(fx.runner.steps(), 0, "{case}: a step ran");
            let binding = fx.bindings.get(&id);
            assert!(
                matches!(binding.status, GitRepoStatus::Failed { .. }),
                "{case}: {:?}",
                binding.status
            );
        }
    }
}

// ===========================================================================
// The workflow start: resolved, then prepared
// ===========================================================================

const MADE: &str = "8a1d2c3b-4e5f-4a6b-9c7d-0e1f2a3b4c5d";

fn manifest(name: &str) -> String {
    format!(
        r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: {name}
  version: "1.0.0"
spec:
  initial_state: START
  repositories: 1
  states:
    START:
      kind: Action
      action: update_blackboard
      args:
        note: "echo ok"
      transitions:
        - condition: always
          target: END
    END:
      kind: Action
      action: update_blackboard
      args:
        note: "echo done"
      transitions: []
"#
    )
}

#[derive(Default)]
struct RecordingEngine {
    repositories: Mutex<Vec<Option<Value>>>,
}

#[async_trait]
impl WorkflowEnginePort for RecordingEngine {
    async fn register_workflow(&self, _def: &TemporalWorkflowDefinition) -> anyhow::Result<()> {
        Ok(())
    }

    async fn start_workflow(&self, params: StartWorkflowParams<'_>) -> anyhow::Result<String> {
        self.repositories
            .lock()
            .unwrap()
            .push(params.repositories.clone());
        Ok("recorded-run-id".to_string())
    }
}

/// Resolves every URL to [`MADE`], or refuses it, and records the order of
/// what it was asked.
struct Resolving {
    refuse: Option<&'static str>,
    calls: Mutex<Vec<String>>,
    /// The GitHub choice each resolution was given (Zaru ADR-0071 D1 (d)).
    github: Mutex<Vec<ServerChoice>>,
}

#[async_trait]
impl RunRepositories for Resolving {
    async fn resolve_requested(
        &self,
        _tenant_id: &TenantId,
        _person: Option<&str>,
        _tier: ZaruTier,
        github: &ServerChoice,
        requested: Vec<RequestedRepository>,
    ) -> Result<Vec<RunRepository>, RunRepositoryError> {
        self.calls.lock().unwrap().push("resolve".to_string());
        self.github.lock().unwrap().push(github.clone());
        if let Some(sentence) = self.refuse {
            return Err(RunRepositoryError::Refused(sentence.to_string()));
        }
        Ok(requested
            .into_iter()
            .map(|entry| match entry {
                RequestedRepository::Binding(entry) => entry,
                RequestedRepository::Url(by_url) => RunRepository {
                    binding_id: GitRepoBindingId(uuid::Uuid::parse_str(MADE).unwrap()),
                    branch: by_url.branch,
                    author: None,
                    label: None,
                    git_ref: None,
                    started_from: None,
                    tree_reset: None,
                    purge: None,
                    test_globs: None,
                    tests: None,
                },
            })
            .collect())
    }

    async fn prepare_for_run(
        &self,
        _tenant_id: &TenantId,
        _person: Option<&str>,
        _run: uuid::Uuid,
        entries: &[RunRepository],
    ) -> Result<Vec<RunRepository>, RunRepositoryError> {
        self.calls.lock().unwrap().push(format!(
            "prepare {}",
            serde_json::to_value(entries).unwrap()
        ));
        Ok(entries.to_vec())
    }

    async fn mounts_for_run(
        &self,
        _tenant_id: &TenantId,
        _person: Option<&str>,
        _run: uuid::Uuid,
        _entries: &[RunRepository],
    ) -> Result<Vec<RunMount>, RunRepositoryError> {
        Ok(Vec::new())
    }

    fn release_run(&self, _run: uuid::Uuid) {}

    fn take_prepared(&self, _run: uuid::Uuid) -> Vec<PreparedRepository> {
        Vec::new()
    }
}

async fn start_with(
    refuse: Option<&'static str>,
) -> (
    StandardStartWorkflowExecutionUseCase,
    Arc<RecordingEngine>,
    Arc<Resolving>,
) {
    let workflow = WorkflowParser::parse_yaml(&manifest("the-forge")).expect("the manifest parses");
    let tenant = TenantId::consumer();
    let workflows = Arc::new(InMemoryWorkflowRepository::new());
    workflows.save_for_tenant(&tenant, &workflow).await.unwrap();
    let engine = Arc::new(RecordingEngine::default());
    let use_case = StandardStartWorkflowExecutionUseCase::new(
        workflows,
        Arc::new(InMemoryWorkflowExecutionRepository::new()),
        Arc::new(tokio::sync::RwLock::new(Some(
            engine.clone() as Arc<dyn WorkflowEnginePort>
        ))),
        Arc::new(EventBus::new(8)),
    );
    use_case.set_run_contexts(Arc::new(TenantTier));
    let repositories = Arc::new(Resolving {
        refuse,
        calls: Mutex::new(Vec::new()),
        github: Mutex::new(Vec::new()),
    });
    use_case.set_repositories(repositories.clone());
    (use_case, engine, repositories)
}

fn request(input: Value) -> StartWorkflowExecutionRequest {
    StartWorkflowExecutionRequest {
        key_scopes: None,
        workload_initiator: None,
        seal_attestation: None,
        workflow_id: "the-forge".to_string(),
        input,
        blackboard: None,
        version: None,
        tenant_id: Some(TenantId::consumer()),
        security_context_name: None,
        intent: None,
    }
}

#[tokio::test]
async fn a_workflow_start_resolves_a_url_entry_before_its_repositories_are_prepared() {
    let (use_case, engine, repositories) = start_with(None).await;

    use_case
        .start_execution(request(json!({
            "task": "x",
            "repositories": [{ "url": URL, "ref": "main", "branch": "feature/x" }]
        })))
        .await
        .unwrap_or_else(|e| panic!("a start naming its repository by URL was refused: {e:#}"));

    assert_eq!(
        *repositories.calls.lock().unwrap(),
        vec![
            "resolve".to_string(),
            format!("prepare [{{\"binding_id\":\"{MADE}\",\"branch\":\"feature/x\"}}]"),
        ],
        "the URL was not resolved to its binding before the run was prepared"
    );
    assert_eq!(
        *engine.repositories.lock().unwrap(),
        vec![Some(json!([{ "binding_id": MADE, "branch": "feature/x" }]))],
        "the run did not start with the binding the URL resolved to"
    );
}

#[tokio::test]
async fn a_workflow_start_whose_url_is_refused_prepares_nothing_and_starts_nothing() {
    let (use_case, engine, repositories) =
        start_with(Some("no active GitHub credential of yours")).await;

    let refused = use_case
        .start_execution(request(json!({
            "task": "x",
            "repositories": [{ "url": URL }]
        })))
        .await
        .expect_err("a start whose URL was refused started");

    match refused.downcast_ref::<ExecutionError>() {
        Some(ExecutionError::Refused(sentence)) => {
            assert_eq!(sentence, "no active GitHub credential of yours")
        }
        _ => panic!("the start failed, not refused: {refused:#}"),
    }
    assert_eq!(
        *repositories.calls.lock().unwrap(),
        vec!["resolve".to_string()],
        "a repository was prepared after the URL was refused"
    );
    assert!(
        engine.repositories.lock().unwrap().is_empty(),
        "Temporal was started"
    );
}

// Zaru ADR-0071 D1 (d): the URL form only through the run's named GitHub
// binding, with this file's fixture.
#[path = "deny_by_default_orchestrator_2/repository.rs"]
mod deny_by_default_orchestrator_2;

// A workflow start whose repository is still to be cloned, with this file's
// fixture.
#[path = "repository_by_url/start_while_cloning.rs"]
mod start_while_cloning;

// A team's repository whose person has gone, with this file's fixture.
#[path = "team_repositories/left_behind.rs"]
mod left_behind;

// A repository in a team's workspace, with this file's fixture.
#[path = "team_repositories/use_in_a_team.rs"]
mod use_in_a_team;

/// Every tenant's own tier context, for a run no person started (AEGIS
/// ADR-169 D2), as these tests read it.
struct TenantTier;

#[async_trait::async_trait]
impl aegis_orchestrator_core::application::run_context::TenantRunContexts for TenantTier {
    async fn tenant_context(
        &self,
        _: &aegis_orchestrator_core::domain::tenant::TenantId,
    ) -> Result<String, String> {
        Ok("zaru-pro".to_string())
    }
}

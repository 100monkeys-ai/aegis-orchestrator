// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # `GitRepoService` Integration Tests (BC-7, ADR-081 Wave A2)
//!
//! Covers the A2 service-layer surface:
//!
//! | Scenario | Test |
//! |---|---|
//! | Tier-limit enforcement | `create_binding_rejects_over_tier_limit` |
//! | URL validator wired at service boundary | `create_binding_rejects_invalid_url` |
//! | Happy-path create succeeds | `create_binding_succeeds_under_tier_limit` |
//! | List only returns caller's bindings | `list_bindings_filters_by_owner` |
//! | `delete_binding` ownership gate | `delete_binding_refuses_non_owner` |
//! | `delete_binding` emits `BindingDeleted` | `delete_binding_emits_deleted_event` |
//! | `refresh_repo` A3 stub | `refresh_repo_returns_not_yet_implemented` |
//!
//! All tests use in-memory repositories and a mocked clone executor so
//! no external git server is required.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;

use aegis_orchestrator_core::application::credential_service::CredentialError;
use aegis_orchestrator_core::application::git_clone_executor::{
    EphemeralCliEngine, GitCloneExecutor,
};
use aegis_orchestrator_core::application::git_repo_service::{
    CreateGitRepoCommand, GitRepoError, GitRepoService, OAuthAccessTokens,
};
use aegis_orchestrator_core::application::person_tier::{PersonTierError, PersonTiers};
use aegis_orchestrator_core::application::user_volume_service::UserVolumeService;
use aegis_orchestrator_core::application::volume_manager::{VolumeDeletion, VolumeService};
use aegis_orchestrator_core::domain::credential::{
    CredentialBindingId, CredentialBindingRepository, CredentialGrant, CredentialMetadata,
    CredentialProvider, CredentialScope, CredentialStatus, CredentialType, GrantTarget,
    OAuthPendingState, UserCredentialBinding,
};
use aegis_orchestrator_core::domain::events::VolumeEvent;
use aegis_orchestrator_core::domain::fsal::{AegisFSAL, EventPublisher};
use aegis_orchestrator_core::domain::git_repo::{
    GitRepoBinding, GitRepoBindingId, GitRepoBindingRepository,
};
use aegis_orchestrator_core::domain::iam::ZaruTier;
use aegis_orchestrator_core::domain::repository::{RepositoryError, VolumeRepository};
use aegis_orchestrator_core::domain::runtime::InstanceId;
use aegis_orchestrator_core::domain::secrets::{
    DomainDynamicSecret, SecretPath, SecretStore, SecretsError, SensitiveString,
};
use aegis_orchestrator_core::domain::shared_kernel::{TenantId, VolumeId};
use aegis_orchestrator_core::domain::team::{
    Membership, MembershipRepository, Team, TeamId, TeamRepository, TeamSlug, TeamStatus,
};
use aegis_orchestrator_core::domain::tenancy::TenantTier;
use aegis_orchestrator_core::domain::volume::{
    AccessMode, StorageClass, Volume, VolumeBackend, VolumeMount, VolumeOwnership, VolumeStatus,
};
use aegis_orchestrator_core::infrastructure::event_bus::{DomainEvent, EventBus};
use aegis_orchestrator_core::infrastructure::repositories::InMemoryVolumeRepository;
use aegis_orchestrator_core::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};

// ===========================================================================
// In-memory GitRepoBindingRepository
// ===========================================================================

/// What becomes of a binding that is saved.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
enum Save {
    #[default]
    Kept,
    /// It is not stored, and the save errs.
    Refused,
    /// It is stored, and the save errs all the same.
    AnswerLost,
}

#[derive(Default)]
struct InMemoryGitRepoBindingRepository {
    bindings: RwLock<HashMap<GitRepoBindingId, GitRepoBinding>>,
    saving: Mutex<Save>,
    /// Whether a look-up by a webhook's secret fails.
    lookup_fails: std::sync::atomic::AtomicBool,
    /// While set, a delete errs and the binding stays.
    refuse_delete: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl GitRepoBindingRepository for InMemoryGitRepoBindingRepository {
    async fn save(&self, binding: &GitRepoBinding) -> Result<(), RepositoryError> {
        let saving = *self.saving.lock().unwrap();
        if saving != Save::Refused {
            let mut map = self.bindings.write().unwrap();
            map.insert(binding.id, binding.clone());
        }
        if saving != Save::Kept {
            return Err(RepositoryError::Database(
                "the repository store is down".to_string(),
            ));
        }
        Ok(())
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
        // Tenant-scoped per ADR-081 A1; owner filtering happens at the
        // service layer by cross-referencing the volume repo.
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
        if self.lookup_fails.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(RepositoryError::Database(
                "the repository store is down".to_string(),
            ));
        }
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
        tenant_id: &TenantId,
        _owner: &str,
    ) -> Result<u32, RepositoryError> {
        Ok(self
            .bindings
            .read()
            .unwrap()
            .values()
            .filter(|b| &b.tenant_id == tenant_id)
            .count() as u32)
    }
    async fn find_interrupted(
        &self,
        _changed_before: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<GitRepoBinding>, RepositoryError> {
        Ok(Vec::new())
    }
    async fn claim_interrupted(
        &self,
        _id: &GitRepoBindingId,
        _seen: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<u32>, RepositoryError> {
        Ok(None)
    }
    async fn renew_lease(&self, _id: &GitRepoBindingId) -> Result<bool, RepositoryError> {
        Ok(false)
    }
    async fn delete(&self, id: &GitRepoBindingId) -> Result<(), RepositoryError> {
        if self.refuse_delete.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(RepositoryError::Database("not reachable".to_string()));
        }
        self.bindings.write().unwrap().remove(id);
        Ok(())
    }
}

// ===========================================================================
// Mock VolumeService producing HostPath volumes (A2 executor target)
// ===========================================================================

struct MockVolumeService {
    repo: Arc<InMemoryVolumeRepository>,
    event_bus: Arc<EventBus>,
    /// Parent directory under which every created volume gets a
    /// dedicated subdir — lets clone tests resolve a real on-disk
    /// target.
    root: std::path::PathBuf,
    /// While set, a delete leaves the volume in `Deleting` and errs, as
    /// with a storage that does not remove the files.
    refuse_removal: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl VolumeService for MockVolumeService {
    async fn create_volume(
        &self,
        name: String,
        tenant_id: TenantId,
        storage_class: StorageClass,
        size_limit_mb: u64,
        ownership: VolumeOwnership,
    ) -> anyhow::Result<VolumeId> {
        let vid = VolumeId::new();
        let dir = self.root.join(vid.0.to_string());
        std::fs::create_dir_all(&dir)?;
        let vol = Volume {
            id: vid,
            name,
            tenant_id,
            storage_class,
            backend: VolumeBackend::HostPath { path: dir },
            size_limit_bytes: size_limit_mb * 1024 * 1024,
            status: VolumeStatus::Available,
            ownership,
            created_at: chrono::Utc::now(),
            attached_at: None,
            detached_at: None,
            expires_at: None,
            host_node_id: None,
        };
        self.repo.save(&vol).await?;
        Ok(vid)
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
        _mount_point: std::path::PathBuf,
        _access_mode: AccessMode,
    ) -> anyhow::Result<VolumeMount> {
        unimplemented!()
    }
    async fn detach_volume(
        &self,
        _volume_id: VolumeId,
        _instance_id: InstanceId,
    ) -> anyhow::Result<()> {
        unimplemented!()
    }
    async fn delete_volume(&self, volume_id: VolumeId) -> anyhow::Result<()> {
        if self
            .refuse_removal
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            let mut volume = self.get_volume(volume_id).await?;
            volume.status = VolumeStatus::Deleting;
            self.repo.save(&volume).await?;
            anyhow::bail!("the storage is down");
        }
        self.repo.delete(volume_id).await?;
        self.event_bus
            .publish_volume_event(VolumeEvent::VolumeDeleted {
                volume_id,
                deleted_at: chrono::Utc::now(),
            });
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

// ===========================================================================
// Noop FSAL publisher
// ===========================================================================

struct NoopPublisher;
#[async_trait]
impl EventPublisher for NoopPublisher {
    async fn publish_storage_event(
        &self,
        _e: aegis_orchestrator_core::domain::events::StorageEvent,
    ) {
    }
}

// ===========================================================================
// Fixture
// ===========================================================================

struct Fixture {
    service: Arc<GitRepoService>,
    event_bus: Arc<EventBus>,
    volume_repo: Arc<InMemoryVolumeRepository>,
    volumes: Arc<MockVolumeService>,
    repo: Arc<InMemoryGitRepoBindingRepository>,
    /// `repo`, as the store it is.
    bindings: Arc<InMemoryGitRepoBindingRepository>,
    _tmp: tempfile::TempDir,
}

fn stub_storage_provider() -> Arc<dyn aegis_orchestrator_core::domain::storage::StorageProvider> {
    use aegis_orchestrator_core::domain::storage::{
        DirEntry, FileAttributes, FileHandle, OpenMode, StorageError, StorageProvider,
    };
    struct Unused;
    #[async_trait]
    impl StorageProvider for Unused {
        async fn create_directory(&self, _path: &str) -> Result<(), StorageError> {
            Ok(())
        }
        async fn delete_directory(&self, _path: &str) -> Result<(), StorageError> {
            Ok(())
        }
        async fn set_quota(&self, _path: &str, _bytes: u64) -> Result<(), StorageError> {
            Ok(())
        }
        async fn get_usage(&self, _path: &str) -> Result<u64, StorageError> {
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

fn build_fixture() -> Fixture {
    build_fixture_with(Arc::new(TestSecretStore::new()), None, None, None)
}

/// The fixture with a credential-binding repository, an access-token
/// reader, the secret store the service reads credentials from and the
/// reader of a person's tier a webhook consults.
fn build_fixture_with(
    store: Arc<dyn SecretStore>,
    credentials: Option<Arc<Bindings>>,
    tokens: Option<Arc<dyn OAuthAccessTokens>>,
    tiers: Option<Arc<dyn PersonTiers>>,
) -> Fixture {
    build_fixture_with_teams(store, credentials, tokens, tiers, None)
}

/// [`build_fixture_with`], and the stores of teams and of their members the
/// service reads before it uses a repository in a team's workspace.
fn build_fixture_with_teams(
    store: Arc<dyn SecretStore>,
    credentials: Option<Arc<Bindings>>,
    tokens: Option<Arc<dyn OAuthAccessTokens>>,
    tiers: Option<Arc<dyn PersonTiers>>,
    teams: Option<(Arc<dyn TeamRepository>, Arc<dyn MembershipRepository>)>,
) -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let event_bus = Arc::new(EventBus::new(64));
    let volume_repo = Arc::new(InMemoryVolumeRepository::new());
    let mock_volume_service = Arc::new(MockVolumeService {
        repo: volume_repo.clone(),
        event_bus: event_bus.clone(),
        root: tmp.path().to_path_buf(),
        refuse_removal: std::sync::atomic::AtomicBool::new(false),
    });

    let user_volume_service = Arc::new(UserVolumeService::new(
        volume_repo.clone() as Arc<dyn VolumeRepository>,
        mock_volume_service.clone() as Arc<dyn VolumeService>,
        event_bus.clone(),
        aegis_orchestrator_core::domain::volume::StorageTierLimits::default(),
    ));

    let secrets_manager = Arc::new(SecretsManager::from_store(store, event_bus.clone()));

    let fsal = Arc::new(AegisFSAL::new(
        stub_storage_provider(),
        volume_repo.clone() as Arc<dyn VolumeRepository>,
        Arc::new(parking_lot::RwLock::new(HashMap::new())),
        Arc::new(NoopPublisher),
    ));

    let clone_executor = Arc::new(GitCloneExecutor::new(
        secrets_manager.clone(),
        fsal,
        None::<Arc<EphemeralCliEngine>>,
    ));

    let bindings = Arc::new(InMemoryGitRepoBindingRepository::default());
    let repo = bindings.clone();

    let mut service = GitRepoService::new(
        repo.clone() as Arc<dyn GitRepoBindingRepository>,
        user_volume_service,
        clone_executor,
        secrets_manager,
        event_bus.clone(),
    );
    if let Some(credentials) = credentials {
        service = service.with_credential_repo(credentials as Arc<dyn CredentialBindingRepository>);
    }
    if let Some(tokens) = tokens {
        service = service.with_access_tokens(tokens);
    }
    if let Some(tiers) = tiers {
        service = service.with_person_tiers(tiers);
    }
    if let Some((teams, memberships)) = teams {
        service = service.with_team_members(teams, memberships);
    }

    Fixture {
        // Shared, as the daemon builds it: a refresh runs in its own task.
        service: service.shared(),
        event_bus,
        volume_repo,
        volumes: mock_volume_service,
        repo,
        bindings,
        _tmp: tmp,
    }
}

fn captured_events(bus: &EventBus) -> Arc<Mutex<Vec<DomainEvent>>> {
    let captured = Arc::new(Mutex::new(Vec::<DomainEvent>::new()));
    let mut rx = bus.subscribe();
    let captured_clone = captured.clone();
    tokio::spawn(async move {
        while let Ok(event) = rx.recv().await {
            captured_clone.lock().unwrap().push(event);
        }
    });
    captured
}

// Note: we don't drive the background clone in these tests — they
// exercise create/list/delete / error paths only. The full clone flow
// is covered by `git_clone_executor_tests.rs` and
// `git_repo_api_tests.rs`.

// ===========================================================================
// Tests
// ===========================================================================

#[tokio::test]
async fn create_binding_succeeds_under_tier_limit() {
    let fx = build_fixture();
    let cmd = CreateGitRepoCommand::new(
        TenantId::consumer(),
        "user-1",
        ZaruTier::Pro,
        "https://github.com/octocat/Hello-World.git",
        "hello",
    );
    let binding = fx
        .service
        .create_binding(cmd)
        .await
        .expect("should succeed");
    assert_eq!(
        binding.repo_url.expose(),
        "https://github.com/octocat/Hello-World.git"
    );
    assert_eq!(binding.label, "hello");
}

#[tokio::test]
async fn create_binding_rejects_over_tier_limit() {
    let fx = build_fixture();
    // Free tier = 1 binding max.
    let first = fx
        .service
        .create_binding(CreateGitRepoCommand::new(
            TenantId::consumer(),
            "user-free",
            ZaruTier::Free,
            "https://github.com/a/b.git",
            "first",
        ))
        .await;
    assert!(first.is_ok());

    let second = fx
        .service
        .create_binding(CreateGitRepoCommand::new(
            TenantId::consumer(),
            "user-free",
            ZaruTier::Free,
            "https://github.com/a/c.git",
            "second",
        ))
        .await;
    assert!(
        matches!(second, Err(GitRepoError::TierLimitExceeded { max: 1 })),
        "got {second:?}"
    );
}

/// A secret store that encrypts nothing while it is `sealed`.
#[derive(Default)]
struct SealableStore {
    store: TestSecretStore,
    sealed: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl SecretStore for SealableStore {
    async fn read(
        &self,
        engine: &str,
        path: &str,
    ) -> Result<HashMap<String, SensitiveString>, SecretsError> {
        self.store.read(engine, path).await
    }
    async fn write(
        &self,
        engine: &str,
        path: &str,
        secret: HashMap<String, SensitiveString>,
    ) -> Result<(), SecretsError> {
        self.store.write(engine, path, secret).await
    }
    async fn generate_dynamic(
        &self,
        engine: &str,
        role: &str,
    ) -> Result<DomainDynamicSecret, SecretsError> {
        self.store.generate_dynamic(engine, role).await
    }
    async fn renew_lease(
        &self,
        lease_id: &str,
        increment: std::time::Duration,
    ) -> Result<std::time::Duration, SecretsError> {
        self.store.renew_lease(lease_id, increment).await
    }
    async fn revoke_lease(&self, lease_id: &str) -> Result<(), SecretsError> {
        self.store.revoke_lease(lease_id).await
    }
    async fn transit_sign(&self, key: &str, data: &[u8]) -> Result<String, SecretsError> {
        self.store.transit_sign(key, data).await
    }
    async fn transit_verify(
        &self,
        key: &str,
        data: &[u8],
        signature: &str,
    ) -> Result<bool, SecretsError> {
        self.store.transit_verify(key, data, signature).await
    }
    async fn transit_encrypt(&self, key: &str, plaintext: &[u8]) -> Result<String, SecretsError> {
        if self.sealed.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(SecretsError::TransitError("the vault is sealed".into()));
        }
        self.store.transit_encrypt(key, plaintext).await
    }
    async fn transit_decrypt(&self, key: &str, ciphertext: &str) -> Result<Vec<u8>, SecretsError> {
        self.store.transit_decrypt(key, ciphertext).await
    }
}

/// How many volumes `user-1` has, and how many bindings are stored.
async fn volumes_and_bindings(fx: &Fixture) -> (usize, usize) {
    let volumes = fx
        .volume_repo
        .find_by_owner(&TenantId::consumer(), "user-1")
        .await
        .unwrap();
    (volumes.len(), fx.bindings.bindings.read().unwrap().len())
}

/// A binding that cannot be stored leaves neither the volume made for it nor,
/// when only the store's answer was lost, itself: the same request sent again
/// works.
#[tokio::test]
async fn a_binding_that_is_not_stored_leaves_no_volume() {
    for saving in [Save::Refused, Save::AnswerLost] {
        let fx = build_fixture();
        let cmd = CreateGitRepoCommand::new(
            TenantId::consumer(),
            "user-1",
            ZaruTier::Pro,
            "https://git.example.invalid/o/r.git",
            "hello",
        );
        *fx.bindings.saving.lock().unwrap() = saving;
        let refused = fx.service.create_binding(cmd.clone()).await;
        assert!(
            matches!(refused, Err(GitRepoError::Repository(_))),
            "{saving:?}: {refused:?}"
        );
        assert_eq!(volumes_and_bindings(&fx).await, (0, 0), "{saving:?}");

        *fx.bindings.saving.lock().unwrap() = Save::Kept;
        let again = fx.service.create_binding(cmd).await;
        assert!(again.is_ok(), "{saving:?}, again: {again:?}");
        assert_eq!(volumes_and_bindings(&fx).await, (1, 1), "{saving:?}, again");
    }
}

/// A binding whose webhook secret cannot be encrypted leaves no volume: the
/// same request sent again works.
#[tokio::test]
async fn a_binding_whose_webhook_secret_is_not_encrypted_leaves_no_volume() {
    let store = Arc::new(SealableStore::default());
    let fx = build_fixture_with(store.clone(), None, None, None);
    let mut cmd = CreateGitRepoCommand::new(
        TenantId::consumer(),
        "user-1",
        ZaruTier::Pro,
        "https://git.example.invalid/o/r.git",
        "hooked",
    );
    cmd.auto_refresh = true;
    store
        .sealed
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let refused = fx.service.create_binding(cmd.clone()).await;
    assert!(
        matches!(refused, Err(GitRepoError::SecretResolutionFailed(_))),
        "{refused:?}"
    );
    assert_eq!(volumes_and_bindings(&fx).await, (0, 0));

    store
        .sealed
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let again = fx.service.create_binding(cmd).await;
    assert!(again.is_ok(), "again: {again:?}");
}

/// Free has no webhook refresh and no sparse checkout (ADR-081 SD6, DEC-81
/// clause 5; aegis-architecture ITEM-98): a create asking for either is
/// refused and makes nothing, and Pro has both.
#[tokio::test]
async fn a_free_binding_gets_neither_webhook_refresh_nor_sparse_checkout() {
    let fx = build_fixture();
    let mut webhook = CreateGitRepoCommand::new(
        TenantId::consumer(),
        "user-free",
        ZaruTier::Free,
        "https://github.com/a/b.git",
        "hooked",
    );
    webhook.auto_refresh = true;
    let refused = fx
        .service
        .create_binding(webhook.clone())
        .await
        .expect_err("a Free binding was given webhook refresh");
    assert!(refused.to_string().contains("webhook refresh"), "{refused}");

    let mut sparse = CreateGitRepoCommand::new(
        TenantId::consumer(),
        "user-free",
        ZaruTier::Free,
        "https://github.com/a/c.git",
        "sparse",
    );
    sparse.sparse_paths = Some(vec!["src".to_string()]);
    let refused = fx
        .service
        .create_binding(sparse.clone())
        .await
        .expect_err("a Free binding was given sparse checkout");
    assert!(refused.to_string().contains("sparse checkout"), "{refused}");

    // Nothing was made: the Free allowance of one binding is still unused.
    fx.service
        .create_binding(CreateGitRepoCommand::new(
            TenantId::consumer(),
            "user-free",
            ZaruTier::Free,
            "https://github.com/a/d.git",
            "plain",
        ))
        .await
        .expect("a plain Free binding");

    webhook.zaru_tier = ZaruTier::Pro;
    webhook.owner = "user-pro".to_string();
    fx.service
        .create_binding(webhook)
        .await
        .expect("Pro has webhook refresh");
    sparse.zaru_tier = ZaruTier::Pro;
    sparse.owner = "user-pro".to_string();
    fx.service
        .create_binding(sparse)
        .await
        .expect("Pro has sparse checkout");
}

#[tokio::test]
async fn create_binding_rejects_invalid_url() {
    let fx = build_fixture();
    let res = fx
        .service
        .create_binding(CreateGitRepoCommand::new(
            TenantId::consumer(),
            "user-x",
            ZaruTier::Pro,
            "file:///tmp/attack.git", // rejected per ADR-081 §Security
            "bad",
        ))
        .await;
    assert!(
        matches!(res, Err(GitRepoError::UrlValidationFailed(_))),
        "got {res:?}"
    );
}

/// An SSH repository's host key is checked on every clone, so a binding to
/// an SSH host must have one: GitHub, GitLab and Bitbucket have their
/// published keys; any other host must be given its key, and a binding
/// without one is refused with a sentence that says what to add.
#[tokio::test]
async fn create_binding_needs_the_host_key_of_an_ssh_host() {
    const KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAfuCHKVTjquxvt6CM6tdG4SLp1Btn/nOeHHE5UOzRdf";
    let fx = build_fixture();
    // Each binding gets a volume named after its label, so each needs its own.
    let made = std::cell::Cell::new(0);
    let command = |url: &str, keys: &[&str]| {
        made.set(made.get() + 1);
        let mut cmd = CreateGitRepoCommand::new(
            TenantId::consumer(),
            "user-ssh",
            ZaruTier::Enterprise,
            url,
            format!("ssh-{}", made.get()),
        );
        cmd.ssh_host_keys = keys.iter().map(|k| k.to_string()).collect();
        cmd
    };

    let refused = fx
        .service
        .create_binding(command("git@git.example.invalid:o/r.git", &[]))
        .await;
    let message = match refused {
        Ok(_) => panic!("an SSH binding to a host with no known key was created"),
        Err(e) => e.to_string(),
    };
    assert!(
        message.contains("git.example.invalid") && message.contains("ssh_host_keys"),
        "the refusal does not say what to add: {message}"
    );

    for (url, keys, why) in [
        (
            "git@git.example.invalid:o/r.git",
            &["ssh-ed25519 not-a-key"][..],
            "a host key that is not one",
        ),
        (
            "https://git.example.invalid/o/r.git",
            &[KEY][..],
            "a host key for an HTTPS repository",
        ),
    ] {
        assert!(
            fx.service.create_binding(command(url, keys)).await.is_err(),
            "a binding with {why} was created"
        );
    }

    let given = fx
        .service
        .create_binding(command("git@git.example.invalid:o/r.git", &[KEY]))
        .await
        .expect("an SSH binding with its host key is created");
    assert_eq!(
        given
            .ssh_host_keys
            .iter()
            .map(|k| k.to_line())
            .collect::<Vec<_>>(),
        vec![KEY.to_string()],
        "the binding holds the key it was given"
    );
    let known = fx
        .service
        .create_binding(command("git@github.com:o/r.git", &[]))
        .await
        .expect("an SSH binding to GitHub needs no key");
    assert!(known.ssh_host_keys.is_empty());
}

#[tokio::test]
async fn list_bindings_filters_by_owner() {
    let fx = build_fixture();
    let t = TenantId::consumer();
    fx.service
        .create_binding(CreateGitRepoCommand::new(
            t.clone(),
            "alice",
            ZaruTier::Pro,
            "https://github.com/a/one.git",
            "alice-one",
        ))
        .await
        .unwrap();
    fx.service
        .create_binding(CreateGitRepoCommand::new(
            t.clone(),
            "bob",
            ZaruTier::Pro,
            "https://github.com/b/two.git",
            "bob-one",
        ))
        .await
        .unwrap();

    let alice_bindings = fx.service.list_bindings(&t, "alice").await.unwrap();
    let bob_bindings = fx.service.list_bindings(&t, "bob").await.unwrap();

    assert_eq!(alice_bindings.len(), 1);
    assert_eq!(alice_bindings[0].label, "alice-one");
    assert_eq!(bob_bindings.len(), 1);
    assert_eq!(bob_bindings[0].label, "bob-one");
}

#[tokio::test]
async fn delete_binding_refuses_non_owner() {
    let fx = build_fixture();
    let t = TenantId::consumer();
    let binding = fx
        .service
        .create_binding(CreateGitRepoCommand::new(
            t.clone(),
            "alice",
            ZaruTier::Pro,
            "https://github.com/a/one.git",
            "alice-one",
        ))
        .await
        .unwrap();

    let res = fx.service.delete_binding(&binding.id, &t, "mallory").await;
    assert!(
        matches!(res, Err(GitRepoError::BindingNotFound)),
        "non-owner must see NotFound, got {res:?}"
    );
}

/// A binding whose volume is not deleted, nor being deleted, is kept.
#[tokio::test]
async fn delete_binding_keeps_the_binding_of_a_volume_that_stays() {
    let fx = build_fixture();
    let t = TenantId::consumer();
    let binding = fx
        .service
        .create_binding(CreateGitRepoCommand::new(
            t.clone(),
            "alice",
            ZaruTier::Pro,
            "https://github.com/a/one.git",
            "alice-one",
        ))
        .await
        .unwrap();
    let mut volume = fx
        .volume_repo
        .find_by_id(binding.volume_id)
        .await
        .unwrap()
        .unwrap();
    volume.status = VolumeStatus::Attached;
    fx.volume_repo.save(&volume).await.unwrap();

    let res = fx.service.delete_binding(&binding.id, &t, "alice").await;
    assert_eq!(
        res.unwrap_err().to_string(),
        "the repository's volume is attached to work that is still running; try again when it has ended"
    );
    assert!(fx.repo.find_by_id(&binding.id).await.unwrap().is_some());
}

/// The binding goes before its files, and `BindingDeleted` is published once
/// it is gone: a removal that stops at the binding has removed no file, and
/// asked for again it finishes.
#[tokio::test]
async fn delete_binding_removes_the_binding_before_its_files() {
    let fx = build_fixture();
    let t = TenantId::consumer();
    let binding = fx
        .service
        .create_binding(CreateGitRepoCommand::new(
            t.clone(),
            "alice",
            ZaruTier::Pro,
            "https://github.com/a/one.git",
            "alice-one",
        ))
        .await
        .unwrap();
    let mut events = fx.event_bus.subscribe();
    let mut deleted_events = || {
        let mut count = 0;
        while let Ok(event) = events.try_recv() {
            if matches!(
                event,
                DomainEvent::GitRepo(
                    aegis_orchestrator_core::domain::events::GitRepoEvent::BindingDeleted { .. }
                )
            ) {
                count += 1;
            }
        }
        count
    };

    fx.repo
        .refuse_delete
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let res = fx.service.delete_binding(&binding.id, &t, "alice").await;
    assert!(res.is_err(), "{res:?}");
    assert_eq!(deleted_events(), 0);
    let volume = fx.volume_repo.find_by_id(binding.volume_id).await.unwrap();
    assert_eq!(
        volume.map(|v| v.status),
        Some(VolumeStatus::Deleting),
        "its files are owed, not removed"
    );

    fx.repo
        .refuse_delete
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let deletion = fx
        .service
        .delete_binding(&binding.id, &t, "alice")
        .await
        .unwrap();
    assert_eq!(deletion, VolumeDeletion::Deleted);
    assert_eq!(deleted_events(), 1);
    assert!(fx.repo.find_by_id(&binding.id).await.unwrap().is_none());
}

/// A removal asked for again, with the volume already being deleted or
/// deleted and the binding still there, removes the binding; anybody else is
/// told it does not exist.
#[tokio::test]
async fn delete_binding_removes_the_binding_of_a_volume_in_deletion() {
    for status in [VolumeStatus::Deleting, VolumeStatus::Deleted] {
        let fx = build_fixture();
        let t = TenantId::consumer();
        let binding = fx
            .service
            .create_binding(CreateGitRepoCommand::new(
                t.clone(),
                "alice",
                ZaruTier::Pro,
                "https://github.com/a/one.git",
                "alice-one",
            ))
            .await
            .unwrap();
        let mut volume = fx
            .volume_repo
            .find_by_id(binding.volume_id)
            .await
            .unwrap()
            .unwrap();
        volume.status = status;
        fx.volume_repo.save(&volume).await.unwrap();

        let elsewhere = TenantId::for_consumer_user("alice").unwrap();
        for (tenant, person) in [(&t, "mallory"), (&elsewhere, "alice")] {
            let res = fx.service.delete_binding(&binding.id, tenant, person).await;
            assert!(
                matches!(res, Err(GitRepoError::BindingNotFound)),
                "{status:?}, {person} in {tenant:?}: {res:?}"
            );
        }
        assert!(
            fx.repo.find_by_id(&binding.id).await.unwrap().is_some(),
            "{status:?}: somebody else removed the binding"
        );

        let res = fx.service.delete_binding(&binding.id, &t, "alice").await;
        assert!(res.is_ok(), "{status:?}: {res:?}");
        assert!(
            fx.repo.find_by_id(&binding.id).await.unwrap().is_none(),
            "{status:?}: the binding is still there"
        );
    }
}

/// A removal says whether the volume's files are deleted or still owed, and
/// removes the binding in both cases.
#[tokio::test]
async fn delete_binding_says_whether_the_files_are_still_owed() {
    for (refuse, expected) in [
        (true, VolumeDeletion::Owed),
        (false, VolumeDeletion::Deleted),
    ] {
        let fx = build_fixture();
        let t = TenantId::consumer();
        let binding = fx
            .service
            .create_binding(CreateGitRepoCommand::new(
                t.clone(),
                "alice",
                ZaruTier::Pro,
                "https://github.com/a/one.git",
                "alice-one",
            ))
            .await
            .unwrap();
        fx.volumes
            .refuse_removal
            .store(refuse, std::sync::atomic::Ordering::SeqCst);

        let deletion = fx
            .service
            .delete_binding(&binding.id, &t, "alice")
            .await
            .unwrap();
        assert_eq!(deletion, expected);
        assert!(
            fx.repo.find_by_id(&binding.id).await.unwrap().is_none(),
            "{expected:?}: the binding is still there"
        );
    }
}

#[tokio::test]
async fn delete_binding_emits_deleted_event() {
    let fx = build_fixture();
    let t = TenantId::consumer();
    let events = captured_events(&fx.event_bus);

    let binding = fx
        .service
        .create_binding(CreateGitRepoCommand::new(
            t.clone(),
            "alice",
            ZaruTier::Pro,
            "https://github.com/a/one.git",
            "alice-one",
        ))
        .await
        .unwrap();

    fx.service
        .delete_binding(&binding.id, &t, "alice")
        .await
        .expect("owner delete should succeed");

    // Give the event bus a moment to drain the tokio broadcast.
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;

    let got = events.lock().unwrap().clone();
    let has_deleted = got.iter().any(|e| {
        matches!(
            e,
            DomainEvent::GitRepo(
                aegis_orchestrator_core::domain::events::GitRepoEvent::BindingDeleted { .. }
            )
        )
    });
    assert!(
        has_deleted,
        "expected BindingDeleted in event stream: {got:?}"
    );
}

#[tokio::test]
async fn refresh_repo_fails_when_an_uncloned_bindings_remote_is_not_there() {
    // A freshly-created binding has no working tree yet, so its refresh
    // makes one from the remote; no host has this one's name. (A refresh of
    // an empty folder that succeeds is covered by
    // git_clone_executor_tests::a_clone_leaves_a_folder_that_holds_a_file_as_it_is.)
    let fx = build_fixture();
    let t = TenantId::consumer();
    let binding = fx
        .service
        .create_binding(CreateGitRepoCommand::new(
            t.clone(),
            "alice",
            ZaruTier::Pro,
            "https://git.example.invalid/a/one.git",
            "alice-one",
        ))
        .await
        .unwrap();

    let res = fx.service.refresh_repo(&binding.id, &t, "alice").await;
    assert!(
        matches!(res, Err(GitRepoError::CloneFailed(_))),
        "a refresh whose remote is not there should surface CloneFailed; got {res:?}"
    );
}

#[tokio::test]
async fn refresh_repo_refuses_non_owner() {
    let fx = build_fixture();
    let t = TenantId::consumer();
    let binding = fx
        .service
        .create_binding(CreateGitRepoCommand::new(
            t.clone(),
            "alice",
            ZaruTier::Pro,
            "https://github.com/a/one.git",
            "alice-one",
        ))
        .await
        .unwrap();

    let res = fx.service.refresh_repo(&binding.id, &t, "mallory").await;
    assert!(
        matches!(res, Err(GitRepoError::BindingNotFound)),
        "non-owner refresh must 404, got {res:?}"
    );
}

#[tokio::test]
async fn handle_webhook_rejects_unknown_secret() {
    use aegis_orchestrator_core::application::git_repo_service::{WebhookAuth, WebhookProvider};
    let fx = build_fixture();
    let auth = WebhookAuth {
        provider: WebhookProvider::GitLab,
        signature: "anything".to_string(),
    };
    let res = fx
        .service
        .handle_webhook("no-such-secret", &auth, Some("push"), b"")
        .await;
    assert!(
        matches!(res, Err(GitRepoError::WebhookRejected(_))),
        "unknown secret should 401, got {res:?}"
    );
}

#[tokio::test]
async fn handle_webhook_rejects_bad_signature() {
    use aegis_orchestrator_core::application::git_repo_service::{WebhookAuth, WebhookProvider};
    // Direct manipulation: insert a binding with a webhook_secret and
    // then submit a webhook with the wrong signature.
    let fx = build_fixture();
    let t = TenantId::consumer();
    let binding = fx
        .service
        .create_binding(CreateGitRepoCommand {
            tenant_id: t.clone(),
            owner: "alice".to_string(),
            zaru_tier: ZaruTier::Pro,
            credential_binding_id: None,
            repo_url: "https://github.com/a/one.git".into(),
            git_ref: Default::default(),
            sparse_paths: None,
            label: "alice-one".to_string(),
            auto_refresh: true,
            shallow: true,
            ssh_host_keys: Vec::new(),
            note: None,
        })
        .await
        .unwrap();

    let secret = binding
        .webhook_secret
        .clone()
        .expect("auto_refresh → secret")
        .expose_owned();

    let auth = WebhookAuth {
        provider: WebhookProvider::GitHub,
        signature: "sha256=deadbeef".to_string(),
    };
    let res = fx
        .service
        .handle_webhook(&secret, &auth, Some("push"), b"payload")
        .await;
    assert!(
        matches!(res, Err(GitRepoError::WebhookRejected(_))),
        "bad sig should 401, got {res:?}"
    );
}

#[tokio::test]
async fn handle_webhook_accepts_valid_github_signature() {
    use aegis_orchestrator_core::application::git_repo_service::{WebhookAuth, WebhookProvider};
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    let fx = build_fixture();
    let t = TenantId::consumer();
    let binding = fx
        .service
        .create_binding(CreateGitRepoCommand {
            tenant_id: t.clone(),
            owner: "alice".to_string(),
            zaru_tier: ZaruTier::Pro,
            credential_binding_id: None,
            repo_url: "https://github.com/a/one.git".into(),
            git_ref: Default::default(),
            sparse_paths: None,
            label: "alice-one".to_string(),
            auto_refresh: true,
            shallow: true,
            ssh_host_keys: Vec::new(),
            note: None,
        })
        .await
        .unwrap();
    let secret = binding.webhook_secret.clone().unwrap().expose_owned();

    let body = b"{\"ref\":\"refs/heads/main\"}";
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(body);
    let sig_hex = hex::encode(mac.finalize().into_bytes());
    let auth = WebhookAuth {
        provider: WebhookProvider::GitHub,
        signature: format!("sha256={sig_hex}"),
    };

    // Signature is valid, so the push reaches the refresh.
    let res = fx
        .service
        .handle_webhook(&secret, &auth, Some("push"), body)
        .await;
    assert_reached_the_refresh(&fx, &binding, res).await;
}

/// That a signed push for `binding`, answered `res`, reached the refresh.
/// Nothing was cloned, so the refresh fails and is answered the fixed
/// sentence; a push refused before it leaves the binding's status as it was.
async fn assert_reached_the_refresh(
    fx: &Fixture,
    binding: &GitRepoBinding,
    res: Result<(), GitRepoError>,
) {
    match &res {
        Ok(()) => {}
        Err(GitRepoError::WebhookRejected(sentence)) if sentence == NO_WEBHOOKS_NOW => {}
        other => panic!("a signed push was answered {other:?}"),
    }
    let after = fx
        .repo
        .find_by_id(&binding.id)
        .await
        .unwrap()
        .expect("the binding")
        .status;
    assert_ne!(
        after, binding.status,
        "a signed push did not reach the refresh: {res:?}"
    );
}

/// A correctly signed event that is not a push is acknowledged and
/// refreshes nothing (ADR-081 SD3; aegis-architecture ITEM-98).
#[tokio::test]
async fn a_signed_event_that_is_not_a_push_does_not_refresh() {
    use aegis_orchestrator_core::application::git_repo_service::{WebhookAuth, WebhookProvider};
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    let fx = build_fixture();
    let binding = fx
        .service
        .create_binding(CreateGitRepoCommand {
            tenant_id: TenantId::consumer(),
            owner: "alice".to_string(),
            zaru_tier: ZaruTier::Pro,
            credential_binding_id: None,
            repo_url: "https://github.com/a/two.git".into(),
            git_ref: Default::default(),
            sparse_paths: None,
            label: "alice-two".to_string(),
            auto_refresh: true,
            shallow: true,
            ssh_host_keys: Vec::new(),
            note: None,
        })
        .await
        .unwrap();
    let secret = binding.webhook_secret.clone().unwrap().expose_owned();

    let body = b"{\"action\":\"opened\"}";
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(body);
    let sig_hex = hex::encode(mac.finalize().into_bytes());
    let auth = WebhookAuth {
        provider: WebhookProvider::GitHub,
        signature: format!("sha256={sig_hex}"),
    };
    let before = fx
        .repo
        .find_by_id(&binding.id)
        .await
        .unwrap()
        .expect("the binding")
        .status;

    let res = fx
        .service
        .handle_webhook(&secret, &auth, Some("issues"), body)
        .await;
    assert!(res.is_ok(), "a signed issues event was refused: {res:?}");
    let after = fx
        .repo
        .find_by_id(&binding.id)
        .await
        .unwrap()
        .expect("the binding")
        .status;
    assert_eq!(after, before, "an issues event refreshed the binding");
}

/// People's tiers as they stand when read, changed by the test between
/// reads, as a subscription change or a team's end changes them.
struct TierTable(RwLock<HashMap<String, ZaruTier>>);

#[async_trait]
impl PersonTiers for TierTable {
    async fn tier_of(&self, user_id: &str) -> Result<ZaruTier, PersonTierError> {
        self.0
            .read()
            .unwrap()
            .get(user_id)
            .cloned()
            .ok_or_else(|| PersonTierError::NotAPerson(user_id.to_string()))
    }
}

/// A Pro binding with webhook refresh, its secret, and a signed GitHub push.
async fn pro_binding_and_signed_push(
    fx: &Fixture,
    label: &str,
) -> (
    GitRepoBinding,
    String,
    aegis_orchestrator_core::application::git_repo_service::WebhookAuth,
    &'static [u8],
) {
    pro_binding_and_signed_push_in(TenantId::consumer(), fx, label).await
}

/// [`pro_binding_and_signed_push`], the binding in the workspace `tenant`.
async fn pro_binding_and_signed_push_in(
    tenant: TenantId,
    fx: &Fixture,
    label: &str,
) -> (
    GitRepoBinding,
    String,
    aegis_orchestrator_core::application::git_repo_service::WebhookAuth,
    &'static [u8],
) {
    use aegis_orchestrator_core::application::git_repo_service::{WebhookAuth, WebhookProvider};
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    let binding = fx
        .service
        .create_binding(CreateGitRepoCommand {
            tenant_id: tenant,
            owner: "alice".to_string(),
            zaru_tier: ZaruTier::Pro,
            credential_binding_id: None,
            repo_url: format!("https://github.com/a/{label}.git").as_str().into(),
            git_ref: Default::default(),
            sparse_paths: None,
            label: label.to_string(),
            auto_refresh: true,
            shallow: true,
            ssh_host_keys: Vec::new(),
            note: None,
        })
        .await
        .unwrap();
    let secret = binding.webhook_secret.clone().unwrap().expose_owned();
    let body: &'static [u8] = b"{\"ref\":\"refs/heads/main\"}";
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(body);
    let auth = WebhookAuth {
        provider: WebhookProvider::GitHub,
        signature: format!("sha256={}", hex::encode(mac.finalize().into_bytes())),
    };
    (binding, secret, auth, body)
}

/// A binding made on Pro refreshes by webhook no more once its owner is on
/// Free: the webhook reads the owner's tier when it arrives, not the tier
/// the binding was made under (ADR-081 SD6; DEC-81 "A person's limits are
/// their plan's"; aegis-architecture ITEM-98).
#[tokio::test]
async fn a_webhook_refreshes_nothing_once_the_owner_has_dropped_to_free() {
    let tiers = Arc::new(TierTable(RwLock::new(HashMap::from([(
        "alice".to_string(),
        ZaruTier::Pro,
    )]))));
    let fx = build_fixture_with(
        Arc::new(TestSecretStore::new()),
        None,
        None,
        Some(tiers.clone() as Arc<dyn PersonTiers>),
    );
    let (binding, secret, auth, body) = pro_binding_and_signed_push(&fx, "alice-downgraded").await;
    tiers
        .0
        .write()
        .unwrap()
        .insert("alice".to_string(), ZaruTier::Free);
    let before = fx
        .repo
        .find_by_id(&binding.id)
        .await
        .unwrap()
        .expect("the binding")
        .status;

    let res = fx
        .service
        .handle_webhook(&secret, &auth, Some("push"), body)
        .await;

    assert!(
        matches!(
            res,
            Err(GitRepoError::TierFeatureNotIncluded {
                feature: "webhook refresh"
            })
        ),
        "a Free owner's webhook was not refused as beyond their tier: {res:?}"
    );
    let after = fx
        .repo
        .find_by_id(&binding.id)
        .await
        .unwrap()
        .expect("the binding")
        .status;
    assert_eq!(
        after, before,
        "a Free owner's webhook refreshed the binding"
    );
}

/// While the owner keeps a tier with webhook refresh, a signed push still
/// reaches the refresh: the tier is read for the binding's owner (its
/// volume's), and an unknown person would be refused.
#[tokio::test]
async fn a_webhook_still_refreshes_while_the_owner_keeps_pro() {
    let tiers = Arc::new(TierTable(RwLock::new(HashMap::from([(
        "alice".to_string(),
        ZaruTier::Pro,
    )]))));
    let fx = build_fixture_with(
        Arc::new(TestSecretStore::new()),
        None,
        None,
        Some(tiers as Arc<dyn PersonTiers>),
    );
    let (binding, secret, auth, body) = pro_binding_and_signed_push(&fx, "alice-pro").await;

    let res = fx
        .service
        .handle_webhook(&secret, &auth, Some("push"), body)
        .await;

    assert_reached_the_refresh(&fx, &binding, res).await;
}

/// A signed push whose owner's tier cannot be read refreshes nothing and is
/// answered the fixed sentence.
#[tokio::test]
async fn a_webhook_whose_owners_tier_cannot_be_read_answers_the_fixed_sentence() {
    let fx = build_fixture_with(
        Arc::new(TestSecretStore::new()),
        None,
        None,
        Some(Arc::new(TierTable(RwLock::new(HashMap::new()))) as Arc<dyn PersonTiers>),
    );
    let (binding, secret, auth, body) = pro_binding_and_signed_push(&fx, "no-tier").await;

    let res = fx
        .service
        .handle_webhook(&secret, &auth, Some("push"), body)
        .await;

    assert!(
        matches!(&res, Err(GitRepoError::WebhookRejected(sentence)) if sentence == NO_WEBHOOKS_NOW),
        "expected the refusal \"{NO_WEBHOOKS_NOW}\", got {res:?}"
    );
    let after = fx
        .repo
        .find_by_id(&binding.id)
        .await
        .unwrap()
        .expect("the binding")
        .status;
    assert_eq!(after, binding.status, "the webhook refreshed the binding");
}

/// A webhook whose repository cannot be looked up, and one whose stored
/// secret cannot be read, are answered one fixed sentence; the log says why.
#[tokio::test]
async fn a_webhook_that_cannot_be_checked_answers_one_fixed_sentence() {
    let mut failures = Vec::new();
    for (what, lookup_fails, expected) in [
        (
            "a look-up that fails",
            true,
            "internal error: this webhook cannot be checked now",
        ),
        (
            "a stored secret that cannot be read",
            false,
            "webhook rejected: this webhook cannot be checked now",
        ),
    ] {
        let fx = build_fixture();
        let (binding, secret, auth, body) = pro_binding_and_signed_push(&fx, "unchecked").await;
        if lookup_fails {
            fx.bindings
                .lookup_fails
                .store(true, std::sync::atomic::Ordering::SeqCst);
        } else {
            let mut stored = fx
                .repo
                .find_by_id(&binding.id)
                .await
                .unwrap()
                .expect("the binding");
            stored.webhook_secret_ciphertext = Some("not a ciphertext".to_string());
            fx.repo.save(&stored).await.unwrap();
        }

        let res = fx
            .service
            .handle_webhook(&secret, &auth, Some("push"), body)
            .await;

        match res {
            Err(e) if e.to_string() == expected => {}
            other => failures.push(format!("{what}: expected \"{expected}\", got {other:?}")),
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The answer to a signed push that did not refresh its repository: one
/// sentence, which does not say why.
const NO_WEBHOOKS_NOW: &str = "this repository is not refreshed by webhooks now";

/// A team store that holds one team, holds none, or cannot be read.
struct OneTeam(Result<Option<Team>, ()>);

#[async_trait]
impl TeamRepository for OneTeam {
    async fn save(&self, _: &Team) -> Result<(), RepositoryError> {
        Ok(())
    }
    async fn find_by_id(&self, _: &TeamId) -> Result<Option<Team>, RepositoryError> {
        Ok(None)
    }
    async fn find_by_slug(&self, _: &TeamSlug) -> Result<Option<Team>, RepositoryError> {
        Ok(None)
    }
    async fn find_by_owner(&self, _: &str) -> Result<Vec<Team>, RepositoryError> {
        Ok(Vec::new())
    }
    async fn find_by_tenant_id(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Option<Team>, RepositoryError> {
        match &self.0 {
            Ok(team) => Ok(team.clone().filter(|team| &team.tenant_id == tenant_id)),
            Err(()) => Err(RepositoryError::Database(
                "the team store is down".to_string(),
            )),
        }
    }
    async fn delete(&self, _: &TeamId) -> Result<(), RepositoryError> {
        Ok(())
    }
}

/// A membership store in which `alice` is an active member of any team for
/// the next `0` reads, and nobody is after them.
struct AliceForReads(Mutex<usize>);

#[async_trait]
impl MembershipRepository for AliceForReads {
    async fn save(&self, _: &Membership) -> Result<(), RepositoryError> {
        Ok(())
    }
    async fn find_by_team(&self, _: &TeamId) -> Result<Vec<Membership>, RepositoryError> {
        Ok(Vec::new())
    }
    async fn find_by_user(&self, _: &str) -> Result<Vec<Membership>, RepositoryError> {
        Ok(Vec::new())
    }
    async fn find_active_for_user(&self, _: &str) -> Result<Vec<Membership>, RepositoryError> {
        Ok(Vec::new())
    }
    async fn find_active_team_tenants_for_user(
        &self,
        _: &str,
    ) -> Result<Vec<String>, RepositoryError> {
        Ok(Vec::new())
    }
    async fn is_active_member(&self, user: &str, _: &TeamId) -> Result<bool, RepositoryError> {
        let mut left = self.0.lock().unwrap();
        if user != "alice" || *left == 0 {
            return Ok(false);
        }
        *left -= 1;
        Ok(true)
    }
    async fn count_active(&self, _: &TeamId) -> Result<u32, RepositoryError> {
        Ok(0)
    }
    async fn revoke(&self, _: &TeamId, _: &str) -> Result<(), RepositoryError> {
        Ok(())
    }
}

/// A team's workspace, and the team in `status`.
fn team_in(status: TeamStatus) -> (TenantId, Team) {
    let id = TeamId::new();
    let slug = TeamSlug::new(id);
    let tenant = slug.to_tenant_id().expect("a team's workspace");
    let now = chrono::Utc::now();
    let team = Team {
        id,
        slug,
        display_name: "Platform".to_string(),
        owner_user_id: "alice".to_string(),
        tier: TenantTier::Pro,
        tenant_id: tenant.clone(),
        status,
        created_at: now,
        updated_at: now,
        domain_events: Vec::new(),
    };
    (tenant, team)
}

/// The fixture with `teams` as its team store, and `alice` an active member
/// for the next `reads` reads.
fn fixture_with_teams(teams: OneTeam, reads: usize) -> Fixture {
    build_fixture_with_teams(
        Arc::new(TestSecretStore::new()),
        None,
        None,
        None,
        Some((
            Arc::new(teams) as Arc<dyn TeamRepository>,
            Arc::new(AliceForReads(Mutex::new(reads))) as Arc<dyn MembershipRepository>,
        )),
    )
}

/// AEGIS ADR-136 G2 (Update of 2026-12-30): a signed push for a repository
/// in a team's workspace refreshes nothing when the team is suspended,
/// missing or cannot be read, and all three answer the same sentence.
#[tokio::test]
async fn a_webhook_refreshes_nothing_in_a_workspace_whose_team_is_not_active() {
    let (tenant, suspended) = team_in(TeamStatus::Suspended);
    let mut failures = Vec::new();
    for (what, teams) in [
        ("a suspended team", OneTeam(Ok(Some(suspended)))),
        ("a missing team", OneTeam(Ok(None))),
        ("a team that cannot be read", OneTeam(Err(()))),
    ] {
        let fx = fixture_with_teams(teams, usize::MAX);
        let (binding, secret, auth, body) =
            pro_binding_and_signed_push_in(tenant.clone(), &fx, "in-a-team").await;

        let res = fx
            .service
            .handle_webhook(&secret, &auth, Some("push"), body)
            .await;

        match res {
            Err(GitRepoError::WebhookRejected(sentence)) if sentence == NO_WEBHOOKS_NOW => {}
            other => failures.push(format!(
                "{what}: expected the refusal \"{NO_WEBHOOKS_NOW}\", got {other:?}"
            )),
        }
        let after = fx
            .repo
            .find_by_id(&binding.id)
            .await
            .unwrap()
            .expect("the binding")
            .status;
        if after != binding.status {
            failures.push(format!(
                "{what}: the webhook changed the binding to {after:?}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// While the team is active and the repository's person is a member of it, a
/// signed push for a repository in its workspace still reaches the refresh.
#[tokio::test]
async fn a_webhook_still_refreshes_in_an_active_teams_workspace() {
    let (tenant, team) = team_in(TeamStatus::Active);
    let fx = fixture_with_teams(OneTeam(Ok(Some(team))), usize::MAX);
    let (binding, secret, auth, body) =
        pro_binding_and_signed_push_in(tenant, &fx, "in-an-active-team").await;

    let res = fx
        .service
        .handle_webhook(&secret, &auth, Some("push"), body)
        .await;

    assert_reached_the_refresh(&fx, &binding, res).await;
}

/// The refresh reads the team again: a signed push that was taken and whose
/// refresh is then refused is answered the fixed sentence, and the
/// repository's status says that it cannot be used now.
#[tokio::test]
async fn a_webhook_whose_refresh_is_refused_in_a_team_answers_the_fixed_sentence() {
    use aegis_orchestrator_core::domain::git_repo::GitRepoStatus;
    let (tenant, team) = team_in(TeamStatus::Active);
    // One read: the webhook's own.
    let fx = fixture_with_teams(OneTeam(Ok(Some(team))), 1);
    let (binding, secret, auth, body) =
        pro_binding_and_signed_push_in(tenant, &fx, "refused-at-the-refresh").await;

    let res = fx
        .service
        .handle_webhook(&secret, &auth, Some("push"), body)
        .await;

    assert!(
        matches!(&res, Err(GitRepoError::WebhookRejected(sentence)) if sentence == NO_WEBHOOKS_NOW),
        "expected the refusal \"{NO_WEBHOOKS_NOW}\", got {res:?}"
    );
    let after = fx
        .repo
        .find_by_id(&binding.id)
        .await
        .unwrap()
        .expect("the binding")
        .status;
    assert_eq!(
        after,
        GitRepoStatus::Failed {
            error: GitRepoError::NotUsableNow.to_string(),
        }
    );
}

/// Audit 002 §4.37.13 regression — `git_repo_bindings.webhook_secret` was
/// stored as cleartext, exposing every binding to a single DB-only
/// compromise. After the fix:
///
/// 1. The persisted aggregate carries `webhook_secret_ciphertext` (Transit
///    ciphertext) and `webhook_lookup_hash` (deterministic SHA-256 of the
///    cleartext) — never the cleartext itself.
/// 2. The cleartext is returned to the caller in-memory (so the user can
///    configure their git provider) but a re-load from the repository
///    surfaces `webhook_secret == None`.
/// 3. The webhook verification path uses the lookup hash to find the
///    binding and the ciphertext (decrypted on demand) to recompute HMAC.
#[tokio::test]
async fn webhook_secret_is_persisted_as_ciphertext_plus_lookup_hash_only() {
    let fx = build_fixture();
    let t = TenantId::consumer();

    let binding = fx
        .service
        .create_binding(CreateGitRepoCommand {
            tenant_id: t.clone(),
            owner: "alice".to_string(),
            zaru_tier: ZaruTier::Pro,
            credential_binding_id: None,
            repo_url: "https://github.com/a/audit13.git".into(),
            git_ref: Default::default(),
            sparse_paths: None,
            label: "audit13".to_string(),
            auto_refresh: true,
            shallow: true,
            ssh_host_keys: Vec::new(),
            note: None,
        })
        .await
        .unwrap();

    // Cleartext is returned to the caller (so they can configure the
    // webhook in their git provider).
    let cleartext = binding
        .webhook_secret
        .clone()
        .expect("auto_refresh → cleartext returned to caller")
        .expose_owned();

    // Persistent state carries the ciphertext + hash, NOT the cleartext.
    assert!(
        binding.webhook_secret_ciphertext.is_some(),
        "ciphertext column must be populated when auto_refresh is on"
    );
    assert!(
        binding.webhook_lookup_hash.is_some(),
        "lookup-hash column must be populated when auto_refresh is on"
    );
    assert_ne!(
        binding.webhook_secret_ciphertext.as_deref(),
        Some(cleartext.as_str()),
        "ciphertext MUST differ from cleartext — the audit fix is moot otherwise"
    );
    assert_ne!(
        binding.webhook_lookup_hash.as_deref(),
        Some(cleartext.as_str()),
        "lookup hash MUST differ from cleartext (it is a SHA-256 digest)"
    );

    // Re-load from the repository (via the service): cleartext field is wiped.
    let reloaded = fx
        .service
        .get_binding(&binding.id, &t, "alice")
        .await
        .expect("binding persisted");
    assert!(
        reloaded.webhook_secret.is_none(),
        "DB hydration MUST NOT carry the cleartext — it is a transient field, \
         wiped on reload to enforce the at-rest contract"
    );
    assert!(
        reloaded.webhook_secret_ciphertext.is_some(),
        "ciphertext survives reload"
    );
    assert!(
        reloaded.webhook_lookup_hash.is_some(),
        "lookup hash survives reload"
    );

    // Webhook verification still works end-to-end: the URL header carries
    // the cleartext, the service hashes it to find the binding, decrypts
    // to recover the cleartext, and validates HMAC.
    use aegis_orchestrator_core::application::git_repo_service::{WebhookAuth, WebhookProvider};
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    let body = b"audit-13-payload";
    let mut mac = Hmac::<Sha256>::new_from_slice(cleartext.as_bytes()).unwrap();
    mac.update(body);
    let sig_hex = hex::encode(mac.finalize().into_bytes());
    let auth = WebhookAuth {
        provider: WebhookProvider::GitHub,
        signature: format!("sha256={sig_hex}"),
    };
    let res = fx
        .service
        .handle_webhook(&cleartext, &auth, Some("push"), body)
        .await;
    // Authentication MUST pass after the encrypt-at-rest migration, so the
    // push reaches the refresh.
    assert_reached_the_refresh(&fx, &binding, res).await;

    // A bogus secret (not registered) MUST be rejected — the lookup
    // hash will not match any binding.
    let res_bogus = fx
        .service
        .handle_webhook(
            "000000000000000000000000bogus000",
            &auth,
            Some("push"),
            body,
        )
        .await;
    assert!(
        matches!(res_bogus, Err(GitRepoError::WebhookRejected(_))),
        "unknown secret MUST be rejected by lookup-hash miss; got {res_bogus:?}"
    );
}

// ===========================================================================
// A git binding may name only its owner's active credential (AEGIS ADR-136
// G1b, G2, G2a to G2d)
// ===========================================================================

const SENTENCE: &str =
    "The credential named for this repository is not an active credential of yours.";
const OWNER: &str = "git-owner-sub";
const OTHER: &str = "another-person-sub";
const DECOY_VALUE: &str = "Mk12-decoy-stored-value";
const ANSWERED_TOKEN: &str = "Mk12-answered-access-token";

#[derive(Default)]
struct Bindings(RwLock<HashMap<CredentialBindingId, UserCredentialBinding>>);

#[async_trait]
impl CredentialBindingRepository for Bindings {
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

/// What the stub access-token reader answers.
enum TokenAnswer {
    Token,
    /// The refresh was answered `invalid_grant`: the binding is now Expired.
    CannotRefresh,
    /// The binding holds no OAuth token at all.
    NoToken,
}

/// Records every binding it is asked about and answers as told.
struct RecordingTokens {
    answer: TokenAnswer,
    asked: Mutex<Vec<CredentialBindingId>>,
}

impl RecordingTokens {
    fn answering(answer: TokenAnswer) -> Arc<Self> {
        Arc::new(Self {
            answer,
            asked: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl OAuthAccessTokens for RecordingTokens {
    async fn access_token_for(
        &self,
        binding_id: &CredentialBindingId,
    ) -> anyhow::Result<SensitiveString> {
        self.asked.lock().unwrap().push(*binding_id);
        match self.answer {
            TokenAnswer::Token => Ok(SensitiveString::new(ANSWERED_TOKEN)),
            TokenAnswer::CannotRefresh => Err(CredentialError::OAuthExchangeFailed {
                error: "invalid_grant".to_string(),
                description: None,
            }
            .into()),
            TokenAnswer::NoToken => Err(CredentialError::NoAccessToken {
                binding_id: binding_id.to_string(),
            }
            .into()),
        }
    }
}

/// A credential binding of `owner` in the consumer tenant, its secret
/// stored with a decoy `value`. Its provider is no host's in particular.
async fn credential(
    credentials: &Bindings,
    store: &TestSecretStore,
    owner: &str,
    credential_type: CredentialType,
    status: CredentialStatus,
) -> CredentialBindingId {
    credential_in(
        TenantId::consumer(),
        credentials,
        store,
        owner,
        credential_type,
        status,
    )
    .await
}

/// [`credential`], kept in the workspace `tenant`.
async fn credential_in(
    tenant: TenantId,
    credentials: &Bindings,
    store: &TestSecretStore,
    owner: &str,
    credential_type: CredentialType,
    status: CredentialStatus,
) -> CredentialBindingId {
    let id = CredentialBindingId::new();
    let now = chrono::Utc::now();
    let secret_path = SecretPath::for_tenant(
        tenant.clone(),
        "kv",
        format!("users/{owner}/credentials/{}", id.0),
    );
    let mut secret = HashMap::new();
    secret.insert("value".to_string(), SensitiveString::new(DECOY_VALUE));
    store
        .write(&secret_path.effective_mount(), secret_path.path(), secret)
        .await
        .expect("store the secret");
    credentials
        .save(&UserCredentialBinding {
            id,
            owner_user_id: owner.to_string(),
            tenant_id: tenant,
            credential_type,
            provider: CredentialProvider::new("git"),
            secret_path,
            scope: CredentialScope::Personal,
            status,
            metadata: CredentialMetadata {
                label: "GitHub".to_string(),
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

struct CredentialFixture {
    fx: Fixture,
    credentials: Arc<Bindings>,
    store: Arc<TestSecretStore>,
}

fn credential_fixture(tokens: Option<Arc<dyn OAuthAccessTokens>>) -> CredentialFixture {
    let store = Arc::new(TestSecretStore::new());
    let credentials = Arc::new(Bindings::default());
    let fx = build_fixture_with(store.clone(), Some(credentials.clone()), tokens, None);
    CredentialFixture {
        fx,
        credentials,
        store,
    }
}

fn create_command(credential: CredentialBindingId) -> CreateGitRepoCommand {
    let mut cmd = CreateGitRepoCommand::new(
        TenantId::consumer(),
        OWNER,
        ZaruTier::Pro,
        "https://git.example.invalid/o/r.git",
        format!("repo-{}", GitRepoBindingId::new().0.simple()),
    );
    cmd.credential_binding_id = Some(credential);
    cmd
}

/// A binding of `OWNER` created with no credential, then pointed at
/// `credential` in the store, as a binding created before the check was
/// built would be; `ready` marks it cloned so commit and push reach it.
async fn binding_naming(
    fx: &Fixture,
    credential: CredentialBindingId,
    ready: bool,
) -> GitRepoBinding {
    // Each binding's volume is named after its label, so each gets its own.
    let label = format!("repo-{}", GitRepoBindingId::new().0.simple());
    let mut binding = fx
        .service
        .create_binding(CreateGitRepoCommand::new(
            TenantId::consumer(),
            OWNER,
            ZaruTier::Enterprise,
            "https://git.example.invalid/o/r.git",
            label,
        ))
        .await
        .expect("a binding with no credential is created");
    binding.credential_binding_id = Some(credential);
    if ready {
        binding.complete_clone("0".repeat(40), 1, None);
    }
    let _ = binding.take_events();
    fx.repo.save(&binding).await.unwrap();
    binding
}

/// `None` when `result` is the refusal; else the failure, in words.
fn not_yours<T: std::fmt::Debug>(what: &str, result: Result<T, GitRepoError>) -> Option<String> {
    match result {
        Err(GitRepoError::CredentialNotYours) => None,
        other => Some(format!(
            "{what}: expected the refusal \"{SENTENCE}\", got {other:?}"
        )),
    }
}

fn assert_not_yours<T: std::fmt::Debug>(what: &str, result: Result<T, GitRepoError>) {
    if let Some(failure) = not_yours(what, result) {
        panic!("{failure}");
    }
}

fn assert_none_failed(failures: Vec<Option<String>>) {
    let failures: Vec<String> = failures.into_iter().flatten().collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// G2, G2a, G2b: another person's active credential, a missing one and the
/// caller's own inactive one are refused at create with the sentence, and
/// nothing is provisioned.
#[tokio::test]
async fn create_refuses_a_credential_that_is_not_an_active_credential_of_the_callers() {
    let cf = credential_fixture(None);
    let others = credential(
        &cf.credentials,
        &cf.store,
        OTHER,
        CredentialType::Secret,
        CredentialStatus::Active,
    )
    .await;
    let own_revoked = credential(
        &cf.credentials,
        &cf.store,
        OWNER,
        CredentialType::Secret,
        CredentialStatus::Revoked,
    )
    .await;
    let own_expired = credential(
        &cf.credentials,
        &cf.store,
        OWNER,
        CredentialType::OAuth2,
        CredentialStatus::Expired,
    )
    .await;
    let missing = CredentialBindingId::new();

    let mut failures = Vec::new();
    for (what, id) in [
        ("another person's active credential", others),
        ("a missing credential", missing),
        ("the caller's own revoked credential", own_revoked),
        ("the caller's own expired credential", own_expired),
    ] {
        match cf.fx.service.create_binding(create_command(id)).await {
            Err(e @ GitRepoError::CredentialNotYours) => {
                if e.to_string() != SENTENCE {
                    failures.push(format!("{what}: refused with \"{e}\", not \"{SENTENCE}\""));
                }
            }
            other => failures.push(format!(
                "{what}: expected the refusal \"{SENTENCE}\" at create, got {other:?}"
            )),
        }
    }
    let volumes = cf
        .fx
        .volume_repo
        .find_by_tenant(TenantId::consumer())
        .await
        .unwrap();
    if !volumes.is_empty() {
        failures.push(format!(
            "a refused create provisioned {} volume(s)",
            volumes.len()
        ));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// G2: the caller's own active credential is admitted at create.
#[tokio::test]
async fn create_admits_the_callers_own_active_credential() {
    let cf = credential_fixture(None);
    let own = credential(
        &cf.credentials,
        &cf.store,
        OWNER,
        CredentialType::Secret,
        CredentialStatus::Active,
    )
    .await;
    let binding = cf
        .fx
        .service
        .create_binding(create_command(own))
        .await
        .expect("the caller's own active credential is admitted");
    assert_eq!(binding.credential_binding_id, Some(own));
}

/// The refusal of the caller's own active credential of another workspace.
const ADD_IT_HERE_TOO: &str = "The credential named for this repository was added in another workspace. Add it in this workspace too to use it here.";

/// G2 (Update of 2026-12-30): a repository's credential is one of its own
/// workspace. The caller's own active credential of another workspace is
/// refused at create, a personal one in a team's workspace and a team's in
/// the personal one alike, with the sentence that says to add it here too;
/// nothing is provisioned and the credential stays where it is.
#[tokio::test]
async fn create_refuses_the_callers_own_credential_of_another_workspace_and_says_what_to_do() {
    let (team, _) = team_in(TeamStatus::Active);
    let personal = TenantId::for_consumer_user(OWNER).expect("a person's workspace");
    let mut failures = Vec::new();
    for (what, kept_in, repository_in) in [
        ("a personal credential in a team", &personal, &team),
        (
            "a team's credential in the personal workspace",
            &team,
            &personal,
        ),
    ] {
        let cf = credential_fixture(None);
        let id = credential_in(
            kept_in.clone(),
            &cf.credentials,
            &cf.store,
            OWNER,
            CredentialType::Secret,
            CredentialStatus::Active,
        )
        .await;
        let mut cmd = create_command(id);
        cmd.tenant_id = repository_in.clone();
        match cf.fx.service.create_binding(cmd).await {
            Err(e) if e.to_string() == ADD_IT_HERE_TOO => {}
            other => failures.push(format!(
                "{what}: expected the refusal \"{ADD_IT_HERE_TOO}\", got {other:?}"
            )),
        }
        let volumes = cf
            .fx
            .volume_repo
            .find_by_tenant(repository_in.clone())
            .await
            .unwrap();
        if !volumes.is_empty() {
            failures.push(format!("{what}: a refused create provisioned a volume"));
        }
        let kept = cf.credentials.find_by_id(&id).await.unwrap();
        if kept.map(|cb| cb.tenant_id).as_ref() != Some(kept_in) {
            failures.push(format!("{what}: the credential was moved or deleted"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// G2 (Update of 2026-12-30): another person's credential of another
/// workspace, and the caller's own one there that is no longer active, are
/// refused with the sentence as before, so the refusal says nothing about
/// where somebody else's credential is kept.
#[tokio::test]
async fn a_credential_of_another_workspace_that_is_not_an_own_active_one_is_refused_as_before() {
    let (team, _) = team_in(TeamStatus::Active);
    let cf = credential_fixture(None);
    let mut failures = Vec::new();
    for (what, owner, status) in [
        ("another person's", OTHER, CredentialStatus::Active),
        (
            "the caller's own revoked one",
            OWNER,
            CredentialStatus::Revoked,
        ),
    ] {
        let id = credential_in(
            team.clone(),
            &cf.credentials,
            &cf.store,
            owner,
            CredentialType::Secret,
            status,
        )
        .await;
        failures.push(not_yours(
            what,
            cf.fx.service.create_binding(create_command(id)).await,
        ));
    }
    assert_none_failed(failures);
}

/// G2 (Update of 2026-12-30): a repository that names the caller's own
/// active credential of another workspace is refused the same way at clone,
/// refresh, commit and push.
#[tokio::test]
async fn clone_refresh_commit_and_push_refuse_the_callers_own_credential_of_another_workspace() {
    let (team, _) = team_in(TeamStatus::Active);
    let cf = credential_fixture(None);
    let id = credential_in(
        team,
        &cf.credentials,
        &cf.store,
        OWNER,
        CredentialType::Secret,
        CredentialStatus::Active,
    )
    .await;
    let tenant = TenantId::consumer();
    let service = &cf.fx.service;
    let cloning = binding_naming(&cf.fx, id, false).await;
    let refreshing = binding_naming(&cf.fx, id, true).await;
    let committing = binding_naming(&cf.fx, id, true).await;
    let pushing = binding_naming(&cf.fx, id, true).await;
    let answers = [
        ("clone", service.clone_repo(&cloning.id).await.err()),
        (
            "refresh",
            service
                .refresh_repo(&refreshing.id, &tenant, OWNER)
                .await
                .err(),
        ),
        (
            "commit",
            service
                .commit(&committing.id, &tenant, OWNER, "m", "A", "a@example.com")
                .await
                .err(),
        ),
        (
            "push",
            service
                .push(&pushing.id, &tenant, OWNER, None, Some("main"))
                .await
                .err(),
        ),
    ];
    let failures: Vec<String> = answers
        .into_iter()
        .filter(|(_, e)| e.as_ref().map(|e| e.to_string()).as_deref() != Some(ADD_IT_HERE_TOO))
        .map(|(what, e)| format!("{what}: expected \"{ADD_IT_HERE_TOO}\", got {e:?}"))
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// G2 (Update of 2026-12-30): a signed push for a repository whose
/// credential is refused is answered one fixed sentence, whichever refusal
/// it was: the answer is read in the git host's delivery log, not by the
/// owner. The owner finds the reason in the repository's status.
#[tokio::test]
async fn a_webhook_refused_for_its_credential_answers_one_sentence_and_the_status_keeps_the_reason()
{
    use aegis_orchestrator_core::domain::git_repo::GitRepoStatus;
    let (team, _) = team_in(TeamStatus::Active);
    let mut failures = Vec::new();
    // `alice` owns the binding `pro_binding_and_signed_push` makes.
    for (what, credential_owner, reason) in [
        (
            "the owner's own of another workspace",
            "alice",
            ADD_IT_HERE_TOO,
        ),
        ("another person's", OTHER, SENTENCE),
    ] {
        let cf = credential_fixture(None);
        let id = credential_in(
            team.clone(),
            &cf.credentials,
            &cf.store,
            credential_owner,
            CredentialType::Secret,
            CredentialStatus::Active,
        )
        .await;
        let (binding, secret, auth, body) =
            pro_binding_and_signed_push(&cf.fx, "refused-credential").await;
        let mut stored = cf
            .fx
            .repo
            .find_by_id(&binding.id)
            .await
            .unwrap()
            .expect("the binding");
        stored.credential_binding_id = Some(id);
        stored.complete_clone("0".repeat(40), 1, None);
        let _ = stored.take_events();
        cf.fx.repo.save(&stored).await.unwrap();

        let res = cf
            .fx
            .service
            .handle_webhook(&secret, &auth, Some("push"), body)
            .await;

        match res {
            Err(GitRepoError::WebhookRejected(sentence)) if sentence == NO_WEBHOOKS_NOW => {}
            other => failures.push(format!(
                "{what}: expected the refusal \"{NO_WEBHOOKS_NOW}\", got {other:?}"
            )),
        }
        let status = cf
            .fx
            .repo
            .find_by_id(&binding.id)
            .await
            .unwrap()
            .expect("the binding")
            .status;
        let expected = GitRepoStatus::Failed {
            error: reason.to_string(),
        };
        if status != expected {
            failures.push(format!(
                "{what}: the status does not keep the reason \"{reason}\": {status:?}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A signed push whose refresh fails is answered the fixed sentence,
/// whatever failed; the owner finds the reason in the repository's status.
#[tokio::test]
async fn a_webhook_whose_refresh_fails_answers_one_sentence_and_the_status_keeps_the_reason() {
    use aegis_orchestrator_core::domain::git_repo::GitRepoStatus;
    use aegis_orchestrator_core::domain::secrets::SensitiveUrl;
    let mut failures = Vec::new();
    // `alice` owns the binding `pro_binding_and_signed_push` makes.
    for (what, provider, url, stored_value, reason) in [
        (
            "a credential that holds no value",
            "git",
            "https://github.com/a/r.git",
            false,
            None,
        ),
        (
            "a GitHub credential for a repository on another host",
            "github",
            "https://git.example.invalid/a/r.git",
            true,
            Some(GITHUB_ONLY),
        ),
    ] {
        let cf = credential_fixture(None);
        let id = credential_in(
            TenantId::consumer(),
            &cf.credentials,
            &cf.store,
            "alice",
            CredentialType::Secret,
            CredentialStatus::Active,
        )
        .await;
        let mut credential = cf.credentials.find_by_id(&id).await.unwrap().unwrap();
        credential.provider = CredentialProvider::new(provider);
        cf.credentials.save(&credential).await.unwrap();
        if !stored_value {
            let path = &credential.secret_path;
            let without_value =
                HashMap::from([("username".to_string(), SensitiveString::new("alice"))]);
            cf.store
                .write(&path.effective_mount(), path.path(), without_value)
                .await
                .expect("store the secret");
        }
        let (binding, secret, auth, body) =
            pro_binding_and_signed_push(&cf.fx, "failing-refresh").await;
        let mut stored = cf
            .fx
            .repo
            .find_by_id(&binding.id)
            .await
            .unwrap()
            .expect("the binding");
        stored.repo_url = SensitiveUrl::new(url);
        stored.credential_binding_id = Some(id);
        stored.complete_clone("0".repeat(40), 1, None);
        let _ = stored.take_events();
        cf.fx.repo.save(&stored).await.unwrap();

        let res = cf
            .fx
            .service
            .handle_webhook(&secret, &auth, Some("push"), body)
            .await;

        match res {
            Err(GitRepoError::WebhookRejected(sentence)) if sentence == NO_WEBHOOKS_NOW => {}
            other => failures.push(format!(
                "{what}: expected the refusal \"{NO_WEBHOOKS_NOW}\", got {other:?}"
            )),
        }
        let status = cf
            .fx
            .repo
            .find_by_id(&binding.id)
            .await
            .unwrap()
            .expect("the binding")
            .status;
        let kept = match &status {
            GitRepoStatus::Failed { error } => match reason {
                Some(reason) => error == reason,
                None => !error.is_empty() && error != NO_WEBHOOKS_NOW,
            },
            _ => false,
        };
        if !kept {
            failures.push(format!(
                "{what}: the status does not keep the reason: {status:?}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// G2b: with no credential repository wired, a binding naming a credential
/// keeps today's not-implemented refusal.
#[tokio::test]
async fn create_naming_a_credential_with_no_credential_repository_is_not_implemented() {
    let fx = build_fixture();
    let res = fx
        .service
        .create_binding(create_command(CredentialBindingId::new()))
        .await;
    assert!(
        matches!(res, Err(GitRepoError::NotYetImplemented(_))),
        "expected NotYetImplemented with no credential repository, got {res:?}"
    );
}

/// Clone, refresh, commit and push of four bindings of `OWNER` naming
/// `credential`, each answer checked for the refusal; every failure kept.
async fn clone_refresh_commit_and_push(
    fx: &Fixture,
    credential: CredentialBindingId,
) -> Vec<Option<String>> {
    let tenant = TenantId::consumer();
    let cloning = binding_naming(fx, credential, false).await;
    let refreshing = binding_naming(fx, credential, true).await;
    let committing = binding_naming(fx, credential, true).await;
    let pushing = binding_naming(fx, credential, true).await;
    vec![
        not_yours("clone", fx.service.clone_repo(&cloning.id).await),
        not_yours(
            "refresh",
            fx.service
                .refresh_repo(&refreshing.id, &tenant, OWNER)
                .await,
        ),
        not_yours(
            "commit",
            fx.service
                .commit(&committing.id, &tenant, OWNER, "m", "A", "a@example.com")
                .await,
        ),
        not_yours(
            "push",
            fx.service
                .push(&pushing.id, &tenant, OWNER, None, Some("main"))
                .await,
        ),
    ]
}

/// G2: another person's active credential is refused at clone, refresh,
/// commit and push, before any git operation.
#[tokio::test]
async fn clone_refresh_commit_and_push_refuse_another_persons_credential() {
    let cf = credential_fixture(None);
    let others = credential(
        &cf.credentials,
        &cf.store,
        OTHER,
        CredentialType::Secret,
        CredentialStatus::Active,
    )
    .await;
    assert_none_failed(clone_refresh_commit_and_push(&cf.fx, others).await);
}

/// G2: a missing credential and the caller's own inactive one are refused
/// at clone, refresh, commit and push the same way.
#[tokio::test]
async fn clone_refresh_commit_and_push_refuse_a_missing_or_inactive_credential() {
    let cf = credential_fixture(None);
    let revoked = credential(
        &cf.credentials,
        &cf.store,
        OWNER,
        CredentialType::Secret,
        CredentialStatus::Revoked,
    )
    .await;
    let mut failures = clone_refresh_commit_and_push(&cf.fx, revoked).await;
    failures.extend(clone_refresh_commit_and_push(&cf.fx, CredentialBindingId::new()).await);
    assert_none_failed(failures);
}

/// G2: the caller's own active credential is admitted at clone, which goes
/// on to the git host.
#[tokio::test]
async fn clone_admits_the_callers_own_active_credential() {
    let cf = credential_fixture(None);
    let own = credential(
        &cf.credentials,
        &cf.store,
        OWNER,
        CredentialType::Secret,
        CredentialStatus::Active,
    )
    .await;
    let cloning = binding_naming(&cf.fx, own, false).await;
    let res = cf.fx.service.clone_repo(&cloning.id).await;
    assert!(
        matches!(res, Err(GitRepoError::CloneFailed(_))),
        "the caller's own active credential was not admitted to the clone (the host does not resolve, so it fails there): {res:?}"
    );
}

/// An active GitHub credential of `OWNER`'s.
async fn github_credential(cf: &CredentialFixture) -> CredentialBindingId {
    let id = credential(
        &cf.credentials,
        &cf.store,
        OWNER,
        CredentialType::Secret,
        CredentialStatus::Active,
    )
    .await;
    let mut binding = cf.credentials.find_by_id(&id).await.unwrap().unwrap();
    binding.provider = CredentialProvider::new("github");
    cf.credentials.save(&binding).await.unwrap();
    id
}

const GITHUB_ONLY: &str =
    "A GitHub credential is used only for a repository on github.com; this repository is on another host.";

/// A GitHub credential is admitted for a repository on github.com, and
/// refused at create for one on another host, before anything is made.
#[tokio::test]
async fn create_admits_a_github_credential_only_for_a_repository_on_github_com() {
    let cf = credential_fixture(None);
    let github = github_credential(&cf).await;
    let on = |url: &str| {
        let mut cmd = create_command(github);
        cmd.repo_url = aegis_orchestrator_core::domain::secrets::SensitiveUrl::new(url);
        cmd
    };
    for url in [
        "https://git.example.invalid/o/r.git",
        "https://github.com.example.invalid/o/r.git",
        "https://github.com@git.example.invalid/o/r.git",
    ] {
        let refused = cf.fx.service.create_binding(on(url)).await;
        assert!(
            matches!(&refused, Err(e) if e.to_string() == GITHUB_ONLY),
            "{url}: {refused:?}"
        );
    }
    let volumes = cf
        .fx
        .volume_repo
        .find_by_tenant(TenantId::consumer())
        .await
        .unwrap();
    assert!(volumes.is_empty(), "a refused create made a volume");
    for url in ["https://github.com/o/r.git", "git@github.com:o/r.git"] {
        let made = cf.fx.service.create_binding(on(url)).await;
        assert!(
            matches!(&made, Ok(b) if b.credential_binding_id == Some(github)),
            "{url}: {made:?}"
        );
    }
}

/// A stored binding of another host naming a GitHub credential is refused
/// at clone, and the host is not called.
#[tokio::test]
async fn a_clone_takes_a_github_credential_only_to_github_com() {
    let cf = credential_fixture(None);
    let github = github_credential(&cf).await;
    let (url, _, requests) = basic_auth_recorder().await;
    let mut binding = binding_naming(&cf.fx, github, false).await;
    binding.repo_url = aegis_orchestrator_core::domain::secrets::SensitiveUrl::new(url);
    cf.fx.repo.save(&binding).await.unwrap();

    let refused = cf.fx.service.clone_repo(&binding.id).await;

    assert!(
        matches!(&refused, Err(e) if e.to_string() == GITHUB_ONLY),
        "{refused:?}"
    );
    assert_eq!(*requests.lock().unwrap(), 0, "the host was called");
}

// ---------------------------------------------------------------------------
// A loopback git host that asks for Basic credentials and records them
// ---------------------------------------------------------------------------

/// Answers the first request with `401` and a Basic challenge, and every
/// request that carries `Authorization` with `404`, recording the decoded
/// `user:password` of each. Returns the address and the record.
async fn basic_auth_recorder() -> (String, Arc<Mutex<Vec<String>>>, Arc<Mutex<usize>>) {
    use base64::Engine as _;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback listener");
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let requests = Arc::new(Mutex::new(0usize));
    let (seen_bg, requests_bg) = (seen.clone(), requests.clone());
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let (seen, requests) = (seen_bg.clone(), requests_bg.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match socket.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                *requests.lock().unwrap() += 1;
                let head = String::from_utf8_lossy(&buf).to_string();
                let auth = head.lines().find_map(|l| {
                    let (name, value) = l.split_once(':')?;
                    name.trim()
                        .eq_ignore_ascii_case("authorization")
                        .then(|| value.trim().to_string())
                });
                let response: &[u8] = match auth {
                    Some(value) => {
                        let decoded = value
                            .strip_prefix("Basic ")
                            .and_then(|b| base64::engine::general_purpose::STANDARD.decode(b).ok())
                            .map(|b| String::from_utf8_lossy(&b).to_string())
                            .unwrap_or(value);
                        seen.lock().unwrap().push(decoded);
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    }
                    None => b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"git\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                };
                let _ = socket.write_all(response).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    (format!("http://{addr}/o/r.git"), seen, requests)
}

/// An OAuth binding of `OWNER`'s whose clone goes to the loopback host.
async fn oauth_binding_to(
    cf: &CredentialFixture,
    url: &str,
) -> (GitRepoBinding, CredentialBindingId) {
    let oauth = credential(
        &cf.credentials,
        &cf.store,
        OWNER,
        CredentialType::OAuth2,
        CredentialStatus::Active,
    )
    .await;
    let mut binding = binding_naming(&cf.fx, oauth, false).await;
    // The create path admits only https remotes; the loopback host is
    // plain http, so the stored binding is pointed at it directly.
    binding.repo_url = aegis_orchestrator_core::domain::secrets::SensitiveUrl::new(url);
    cf.fx.repo.save(&binding).await.unwrap();
    (binding, oauth)
}

/// G1b, G2d: an OAuth binding's clone carries the access token the
/// credential service answers, never the stored `value`.
#[tokio::test]
async fn an_oauth_bindings_clone_carries_the_answered_access_token_never_the_stored_value() {
    let tokens = RecordingTokens::answering(TokenAnswer::Token);
    let cf = credential_fixture(Some(tokens.clone() as Arc<dyn OAuthAccessTokens>));
    let (url, seen, _) = basic_auth_recorder().await;
    let (binding, oauth) = oauth_binding_to(&cf, &url).await;

    let res = cf.fx.service.clone_repo(&binding.id).await;

    let mut failures = Vec::new();
    if !matches!(res, Err(GitRepoError::CloneFailed(_))) {
        failures.push(format!(
            "the loopback host answers 404 after the credential, so the clone fails: {res:?}"
        ));
    }
    let asked = tokens.asked.lock().unwrap().clone();
    if asked != vec![oauth] {
        failures.push(format!(
            "the access-token reader was not asked for the binding's token: asked {asked:?}"
        ));
    }
    let seen = seen.lock().unwrap().clone();
    if seen.is_empty() {
        failures.push("the clone sent no credential to the git host".to_string());
    }
    for sent in &seen {
        if sent.contains(DECOY_VALUE) {
            failures.push(format!(
                "the clone sent the stored value, not the answered access token: {sent}"
            ));
        } else if sent != &format!("x-access-token:{ANSWERED_TOKEN}") {
            failures.push(format!(
                "the clone sent a credential other than the answered access token: {sent}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// G2c: a binding whose token can no longer be refreshed is refused at
/// once with the sentence, and nothing reaches the git host.
#[tokio::test]
async fn an_oauth_binding_that_cannot_be_refreshed_is_refused_at_once() {
    let tokens = RecordingTokens::answering(TokenAnswer::CannotRefresh);
    let cf = credential_fixture(Some(tokens.clone() as Arc<dyn OAuthAccessTokens>));
    let (url, _, requests) = basic_auth_recorder().await;
    let (binding, _) = oauth_binding_to(&cf, &url).await;

    assert_not_yours("clone", cf.fx.service.clone_repo(&binding.id).await);
    assert_eq!(
        *requests.lock().unwrap(),
        0,
        "a binding that cannot be refreshed reached the git host"
    );
}

/// G1b as G2c reads it: a binding holding no OAuth token at all is no
/// credential, so the clone goes out with none.
#[tokio::test]
async fn an_oauth_binding_holding_no_token_is_no_credential() {
    let tokens = RecordingTokens::answering(TokenAnswer::NoToken);
    let cf = credential_fixture(Some(tokens.clone() as Arc<dyn OAuthAccessTokens>));
    let (url, seen, requests) = basic_auth_recorder().await;
    let (binding, _) = oauth_binding_to(&cf, &url).await;

    let res = cf.fx.service.clone_repo(&binding.id).await;
    assert!(
        matches!(res, Err(GitRepoError::CloneFailed(_))),
        "a clone with no credential fails at the host's challenge: {res:?}"
    );
    assert!(
        *requests.lock().unwrap() >= 1,
        "the clone never reached the git host"
    );
    assert!(
        seen.lock().unwrap().is_empty(),
        "a binding with no token sent a credential: {:?}",
        seen.lock().unwrap()
    );
}

// ===========================================================================
// A binding's label is the directory it mounts at, checked when the binding
// is created; what the binding is for is its note, which its owner edits.
// ===========================================================================

#[tokio::test]
async fn create_refuses_a_label_that_cannot_be_mounted_and_makes_nothing() {
    let fx = build_fixture();
    let t = TenantId::consumer();
    for label in ["", " ", "..", "my repo", "a/b", "dir\\x"] {
        let res = fx
            .service
            .create_binding(CreateGitRepoCommand::new(
                t.clone(),
                "alice",
                ZaruTier::Pro,
                "https://github.com/a/one.git",
                label,
            ))
            .await;
        assert!(
            matches!(res, Err(GitRepoError::LabelNotMountable(_))),
            "{label:?}: {res:?}"
        );
    }
    assert!(
        fx.service
            .list_bindings(&t, "alice")
            .await
            .unwrap()
            .is_empty(),
        "a binding with an unmountable label was made"
    );
}

#[tokio::test]
async fn a_bindings_note_is_kept_and_its_owner_edits_or_clears_it() {
    let fx = build_fixture();
    let t = TenantId::consumer();
    let mut cmd = CreateGitRepoCommand::new(
        t.clone(),
        "alice",
        ZaruTier::Pro,
        "https://github.com/a/one.git",
        "one",
    );
    cmd.note = Some("  docs site, deployed nightly ".into());
    let binding = fx.service.create_binding(cmd).await.unwrap();
    assert_eq!(binding.note.as_deref(), Some("docs site, deployed nightly"));

    let edited = fx
        .service
        .set_note(&binding.id, &t, "alice", Some("docs site".into()))
        .await
        .unwrap();
    assert_eq!(edited.note.as_deref(), Some("docs site"));
    let cleared = fx
        .service
        .set_note(&binding.id, &t, "alice", Some("   ".into()))
        .await
        .unwrap();
    assert_eq!(cleared.note, None);

    let res = fx
        .service
        .set_note(&binding.id, &t, "mallory", Some("mine".into()))
        .await;
    assert!(matches!(res, Err(GitRepoError::BindingNotFound)), "{res:?}");
}

// ===========================================================================
// A node that keeps its volumes in a folder of the host
// ===========================================================================

/// Commit `text` as the file `name` on the branch HEAD of `repo` is on.
fn commit_file(repo: &git2::Repository, name: &str, text: &str) {
    std::fs::write(repo.workdir().unwrap().join(name), text).unwrap();
    let mut index = repo.index().unwrap();
    index.add_path(std::path::Path::new(name)).unwrap();
    index.write().unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let sig = git2::Signature::now("Upstream", "upstream@example.invalid").unwrap();
    let parent = repo.head().ok().map(|head| head.peel_to_commit().unwrap());
    let parents: Vec<&git2::Commit<'_>> = parent.iter().collect();
    repo.commit(Some("HEAD"), &sig, &sig, name, &tree, &parents)
        .unwrap();
}

/// With `local_host` storage a repository's tree is in the folder its
/// volume's files are read from, under the storage's mount point: a clone, a
/// commit, a diff and a refresh work there, and a delete removes it
/// (aegis-architecture ITEM-670).
#[tokio::test]
async fn on_local_host_storage_a_repository_is_where_its_volumes_files_are_read() {
    use aegis_orchestrator_core::application::file_operations_service::FileOperationsService;
    use aegis_orchestrator_core::application::storage_router::StorageRouter;
    use aegis_orchestrator_core::application::volume_manager::StandardVolumeService;
    use aegis_orchestrator_core::domain::secrets::SensitiveUrl;
    use aegis_orchestrator_core::domain::storage::StorageProvider;
    use aegis_orchestrator_core::infrastructure::repositories::{
        InMemoryAgentRepository, InMemoryExecutionRepository,
    };
    use aegis_orchestrator_core::infrastructure::storage::{
        LocalHostStorageProvider, SealStorageProvider,
    };

    let tmp = tempfile::tempdir().unwrap();
    let mut init = git2::RepositoryInitOptions::new();
    init.initial_head("main");
    let upstream = git2::Repository::init_opts(tmp.path().join("upstream"), &init).unwrap();
    commit_file(&upstream, "README.md", "first\n");

    // The storage as the daemon builds it: the node's own behind the router.
    let mount_point = tmp.path().join("storage");
    let storage: Arc<dyn StorageProvider> = Arc::new(StorageRouter::new(
        Arc::new(LocalHostStorageProvider::new(&mount_point).unwrap()),
        Arc::new(LocalHostStorageProvider::new(tmp.path().join("other")).unwrap()),
        Arc::new(SealStorageProvider::new()),
    ));
    let event_bus = Arc::new(EventBus::new(64));
    let volume_repo = Arc::new(InMemoryVolumeRepository::new());
    let volumes = StandardVolumeService::new(
        volume_repo.clone(),
        storage.clone(),
        event_bus.clone(),
        "http://localhost:8888".to_string(),
        "local_host",
    )
    .unwrap();
    let user_volumes = Arc::new(UserVolumeService::new(
        volume_repo.clone() as Arc<dyn VolumeRepository>,
        Arc::new(volumes) as Arc<dyn VolumeService>,
        event_bus.clone(),
        aegis_orchestrator_core::domain::volume::StorageTierLimits::default(),
    ));
    let secrets = Arc::new(SecretsManager::from_store(
        Arc::new(TestSecretStore::new()),
        event_bus.clone(),
    ));
    let fsal = Arc::new(AegisFSAL::new(
        storage.clone(),
        volume_repo as Arc<dyn VolumeRepository>,
        Arc::new(parking_lot::RwLock::new(HashMap::new())),
        Arc::new(NoopPublisher),
    ));
    let files = FileOperationsService::new(
        fsal.clone(),
        Arc::new(InMemoryExecutionRepository::new()),
        Arc::new(InMemoryAgentRepository::new()),
    );
    let bindings = Arc::new(InMemoryGitRepoBindingRepository::default());
    let service = GitRepoService::new(
        bindings.clone() as Arc<dyn GitRepoBindingRepository>,
        user_volumes,
        Arc::new(GitCloneExecutor::new(
            secrets.clone(),
            fsal,
            None::<Arc<EphemeralCliEngine>>,
        )),
        secrets,
        event_bus,
    )
    .shared();

    let tenant = TenantId::consumer();
    let mut binding = service
        .create_binding(CreateGitRepoCommand::new(
            tenant.clone(),
            OWNER,
            ZaruTier::Pro,
            "https://git.example.invalid/o/r.git",
            "app",
        ))
        .await
        .expect("a binding");
    // The create path admits no local remote, so the stored binding is
    // pointed at it directly.
    binding.repo_url = SensitiveUrl::new(format!(
        "file://{}",
        tmp.path().join("upstream").display()
    ));
    bindings.save(&binding).await.unwrap();
    let volume_path = format!("/aegis/volumes/{}/{}", tenant, binding.volume_id);
    let folder = mount_point.join(volume_path.trim_start_matches('/'));

    service.clone_repo(&binding.id).await.expect("a clone");
    let listed = files
        .list_directory(&binding.volume_id, &tenant, OWNER, "/")
        .await
        .expect("the volume is listed");
    assert!(
        listed.iter().any(|entry| entry.name == "README.md"),
        "the file service does not list the repository's file: {listed:?}"
    );
    let read = files
        .read_file(&binding.volume_id, &tenant, OWNER, "/README.md")
        .await
        .expect("the repository's file is read");
    assert_eq!(read.data, b"first\n");

    storage
        .write_new_file(
            &format!("{volume_path}/README.md"),
            0o644,
            bytes::Bytes::from_static(b"first, and changed\n"),
        )
        .await
        .expect("a change through the storage");
    let diff = service
        .diff(&binding.id, &tenant, OWNER, false)
        .await
        .expect("a diff");
    assert!(diff.contains("first, and changed"), "{diff}");
    let made = service
        .commit(&binding.id, &tenant, OWNER, "m", "A", "a@example.invalid")
        .await
        .expect("a commit");
    let head = git2::Repository::open(&folder)
        .unwrap()
        .head()
        .unwrap()
        .target()
        .unwrap();
    assert_eq!(head.to_string(), made);

    commit_file(&upstream, "second.txt", "second\n");
    service
        .refresh_repo(&binding.id, &tenant, OWNER)
        .await
        .expect("a refresh");
    let read = files
        .read_file(&binding.volume_id, &tenant, OWNER, "/second.txt")
        .await
        .expect("the file a refresh brought is read");
    assert_eq!(read.data, b"second\n");

    let deleted = service
        .delete_binding(&binding.id, &tenant, OWNER)
        .await
        .expect("a delete");
    assert_eq!(deleted, VolumeDeletion::Deleted);
    assert!(!folder.exists(), "the repository's folder is left behind");
}

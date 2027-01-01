// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A repository request that names a team's workspace acts in that workspace,
//! and one that names none acts in the person's own (AEGIS ADR-111, ADR-136
//! G2).
//!
//! Every route of [`git_repos_router`] is driven over HTTP through the
//! daemon's real authentication stack, over a service whose stores are in
//! memory. No git host is reached: the repositories name a host that does not
//! resolve, so what is read is only which workspace a route looks in.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use axum::extract::{Extension, State};
use axum::Json;
use reqwest::Method;
use serde_json::{json, Value};

use aegis_orchestrator_core::application::git_clone_executor::GitCloneExecutor;
use aegis_orchestrator_core::application::git_repo_service::{
    CreateGitRepoCommand, GitRepoService,
};
use aegis_orchestrator_core::application::user_volume_service::UserVolumeService;
use aegis_orchestrator_core::application::volume_manager::VolumeService;
use aegis_orchestrator_core::domain::events::StorageEvent;
use aegis_orchestrator_core::domain::fsal::{AegisFSAL, EventPublisher};
use aegis_orchestrator_core::domain::git_repo::{
    GitRepoBinding, GitRepoBindingId, GitRepoBindingRepository, GitRepoStatus,
};
use aegis_orchestrator_core::domain::iam::ZaruTier;
use aegis_orchestrator_core::domain::repository::{RepositoryError, VolumeRepository};
use aegis_orchestrator_core::domain::runtime::InstanceId;
use aegis_orchestrator_core::domain::team::{
    Membership, MembershipRepository, MembershipRole, Team, TeamRepository,
};
use aegis_orchestrator_core::domain::tenancy::TenantTier;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::volume::{
    AccessMode, StorageClass, StorageTierLimits, Volume, VolumeBackend, VolumeId, VolumeMount,
    VolumeOwnership, VolumeStatus,
};
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::InMemoryVolumeRepository;
use aegis_orchestrator_core::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
use aegis_orchestrator_core::infrastructure::storage::LocalHostStorageProvider;
use aegis_orchestrator_core::presentation::keycloak_auth::ScopeGuard;

use super::{create_git_repo, git_repos_router, GitReposState};
use crate::daemon::handlers::test_support::{
    consumer, identity_provider, serve_with_teams, Memberships, Teams,
};

const MEMBER: &str = "5a2e0000-team-member";
const SECOND_MEMBER: &str = "6c1d0000-second-member";
const OUTSIDER: &str = "7b3f0000-not-a-member";
const SCOPES: &str = "volume:read volume:write";

/// How a binding is saved: once `turn` is free, and not when `refused`.
#[derive(Default)]
struct Saving {
    /// Told of each save as it is asked for.
    asked: tokio::sync::Notify,
    turn: tokio::sync::Mutex<()>,
    refused: std::sync::atomic::AtomicBool,
}

/// The bindings, in memory, and the volumes that say whose each one is.
struct Bindings(
    RwLock<HashMap<GitRepoBindingId, GitRepoBinding>>,
    Arc<InMemoryVolumeRepository>,
    Saving,
);

impl Bindings {
    fn in_tenant(&self, tenant: &TenantId) -> Vec<GitRepoBinding> {
        self.0
            .read()
            .unwrap()
            .values()
            .filter(|b| &b.tenant_id == tenant)
            .cloned()
            .collect()
    }
}

#[async_trait]
impl GitRepoBindingRepository for Bindings {
    async fn save(&self, binding: &GitRepoBinding) -> Result<(), RepositoryError> {
        self.2.asked.notify_one();
        let _turn = self.2.turn.lock().await;
        if self.2.refused.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(RepositoryError::Database("not reachable".to_string()));
        }
        self.0.write().unwrap().insert(binding.id, binding.clone());
        Ok(())
    }
    async fn find_by_id(
        &self,
        id: &GitRepoBindingId,
    ) -> Result<Option<GitRepoBinding>, RepositoryError> {
        Ok(self.0.read().unwrap().get(id).cloned())
    }
    async fn find_by_owner(
        &self,
        tenant: &TenantId,
        _: &str,
    ) -> Result<Vec<GitRepoBinding>, RepositoryError> {
        Ok(self.in_tenant(tenant))
    }
    async fn find_by_volume_id(
        &self,
        _: &VolumeId,
    ) -> Result<Option<GitRepoBinding>, RepositoryError> {
        Ok(None)
    }
    async fn find_by_webhook_lookup_hash(
        &self,
        _: &str,
    ) -> Result<Option<GitRepoBinding>, RepositoryError> {
        Ok(None)
    }
    async fn count_by_owner(&self, tenant: &TenantId, owner: &str) -> Result<u32, RepositoryError> {
        let volumes = self.1.find_by_owner(tenant, owner).await?;
        Ok(self
            .in_tenant(tenant)
            .iter()
            .filter(|b| volumes.iter().any(|v| v.id == b.volume_id))
            .count() as u32)
    }
    async fn find_interrupted(
        &self,
        _: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<GitRepoBinding>, RepositoryError> {
        Ok(Vec::new())
    }
    async fn claim_interrupted(
        &self,
        _: &GitRepoBindingId,
        _: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<u32>, RepositoryError> {
        Ok(None)
    }
    async fn renew_lease(&self, _: &GitRepoBindingId) -> Result<bool, RepositoryError> {
        Ok(false)
    }
    async fn delete(&self, id: &GitRepoBindingId) -> Result<(), RepositoryError> {
        self.0.write().unwrap().remove(id);
        Ok(())
    }
}

/// Makes each volume a directory of its own under `root`.
struct Directories {
    volumes: Arc<InMemoryVolumeRepository>,
    root: std::path::PathBuf,
}

#[async_trait]
impl VolumeService for Directories {
    async fn create_volume(
        &self,
        name: String,
        tenant_id: TenantId,
        storage_class: StorageClass,
        size_limit_mb: u64,
        ownership: VolumeOwnership,
    ) -> anyhow::Result<VolumeId> {
        let id = VolumeId::new();
        let path = self.root.join(id.0.to_string());
        std::fs::create_dir_all(&path)?;
        self.volumes
            .save(&Volume {
                id,
                name,
                tenant_id,
                storage_class,
                backend: VolumeBackend::HostPath { path },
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
        self.volumes
            .find_by_id(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("no such volume"))
    }
    async fn list_volumes_by_tenant(&self, tenant_id: TenantId) -> anyhow::Result<Vec<Volume>> {
        Ok(self.volumes.find_by_tenant(tenant_id).await?)
    }
    async fn list_volumes_by_ownership(
        &self,
        ownership: &VolumeOwnership,
    ) -> anyhow::Result<Vec<Volume>> {
        Ok(self.volumes.find_by_ownership(ownership).await?)
    }
    async fn attach_volume(
        &self,
        _: VolumeId,
        _: InstanceId,
        _: std::path::PathBuf,
        _: AccessMode,
    ) -> anyhow::Result<VolumeMount> {
        anyhow::bail!("nothing is attached here")
    }
    async fn detach_volume(&self, _: VolumeId, _: InstanceId) -> anyhow::Result<()> {
        anyhow::bail!("nothing is attached here")
    }
    async fn delete_volume(&self, id: VolumeId) -> anyhow::Result<()> {
        self.volumes.delete(id).await?;
        Ok(())
    }
    async fn get_volume_usage(&self, _: VolumeId) -> anyhow::Result<u64> {
        Ok(0)
    }
    async fn cleanup_expired_volumes(&self) -> anyhow::Result<usize> {
        Ok(0)
    }
    async fn create_volumes_for_execution(
        &self,
        _: aegis_orchestrator_core::domain::execution::ExecutionId,
        _: TenantId,
        _: &[aegis_orchestrator_core::domain::agent::VolumeSpec],
        _: &str,
    ) -> anyhow::Result<Vec<Volume>> {
        Ok(Vec::new())
    }
    async fn persist_external_volume(
        &self,
        _: VolumeId,
        _: String,
        _: TenantId,
        _: String,
        _: u64,
        _: VolumeOwnership,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

struct Unpublished;

#[async_trait]
impl EventPublisher for Unpublished {
    async fn publish_storage_event(&self, _: StorageEvent) {}
}

/// The routes served over a service of their own; `MEMBER` and
/// `SECOND_MEMBER` are active members of `team`, `OUTSIDER` of none.
struct Served {
    base: String,
    service: Arc<GitRepoService>,
    bindings: Arc<Bindings>,
    team: Team,
    _root: tempfile::TempDir,
}

async fn serve_repositories() -> Served {
    let root = tempfile::tempdir().expect("a directory for the volumes");
    let event_bus = Arc::new(EventBus::new(64));
    let volumes = Arc::new(InMemoryVolumeRepository::new());
    let user_volumes = Arc::new(UserVolumeService::new(
        volumes.clone() as Arc<dyn VolumeRepository>,
        Arc::new(Directories {
            volumes: volumes.clone(),
            root: root.path().join("volumes"),
        }) as Arc<dyn VolumeService>,
        event_bus.clone(),
        StorageTierLimits::default(),
    ));
    let secrets = Arc::new(SecretsManager::from_store(
        Arc::new(TestSecretStore::new()),
        event_bus.clone(),
    ));
    let fsal = Arc::new(AegisFSAL::new(
        Arc::new(LocalHostStorageProvider::new(root.path().join("storage")).unwrap()),
        volumes.clone() as Arc<dyn VolumeRepository>,
        Arc::new(parking_lot::RwLock::new(HashMap::new())),
        Arc::new(Unpublished),
    ));
    let clone_executor = Arc::new(GitCloneExecutor::new(secrets.clone(), fsal, None));
    let bindings = Arc::new(Bindings(RwLock::default(), volumes, Saving::default()));
    let team =
        Team::provision("Platform".into(), MEMBER.into(), TenantTier::Business).expect("a team");
    let teams: Arc<dyn TeamRepository> = Arc::new(Teams(vec![team.clone()]));
    let memberships: Arc<dyn MembershipRepository> = Arc::new(Memberships(vec![
        Membership::new_active(team.id, MEMBER.into(), MembershipRole::Member),
        Membership::new_active(team.id, SECOND_MEMBER.into(), MembershipRole::Member),
    ]));
    let service = GitRepoService::new(
        bindings.clone() as Arc<dyn GitRepoBindingRepository>,
        user_volumes,
        clone_executor,
        secrets,
        event_bus,
    )
    .with_team_members(teams.clone(), memberships.clone())
    .shared();
    let base = serve_with_teams(
        git_repos_router(GitReposState {
            service: Some(service.clone()),
        }),
        Some(identity_provider(&[
            ("member", consumer(MEMBER), SCOPES),
            ("second", consumer(SECOND_MEMBER), SCOPES),
            ("outsider", consumer(OUTSIDER), SCOPES),
        ])),
        Some(memberships),
        Some(teams),
    )
    .await;
    Served {
        base,
        service,
        bindings,
        team,
        _root: root,
    }
}

impl Served {
    /// A repository of `MEMBER`'s, kept in `tenant`.
    async fn repository_in(&self, tenant: &TenantId, label: &str) -> GitRepoBinding {
        self.service
            .create_binding(CreateGitRepoCommand::new(
                tenant.clone(),
                MEMBER,
                ZaruTier::Enterprise,
                "https://git.example.invalid/o/r.git",
                label,
            ))
            .await
            .expect("a repository is created")
    }

    /// One request as `bearer`, naming `workspace` in `X-Tenant-Id` as Zaru
    /// Web does while a team is active: its status and JSON body.
    async fn call(
        &self,
        bearer: &str,
        workspace: Option<&TenantId>,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut request = reqwest::Client::new()
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(bearer);
        if let Some(workspace) = workspace {
            request = request.header("X-Tenant-Id", workspace.as_str());
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.expect("loopback request");
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or(Value::Null))
    }
}

/// The seven routes that name one repository, the one that removes it last.
fn routes_of(id: &GitRepoBindingId) -> Vec<(&'static str, Method, String, Option<Value>)> {
    let one = format!("/v1/storage/git/{}", id.0);
    vec![
        ("read", Method::GET, one.clone(), None),
        (
            "change",
            Method::PATCH,
            one.clone(),
            Some(json!({ "note": "docs" })),
        ),
        ("refresh", Method::POST, format!("{one}/refresh"), None),
        (
            "commit",
            Method::POST,
            format!("{one}/commit"),
            Some(json!({ "message": "m" })),
        ),
        ("push", Method::POST, format!("{one}/push"), Some(json!({}))),
        ("diff", Method::GET, format!("{one}/diff"), None),
        ("delete", Method::DELETE, one, None),
    ]
}

/// Each route that names a repository finds a team's only when the request
/// names that team, and the person's own only when it names none. A route
/// that found it may still refuse (nothing was cloned here): what is read is
/// that it is not answered 404.
#[tokio::test]
async fn each_route_finds_a_repository_only_in_the_workspace_the_request_names() {
    let served = serve_repositories().await;
    let team = served.team.tenant_id.clone();
    let own = TenantId::for_consumer_user(MEMBER).unwrap();
    let mut failures = Vec::new();
    for (whose, kept_in, named, other) in [
        ("the team's", &team, Some(&team), None),
        ("the person's own", &own, None, Some(&team)),
    ] {
        let label = if named.is_some() {
            "in-the-team"
        } else {
            "own"
        };
        let binding = served.repository_in(kept_in, label).await;
        for (route, method, path, body) in routes_of(&binding.id) {
            let (status, answer) = served.call("member", other, method, &path, body).await;
            if status != 404 {
                failures.push(format!(
                    "{route}: {whose} repository was reached from the other workspace: {status} {answer}"
                ));
            }
        }
        // Kept, whatever a route in the other workspace answered.
        served.bindings.save(&binding).await.unwrap();
        for (route, method, path, body) in routes_of(&binding.id) {
            let (status, answer) = served.call("member", named, method, &path, body).await;
            if matches!(status, 401 | 403 | 404) {
                failures.push(format!(
                    "{route}: {whose} repository was not found in its own workspace: {status} {answer}"
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A repository is added to the workspace the request names, and to the
/// person's own when it names none. Without a ref, or with `null` for it, it
/// is on its own default branch.
#[tokio::test]
async fn a_repository_is_added_to_the_workspace_the_request_names() {
    let served = serve_repositories().await;
    let team = served.team.tenant_id.clone();
    let own = TenantId::for_consumer_user(MEMBER).unwrap();
    let mut failures = Vec::new();
    for (named, expected, body) in [
        (
            Some(&team),
            &team,
            json!({
                "repo_url": "https://git.example.invalid/o/r.git",
                "label": "added",
            }),
        ),
        (
            None,
            &own,
            json!({
                "repo_url": "https://git.example.invalid/o/r.git",
                "label": "added",
                "git_ref": null,
            }),
        ),
    ] {
        let (status, answer) = served
            .call("member", named, Method::POST, "/v1/storage/git", Some(body))
            .await;
        if status != 201 || answer["tenant_id"] != json!(expected) {
            failures.push(format!(
                "naming {named:?}: expected 201 in {expected:?}, got {status} {answer}"
            ));
        }
        if answer["git_ref"] != json!({ "DefaultBranch": {} }) {
            failures.push(format!(
                "naming {named:?}: expected the default branch, got {answer}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A request whose caller goes away while its repository is being stored is
/// carried to its end: the repository is stored and its clone begun, or, when
/// it cannot be stored, the volume made for it is deleted.
#[tokio::test]
async fn a_request_that_is_cut_off_is_carried_to_its_end() {
    let own = TenantId::for_consumer_user(MEMBER).unwrap();
    let mut failures = Vec::new();
    for refused in [false, true] {
        let served = serve_repositories().await;
        let saving = &served.bindings.2;
        saving
            .refused
            .store(refused, std::sync::atomic::Ordering::SeqCst);
        let turn = saving.turn.lock().await;
        let state = GitReposState {
            service: Some(served.service.clone()),
        };
        let body = serde_json::from_value(json!({
            "repo_url": "https://git.example.invalid/o/r.git",
            "label": "added",
        }))
        .expect("a request's body");
        let request = tokio::spawn(async move {
            create_git_repo(
                State(state),
                ScopeGuard(vec!["volume:write".to_string()]),
                Some(Extension(consumer(MEMBER))),
                None,
                Json(body),
            )
            .await
            .is_ok()
        });
        tokio::time::timeout(std::time::Duration::from_secs(10), saving.asked.notified())
            .await
            .expect("the repository is being stored");
        // What a server does with a request whose client is gone.
        request.abort();
        assert!(request.await.is_err(), "the request is cut off");
        drop(turn);

        let mut left = (0, Vec::new());
        let mut ended = false;
        for _ in 0..100 {
            let volumes = served.bindings.1.find_by_owner(&own, MEMBER).await.unwrap();
            let stored: Vec<GitRepoStatus> = served
                .bindings
                .in_tenant(&own)
                .into_iter()
                .map(|b| b.status)
                .collect();
            ended = if refused {
                volumes.is_empty() && stored.is_empty()
            } else {
                volumes.len() == 1 && stored.len() == 1 && stored[0] != GitRepoStatus::Pending
            };
            left = (volumes.len(), stored);
            if ended {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        if !ended {
            failures.push(format!(
                "refused: {refused}: {} volumes and the repositories {:?} are left",
                left.0, left.1
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The list holds the repositories of the workspace the request names, and
/// no other's.
#[tokio::test]
async fn the_list_holds_the_repositories_of_the_workspace_the_request_names() {
    let served = serve_repositories().await;
    let team = served.team.tenant_id.clone();
    let own = TenantId::for_consumer_user(MEMBER).unwrap();
    let in_team = served.repository_in(&team, "in-the-team").await;
    let personal = served.repository_in(&own, "own").await;
    let mut failures = Vec::new();
    for (named, expected) in [(Some(&team), &in_team), (None, &personal)] {
        let (status, answer) = served
            .call("member", named, Method::GET, "/v1/storage/git", None)
            .await;
        let ids: Vec<&Value> = answer
            .as_array()
            .map(|rows| rows.iter().map(|row| &row["id"]).collect())
            .unwrap_or_default();
        if status != 200 || ids != [&json!(expected.id.0)] {
            failures.push(format!(
                "naming {named:?}: expected {} alone, got {status} {answer}",
                expected.id.0
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A plan's number of repositories is each person's own: in one team, two
/// people on Free (one repository) each add theirs, and a second one of the
/// same person's is refused.
#[tokio::test]
async fn a_plan_counts_the_persons_own_repositories() {
    let served = serve_repositories().await;
    let team = served.team.tenant_id.clone();
    let mut failures = Vec::new();
    for (bearer, label, expected) in [
        ("member", "first", 201),
        ("member", "one-more", 422),
        ("second", "theirs", 201),
    ] {
        let (status, answer) = served
            .call(
                bearer,
                Some(&team),
                Method::POST,
                "/v1/storage/git",
                Some(json!({
                    "repo_url": "https://git.example.invalid/o/r.git",
                    "label": label,
                })),
            )
            .await;
        if status != expected {
            failures.push(format!(
                "{bearer} adds {label}: expected {expected}, got {status} {answer}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A repository is its owner's: another member of the same team is answered
/// 404 on every route that names it, has an empty list, and it is kept.
#[tokio::test]
async fn another_member_finds_only_their_own_repositories() {
    let served = serve_repositories().await;
    let team = served.team.tenant_id.clone();
    let binding = served.repository_in(&team, "in-the-team").await;
    let mut failures = Vec::new();
    for (route, method, path, body) in routes_of(&binding.id) {
        let (status, answer) = served
            .call("second", Some(&team), method, &path, body)
            .await;
        if status != 404 {
            failures.push(format!("{route}: expected 404, got {status} {answer}"));
        }
    }
    let (status, answer) = served
        .call("second", Some(&team), Method::GET, "/v1/storage/git", None)
        .await;
    if status != 200 || answer != json!([]) {
        failures.push(format!("list: expected none, got {status} {answer}"));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    let kept: Vec<GitRepoBindingId> = served
        .bindings
        .in_tenant(&team)
        .iter()
        .map(|b| b.id)
        .collect();
    assert_eq!(kept, vec![binding.id]);
}

/// A person who is no member of the team is refused 403 on every route that
/// names it, and nothing is made or removed.
#[tokio::test]
async fn a_non_member_is_refused_on_every_route_that_names_the_team() {
    let served = serve_repositories().await;
    let team = served.team.tenant_id.clone();
    let binding = served.repository_in(&team, "in-the-team").await;
    let mut routes = routes_of(&binding.id);
    routes.push(("list", Method::GET, "/v1/storage/git".to_string(), None));
    routes.push((
        "create",
        Method::POST,
        "/v1/storage/git".to_string(),
        Some(json!({
            "repo_url": "https://git.example.invalid/o/r.git",
            "label": "added",
        })),
    ));
    let mut failures = Vec::new();
    for (route, method, path, body) in routes {
        let (status, answer) = served
            .call("outsider", Some(&team), method, &path, body)
            .await;
        if status != 403 || answer["error"] != "not_a_team_member" {
            failures.push(format!("{route}: {status} {answer}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    let kept: Vec<GitRepoBindingId> = served
        .bindings
        .in_tenant(&team)
        .iter()
        .map(|b| b.id)
        .collect();
    assert_eq!(kept, vec![binding.id]);
}

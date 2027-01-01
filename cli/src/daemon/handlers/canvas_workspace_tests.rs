// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A canvas request that names a team's workspace acts in that workspace,
//! and one that names none acts in the person's own; a session is seen,
//! changed and ended by the person who opened it (AEGIS ADR-106, ADR-111).
//!
//! Every route of [`canvas_router`] is driven over HTTP through the daemon's
//! real authentication stack, over a service whose stores are in memory.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use reqwest::Method;
use serde_json::{json, Value};

use aegis_orchestrator_core::application::canvas_service::{
    CanvasService, CreateCanvasSessionCommand, StandardCanvasService,
};
use aegis_orchestrator_core::application::user_volume_service::UserVolumeService;
use aegis_orchestrator_core::application::volume_manager::VolumeService;
use aegis_orchestrator_core::domain::canvas::{
    CanvasSession, CanvasSessionId, CanvasSessionRepository, CanvasSessionStatus, ConversationId,
    WorkspaceMode,
};
use aegis_orchestrator_core::domain::git_repo::{
    CloneStrategy, GitRef, GitRepoBinding, GitRepoBindingId, GitRepoBindingRepository,
};
use aegis_orchestrator_core::domain::iam::ZaruTier;
use aegis_orchestrator_core::domain::repository::{RepositoryError, VolumeRepository};
use aegis_orchestrator_core::domain::team::Team;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::volume::{
    StorageClass, StorageTierLimits, VolumeId, VolumeOwnership,
};
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::InMemoryVolumeRepository;

use super::{canvas_router, CanvasState};
use crate::daemon::handlers::workspace_test_support::{
    call, own_workspace, serve_in_a_team, Directories, MEMBER,
};

/// How the store answers a save.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Save {
    Kept,
    /// Nothing is stored.
    Refused,
    /// The session is stored, and the caller is told that it is not.
    AnswerLost,
}

/// The sessions, in memory, and the volumes that say whose each one is.
struct Sessions {
    sessions: RwLock<HashMap<CanvasSessionId, CanvasSession>>,
    volumes: Arc<InMemoryVolumeRepository>,
    save: RwLock<Save>,
    /// Told of each save as it is asked for.
    asked: tokio::sync::Notify,
    /// A save waits while somebody else has it.
    turn: tokio::sync::Mutex<()>,
}

impl Sessions {
    async fn is_owned(&self, session: &CanvasSession, tenant: &TenantId, owner: &str) -> bool {
        let volume = self.volumes.find_by_id(session.workspace_volume_id).await;
        &session.tenant_id == tenant
            && volume
                .unwrap()
                .is_some_and(|v| v.ownership == VolumeOwnership::persistent(owner))
    }
}

#[async_trait]
impl CanvasSessionRepository for Sessions {
    async fn save(&self, session: &CanvasSession) -> Result<(), RepositoryError> {
        self.asked.notify_one();
        let _turn = self.turn.lock().await;
        let save = *self.save.read().unwrap();
        if save != Save::Refused {
            self.sessions
                .write()
                .unwrap()
                .insert(session.id, session.clone());
        }
        if save != Save::Kept {
            return Err(RepositoryError::Database("the store is away".to_string()));
        }
        Ok(())
    }
    async fn find_by_id(
        &self,
        id: &CanvasSessionId,
    ) -> Result<Option<CanvasSession>, RepositoryError> {
        Ok(self.sessions.read().unwrap().get(id).cloned())
    }
    async fn find_by_conversation_id(
        &self,
        _: &ConversationId,
    ) -> Result<Option<CanvasSession>, RepositoryError> {
        Ok(None)
    }
    async fn find_owned(
        &self,
        id: &CanvasSessionId,
        tenant: &TenantId,
        owner: &str,
    ) -> Result<Option<CanvasSession>, RepositoryError> {
        let Some(session) = self.find_by_id(id).await? else {
            return Ok(None);
        };
        let owned = self.is_owned(&session, tenant, owner).await;
        Ok(owned.then_some(session))
    }
    async fn find_by_owner(
        &self,
        tenant: &TenantId,
        owner: &str,
        include_archived: bool,
    ) -> Result<Vec<CanvasSession>, RepositoryError> {
        let all: Vec<CanvasSession> = self.sessions.read().unwrap().values().cloned().collect();
        let mut found = Vec::new();
        for session in all {
            let shown = include_archived || !session.archived;
            if shown && self.is_owned(&session, tenant, owner).await {
                found.push(session);
            }
        }
        Ok(found)
    }
    async fn delete(&self, id: &CanvasSessionId) -> Result<(), RepositoryError> {
        self.sessions.write().unwrap().remove(id);
        Ok(())
    }
}

/// The repositories, in memory; only looked up by id here.
#[derive(Default)]
struct Bindings(RwLock<HashMap<GitRepoBindingId, GitRepoBinding>>);

#[async_trait]
impl GitRepoBindingRepository for Bindings {
    async fn save(&self, binding: &GitRepoBinding) -> Result<(), RepositoryError> {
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
        _: &TenantId,
        _: &str,
    ) -> Result<Vec<GitRepoBinding>, RepositoryError> {
        Ok(Vec::new())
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
    async fn count_by_owner(&self, _: &TenantId, _: &str) -> Result<u32, RepositoryError> {
        Ok(0)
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

struct Served {
    base: String,
    team: Team,
    service: Arc<dyn CanvasService>,
    sessions: Arc<Sessions>,
    bindings: Arc<Bindings>,
    directories: Arc<Directories>,
    _root: tempfile::TempDir,
}

async fn serve_canvas() -> Served {
    let root = tempfile::tempdir().expect("a directory for the volumes");
    let event_bus = Arc::new(EventBus::new(64));
    let volumes = Arc::new(InMemoryVolumeRepository::new());
    let sessions = Arc::new(Sessions {
        sessions: RwLock::default(),
        volumes: volumes.clone(),
        save: RwLock::new(Save::Kept),
        asked: tokio::sync::Notify::new(),
        turn: tokio::sync::Mutex::new(()),
    });
    let bindings = Arc::new(Bindings::default());
    let directories = Arc::new(Directories {
        volumes,
        root: root.path().join("volumes"),
    });
    let service: Arc<dyn CanvasService> = Arc::new(StandardCanvasService::new(
        sessions.clone() as Arc<dyn CanvasSessionRepository>,
        directories.clone() as Arc<dyn VolumeService>,
        Arc::new(UserVolumeService::new(
            directories.volumes.clone(),
            directories.clone(),
            event_bus.clone(),
            StorageTierLimits::default(),
        )),
        bindings.clone() as Arc<dyn GitRepoBindingRepository>,
        event_bus.clone(),
    ));
    let (base, team) = serve_in_a_team(
        canvas_router(CanvasState {
            service: Some(service.clone()),
            event_bus,
        }),
        "canvas:read canvas:write",
    )
    .await;
    Served {
        base,
        team,
        service,
        sessions,
        bindings,
        directories,
        _root: root,
    }
}

impl Served {
    /// A session of `MEMBER`'s, kept in `tenant`.
    async fn session_in(&self, tenant: &TenantId) -> CanvasSession {
        self.service
            .create_session(CreateCanvasSessionCommand {
                tenant_id: tenant.clone(),
                owner: MEMBER.to_string(),
                tier: ZaruTier::Enterprise,
                conversation_id: ConversationId::new(),
                workspace_mode: WorkspaceMode::Ephemeral,
                name: Some("kept".to_string()),
            })
            .await
            .expect("a session is created")
    }

    /// A cloned repository of `MEMBER`'s, kept in `tenant`.
    async fn repository_in(&self, tenant: &TenantId) -> GitRepoBindingId {
        let volume_id = self
            .directories
            .create_volume(
                "git-app".to_string(),
                tenant.clone(),
                StorageClass::persistent(),
                1,
                VolumeOwnership::persistent(MEMBER),
            )
            .await
            .unwrap();
        let mut binding = GitRepoBinding::new(
            tenant.clone(),
            None,
            "https://git.example.invalid/o/r.git".to_string(),
            GitRef::default(),
            None,
            volume_id,
            "app".to_string(),
            CloneStrategy::Libgit2,
            false,
            None,
            None,
            None,
        );
        binding.start_clone();
        binding.complete_clone("deadbeef".to_string(), 10, None);
        self.bindings.save(&binding).await.unwrap();
        binding.id
    }

    async fn listed(&self, bearer: &str, workspace: Option<&TenantId>) -> (u16, Vec<Value>) {
        let (status, answer) = call(
            &self.base,
            bearer,
            workspace,
            Method::GET,
            "/v1/canvas/sessions?archived=true",
            None,
        )
        .await;
        let ids = answer
            .as_array()
            .map(|rows| rows.iter().map(|row| row["id"].clone()).collect())
            .unwrap_or_default();
        (status, ids)
    }
}

/// The four routes that name one session, the one that ends it last.
fn routes_of(id: &CanvasSessionId) -> Vec<(&'static str, Method, String, Option<Value>)> {
    let one = format!("/v1/canvas/sessions/{}", id.0);
    vec![
        ("read", Method::GET, one.clone(), None),
        ("events", Method::GET, format!("{one}/events"), None),
        (
            "rename",
            Method::PATCH,
            one.clone(),
            Some(json!({ "name": "renamed" })),
        ),
        ("end", Method::DELETE, one, None),
    ]
}

/// The body that opens a session of the default kind, or on a repository.
fn opening(repository: Option<&GitRepoBindingId>) -> Option<Value> {
    Some(match repository {
        None => json!({ "workspace_mode": "Ephemeral" }),
        Some(id) => json!({ "workspace_mode": { "GitLinked": { "binding_id": id.0 } } }),
    })
}

/// Each route that names a session finds a team's only when the request
/// names that team, and the person's own only when it names none.
#[tokio::test]
async fn each_route_finds_a_session_only_in_the_workspace_the_request_names() {
    let served = serve_canvas().await;
    let team = served.team.tenant_id.clone();
    let own = own_workspace();
    let mut failures = Vec::new();
    for (whose, kept_in, named, other) in [
        ("the team's", &team, Some(&team), None),
        ("the person's own", &own, None, Some(&team)),
    ] {
        let session = served.session_in(kept_in).await;
        for (workspace, expected) in [(other, 404), (named, 200)] {
            for (route, method, path, body) in routes_of(&session.id) {
                let (status, answer) =
                    call(&served.base, "member", workspace, method, &path, body).await;
                if status != expected {
                    failures.push(format!(
                        "{route}: {whose} session, naming {workspace:?}: \
                         expected {expected}, got {status} {answer}"
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A session, and its workspace volume, are made in the workspace the
/// request names, and the list holds that workspace's alone.
#[tokio::test]
async fn a_session_is_opened_and_listed_in_the_workspace_the_request_names() {
    let served = serve_canvas().await;
    let team = served.team.tenant_id.clone();
    let own = own_workspace();
    let mut failures = Vec::new();
    for (named, expected) in [(Some(&team), &team), (None, &own)] {
        let (status, answer) = call(
            &served.base,
            "member",
            named,
            Method::POST,
            "/v1/canvas/sessions",
            opening(None),
        )
        .await;
        if status != 201 || answer["tenant_id"] != json!(expected.as_str()) {
            failures.push(format!("open, naming {named:?}: {status} {answer}"));
        }
        let volumes = served
            .directories
            .list_volumes_by_tenant(expected.clone())
            .await
            .unwrap();
        if volumes.len() != 1 {
            failures.push(format!(
                "open, naming {named:?}: {} volumes in {expected:?}",
                volumes.len()
            ));
        }
        let listed = served.listed("member", named).await;
        if listed != (200, vec![answer["id"].clone()]) {
            failures.push(format!("list, naming {named:?}: {listed:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A change of a session sets its name to a text, leaves it when the body
/// names none, and clears it for `null`.
#[tokio::test]
async fn a_sessions_name_is_set_by_a_text_kept_when_not_sent_and_cleared_by_null() {
    let served = serve_canvas().await;
    let session = served.session_in(&own_workspace()).await;
    let path = format!("/v1/canvas/sessions/{}", session.id.0);
    for (body, name, archived) in [
        (json!({ "name": "renamed" }), json!("renamed"), false),
        (json!({ "archived": true }), json!("renamed"), true),
        (json!({ "name": null }), Value::Null, true),
    ] {
        let (status, answer) = call(
            &served.base,
            "member",
            None,
            Method::PATCH,
            &path,
            Some(body.clone()),
        )
        .await;
        assert_eq!(status, 200, "{body}: {answer}");
        assert_eq!(answer["name"], name, "{body}: {answer}");
        assert_eq!(answer["archived"], json!(archived), "{body}: {answer}");
        let kept = served
            .sessions
            .find_by_id(&session.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(json!(kept.name), name, "{body}: the name kept");
    }
}

/// A session is the person's who opened it: another member of the team is
/// answered 404 by every route that names it and does not see it listed.
#[tokio::test]
async fn another_member_finds_only_their_own_sessions() {
    let served = serve_canvas().await;
    let team = served.team.tenant_id.clone();
    let session = served.session_in(&team).await;
    let mut failures = Vec::new();
    for (route, method, path, body) in routes_of(&session.id) {
        let (status, answer) = call(&served.base, "second", Some(&team), method, &path, body).await;
        if status != 404 {
            failures.push(format!("{route}: expected 404, got {status} {answer}"));
        }
    }
    let listed = served.listed("second", Some(&team)).await;
    if listed != (200, Vec::new()) {
        failures.push(format!("list: {listed:?}"));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    let kept = served
        .sessions
        .find_by_id(&session.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(kept.name.as_deref(), Some("kept"));
    assert_ne!(kept.status, CanvasSessionStatus::Terminated);
}

/// The same holds for two people of one company's tenant, who name no
/// workspace.
#[tokio::test]
async fn a_person_of_a_companys_tenant_finds_only_their_own_sessions() {
    let served = serve_canvas().await;
    let (status, opened) = call(
        &served.base,
        "acme-one",
        None,
        Method::POST,
        "/v1/canvas/sessions",
        opening(None),
    )
    .await;
    assert_eq!(status, 201, "{opened}");
    let id = opened["id"].clone();
    let path = format!("/v1/canvas/sessions/{}", id.as_str().unwrap());
    assert_eq!(served.listed("acme-one", None).await, (200, vec![id]));
    assert_eq!(served.listed("acme-two", None).await, (200, Vec::new()));
    for (bearer, expected) in [("acme-one", 200), ("acme-two", 404)] {
        let (status, answer) = call(&served.base, bearer, None, Method::GET, &path, None).await;
        assert_eq!(status, expected, "{bearer}: {answer}");
    }
}

/// A session is opened on a repository of the person's own in the workspace
/// the request names. Any other is answered as one that does not exist.
#[tokio::test]
async fn a_session_opens_on_the_persons_own_repository_in_the_workspace_named() {
    let served = serve_canvas().await;
    let team = served.team.tenant_id.clone();
    let repository = served.repository_in(&team).await;
    let unknown = GitRepoBindingId(uuid::Uuid::new_v4());
    let mut failures = Vec::new();
    for (who, bearer, named, id, expected) in [
        ("its owner", "member", Some(&team), &repository, 201),
        ("its owner, elsewhere", "member", None, &repository, 404),
        ("another member", "second", Some(&team), &repository, 404),
        ("no such", "second", Some(&team), &unknown, 404),
    ] {
        let (status, answer) = call(
            &served.base,
            bearer,
            named,
            Method::POST,
            "/v1/canvas/sessions",
            opening(Some(id)),
        )
        .await;
        let absent = json!({ "error": format!("git repo binding not found: {id}") });
        if status != expected || (expected == 404 && answer != absent) {
            failures.push(format!("{who}: expected {expected}, got {status} {answer}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Opens a session of `MEMBER`'s, who is on Pro, in their own workspace.
async fn open(served: &Served, mode: Value) -> (u16, Value) {
    call(
        &served.base,
        "member",
        None,
        Method::POST,
        "/v1/canvas/sessions",
        Some(json!({ "workspace_mode": mode })),
    )
    .await
}

/// How many volumes `MEMBER` has in their own workspace by the quota's count.
async fn counted(served: &Served) -> u32 {
    let volumes = &served.directories.volumes;
    volumes
        .count_by_owner(&own_workspace(), MEMBER)
        .await
        .unwrap()
}

/// A session whose volume goes with it takes nothing of the person's quota.
#[tokio::test]
async fn an_ephemeral_session_leaves_the_quota_as_it_was() {
    let served = serve_canvas().await;
    let (status, answer) = open(&served, json!("Ephemeral")).await;
    assert_eq!(status, 201, "{answer}");
    assert_eq!(counted(&served).await, 0);
}

/// A session on a kept volume is counted, and is refused, with nothing made,
/// under a name the person has already and past the volumes of their plan.
#[tokio::test]
async fn a_persistent_session_is_held_to_the_quota() {
    let served = serve_canvas().await;
    let kept = |n: u32| json!({ "Persistent": { "volume_label": format!("project-{n}") } });
    let (status, answer) = open(&served, kept(1)).await;
    assert_eq!(status, 201, "{answer}");
    assert_eq!(counted(&served).await, 1);

    let (status, answer) = open(&served, kept(1)).await;
    assert_eq!(status, 409, "a name used twice: {answer}");
    assert_eq!(
        answer["error"],
        json!("volume with name 'project-1' already exists")
    );

    for n in 2..=10 {
        let (status, answer) = open(&served, kept(n)).await;
        assert_eq!(status, 201, "volume {n} of 10: {answer}");
    }
    let (status, answer) = open(&served, kept(11)).await;
    assert_eq!(status, 422, "one more than Pro has: {answer}");
    assert_eq!(
        answer["error"],
        json!("volume count quota exceeded for tier")
    );
    assert_eq!(counted(&served).await, 10);
    assert_eq!(served.sessions.sessions.read().unwrap().len(), 10);
}

/// The volumes `MEMBER` has in their own workspace, without the deleted ones.
async fn volumes_of_member(served: &Served) -> Vec<VolumeId> {
    let volumes = &served.directories.volumes;
    volumes
        .find_by_owner(&own_workspace(), MEMBER)
        .await
        .unwrap()
        .iter()
        .map(|volume| volume.id)
        .collect()
}

/// A session that cannot be saved leaves neither itself nor the volume made
/// for it, and the same request sent again opens one.
#[tokio::test]
async fn a_session_that_cannot_be_saved_leaves_no_volume_behind() {
    let mut failures = Vec::new();
    for mode in [
        json!("Ephemeral"),
        json!({ "Persistent": { "volume_label": "project" } }),
    ] {
        for save in [Save::Refused, Save::AnswerLost] {
            let served = serve_canvas().await;
            *served.sessions.save.write().unwrap() = save;
            let (status, answer) = open(&served, mode.clone()).await;
            if status != 500 {
                failures.push(format!("{mode}, {save:?}: {status} {answer}"));
            }
            let volumes = volumes_of_member(&served).await.len();
            let sessions = served.sessions.sessions.read().unwrap().len();
            if (volumes, sessions) != (0, 0) {
                failures.push(format!(
                    "{mode}, {save:?}: {volumes} volumes and {sessions} sessions are left"
                ));
            }

            *served.sessions.save.write().unwrap() = Save::Kept;
            let (status, answer) = open(&served, mode.clone()).await;
            if status != 201 {
                failures.push(format!("{mode}, {save:?}, again: {status} {answer}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A request whose caller goes away while its session is being saved leaves no
/// volume without a session: the session is saved all the same, or, when it
/// cannot be, its volume is deleted.
#[tokio::test]
async fn a_request_that_is_cut_off_leaves_no_volume_without_a_session() {
    let mut failures = Vec::new();
    for mode in [
        WorkspaceMode::Ephemeral,
        WorkspaceMode::Persistent {
            volume_label: "project".to_string(),
        },
    ] {
        for (save, expected) in [(Save::Kept, (1, 1)), (Save::Refused, (0, 0))] {
            let served = serve_canvas().await;
            *served.sessions.save.write().unwrap() = save;
            let turn = served.sessions.turn.lock().await;
            let service = served.service.clone();
            let cmd = CreateCanvasSessionCommand {
                tenant_id: own_workspace(),
                owner: MEMBER.to_string(),
                tier: ZaruTier::Pro,
                conversation_id: ConversationId::new(),
                workspace_mode: mode.clone(),
                name: None,
            };
            let request = tokio::spawn(async move { service.create_session(cmd).await });
            served.sessions.asked.notified().await;
            // What a server does with a request whose client is gone.
            request.abort();
            assert!(request.await.is_err(), "the request is cut off");
            drop(turn);

            let mut left = (0, 0);
            for _ in 0..100 {
                let volumes = volumes_of_member(&served).await.len();
                left = (volumes, served.sessions.sessions.read().unwrap().len());
                if left == expected {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            if left != expected {
                failures.push(format!(
                    "{mode:?}, {save:?}: {} volumes and {} sessions are left",
                    left.0, left.1
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A session that is refused once its volume is made leaves no volume either.
#[tokio::test]
async fn a_session_on_a_volume_without_a_name_leaves_no_volume_behind() {
    let served = serve_canvas().await;
    let unnamed = json!({ "Persistent": { "volume_label": " " } });
    let (status, answer) = open(&served, unnamed).await;
    assert_eq!(status, 400, "{answer}");
    assert_eq!(volumes_of_member(&served).await, Vec::new());
}

/// The volume of a repository was there before the session, and stays when
/// the session cannot be saved.
#[tokio::test]
async fn a_repositorys_volume_stays_when_its_session_cannot_be_saved() {
    for save in [Save::Refused, Save::AnswerLost] {
        let served = serve_canvas().await;
        let repository = served.repository_in(&own_workspace()).await;
        let before = volumes_of_member(&served).await;
        assert_eq!(before.len(), 1);
        let linked = json!({ "GitLinked": { "binding_id": repository.0 } });

        *served.sessions.save.write().unwrap() = save;
        let (status, answer) = open(&served, linked.clone()).await;
        assert_eq!(status, 500, "{save:?}: {answer}");
        assert_eq!(volumes_of_member(&served).await, before, "{save:?}");

        *served.sessions.save.write().unwrap() = Save::Kept;
        let (status, answer) = open(&served, linked).await;
        assert_eq!(status, 201, "{save:?}, again: {answer}");
    }
}

/// A person who is no member of the team is refused 403 on every route that
/// names it.
#[tokio::test]
async fn a_non_member_is_refused_on_every_route_that_names_the_team() {
    let served = serve_canvas().await;
    let team = served.team.tenant_id.clone();
    let session = served.session_in(&team).await;
    let mut routes = routes_of(&session.id);
    let all = "/v1/canvas/sessions".to_string();
    routes.push(("list", Method::GET, all.clone(), None));
    routes.push(("open", Method::POST, all, opening(None)));
    let mut failures = Vec::new();
    for (route, method, path, body) in routes {
        let (status, answer) =
            call(&served.base, "outsider", Some(&team), method, &path, body).await;
        if status != 403 || answer["error"] != "not_a_team_member" {
            failures.push(format!("{route}: {status} {answer}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert_eq!(served.sessions.sessions.read().unwrap().len(), 1);
}

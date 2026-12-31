// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A volume request that names a team's workspace acts in that workspace,
//! and one that names none acts in the person's own (AEGIS ADR-111,
//! ADR-079).
//!
//! Every route of [`volumes_router`] is driven over HTTP through the
//! daemon's real authentication stack. The volumes are empty, so what is
//! read of a file route is only whether it reached the volume: a volume of
//! another workspace, or of another person, is answered as one that does not
//! exist, before the file is looked for.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use reqwest::Method;
use serde_json::{json, Value};

use aegis_orchestrator_core::application::file_operations_service::FileOperationsService;
use aegis_orchestrator_core::application::user_volume_service::{
    UserVolumeService, CHAT_ATTACHMENTS_VOLUME_NAME,
};
use aegis_orchestrator_core::application::volume_manager::{
    CreateUserVolumeCommand, VolumeService,
};
use aegis_orchestrator_core::domain::events::StorageEvent;
use aegis_orchestrator_core::domain::fsal::{AegisFSAL, EventPublisher};
use aegis_orchestrator_core::domain::iam::ZaruTier;
use aegis_orchestrator_core::domain::repository::VolumeRepository;
use aegis_orchestrator_core::domain::team::Team;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::volume::{StorageTierLimits, Volume, VolumeId, VolumeStatus};
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::{
    InMemoryAgentRepository, InMemoryExecutionRepository, InMemoryVolumeRepository,
};
use aegis_orchestrator_core::infrastructure::storage::LocalHostStorageProvider;

use super::{volumes_router, VolumesState};
use crate::daemon::handlers::workspace_test_support::{
    call, own_workspace, serve_in_a_team, Directories, MEMBER,
};

struct Unpublished;

#[async_trait]
impl EventPublisher for Unpublished {
    async fn publish_storage_event(&self, _: StorageEvent) {}
}

struct Served {
    base: String,
    team: Team,
    service: Arc<UserVolumeService>,
    volumes: Arc<InMemoryVolumeRepository>,
    _root: tempfile::TempDir,
}

async fn serve_volumes() -> Served {
    let root = tempfile::tempdir().expect("a directory for the volumes");
    let volumes = Arc::new(InMemoryVolumeRepository::new());
    let service = Arc::new(UserVolumeService::new(
        volumes.clone() as Arc<dyn VolumeRepository>,
        Arc::new(Directories {
            volumes: volumes.clone(),
            root: root.path().join("volumes"),
        }) as Arc<dyn VolumeService>,
        Arc::new(EventBus::new(64)),
        StorageTierLimits::default(),
    ));
    let fsal = Arc::new(AegisFSAL::new(
        Arc::new(LocalHostStorageProvider::new(root.path().join("storage")).unwrap()),
        volumes.clone() as Arc<dyn VolumeRepository>,
        Arc::new(parking_lot::RwLock::new(HashMap::new())),
        Arc::new(Unpublished),
    ));
    let files = Arc::new(FileOperationsService::new(
        fsal,
        Arc::new(InMemoryExecutionRepository::new()),
        Arc::new(InMemoryAgentRepository::new()),
    ));
    let (base, team) = serve_in_a_team(
        volumes_router(VolumesState {
            user_volume_service: service.clone(),
            file_operations_service: files,
        }),
        "volume:read volume:write",
    )
    .await;
    Served {
        base,
        team,
        service,
        volumes,
        _root: root,
    }
}

impl Served {
    /// A volume of `MEMBER`'s, kept in `tenant`.
    async fn volume_in(&self, tenant: &TenantId, label: &str) -> Volume {
        self.service
            .create_volume(CreateUserVolumeCommand {
                tenant_id: tenant.clone(),
                owner_user_id: MEMBER.to_string(),
                label: label.to_string(),
                size_limit_bytes: 1024 * 1024,
                zaru_tier: ZaruTier::Enterprise,
            })
            .await
            .expect("a volume is created")
    }

    async fn names_in(&self, tenant: &TenantId) -> Vec<String> {
        let mut names: Vec<String> = self
            .volumes
            .find_by_owner(tenant, MEMBER)
            .await
            .unwrap()
            .into_iter()
            .map(|v| v.name)
            .collect();
        names.sort();
        names
    }
}

/// What a route acts on: the volume itself, or a file in it.
#[derive(Clone, Copy, PartialEq)]
enum On {
    Volume,
    File,
}

struct Route {
    name: &'static str,
    on: On,
    method: Method,
    path: String,
    body: Option<Value>,
}

/// The routes that name one volume, the one that deletes it last.
fn routes_of(id: &VolumeId) -> Vec<Route> {
    let one = format!("/v1/volumes/{}", id.0);
    let upload = "4f1c2f7e-0000-4000-8000-000000000001";
    let route = |name, on, method, path: String, body| Route {
        name,
        on,
        method,
        path,
        body,
    };
    vec![
        route("read", On::Volume, Method::GET, one.clone(), None),
        route(
            "list files",
            On::File,
            Method::GET,
            format!("{one}/files?path=/"),
            None,
        ),
        route(
            "stat",
            On::File,
            Method::GET,
            format!("{one}/files/stat?path=/a.txt"),
            None,
        ),
        route(
            "download",
            On::File,
            Method::GET,
            format!("{one}/files/download?path=/a.txt"),
            None,
        ),
        route(
            "zip",
            On::File,
            Method::GET,
            format!("{one}/files/zip?path=/"),
            None,
        ),
        route(
            "upload",
            On::File,
            Method::POST,
            format!("{one}/files/upload?path=a.txt"),
            Some(json!("x")),
        ),
        route(
            "upload a piece",
            On::File,
            Method::POST,
            format!("{one}/files/upload/pieces?path=b.txt&upload_id={upload}&offset=0&total=3"),
            Some(json!("x")),
        ),
        route(
            "give an upload up",
            On::File,
            Method::DELETE,
            format!("{one}/files/upload/pieces?path=c.txt&upload_id={upload}"),
            None,
        ),
        route(
            "mkdir",
            On::File,
            Method::POST,
            format!("{one}/files/mkdir?path=/d"),
            None,
        ),
        route(
            "move",
            On::File,
            Method::POST,
            format!("{one}/files/move"),
            Some(json!({ "from": "/a.txt", "to": "/e.txt" })),
        ),
        route(
            "delete a file",
            On::File,
            Method::DELETE,
            format!("{one}/files?path=/e.txt"),
            None,
        ),
        route(
            "rename",
            On::Volume,
            Method::PATCH,
            one.clone(),
            Some(json!({ "label": "renamed" })),
        ),
        route("delete", On::Volume, Method::DELETE, one, None),
    ]
}

/// Whether a route answered that the volume `id` does not exist.
fn is_not_reached(on: On, id: &VolumeId, status: u16, answer: &Value) -> bool {
    let absent = match on {
        On::Volume => "volume not found".to_string(),
        On::File => format!("not found: Volume not found: {id}"),
    };
    status == 404 && answer["error"] == absent.as_str()
}

/// Whether a route reached the volume `id`: a file route may still find no
/// file.
fn is_reached(on: On, id: &VolumeId, status: u16, answer: &Value) -> bool {
    match on {
        On::Volume => status == 200,
        On::File => !matches!(status, 401 | 403) && !is_not_reached(on, id, status, answer),
    }
}

/// Each route that names a volume finds a team's only when the request names
/// that team, and the person's own only when it names none.
#[tokio::test]
async fn each_route_finds_a_volume_only_in_the_workspace_the_request_names() {
    let served = serve_volumes().await;
    let team = served.team.tenant_id.clone();
    let own = own_workspace();
    let mut failures = Vec::new();
    for (whose, kept_in, named, other) in [
        ("the team's", &team, Some(&team), None),
        ("the person's own", &own, None, Some(&team)),
    ] {
        let volume = served.volume_in(kept_in, "kept").await;
        for route in routes_of(&volume.id) {
            let (status, answer) = call(
                &served.base,
                "member",
                other,
                route.method,
                &route.path,
                route.body,
            )
            .await;
            if !is_not_reached(route.on, &volume.id, status, &answer) {
                failures.push(format!(
                    "{}: {whose} volume was reached from the other workspace: {status} {answer}",
                    route.name
                ));
            }
        }
        // As it was, whatever a route in the other workspace did to it.
        served.volumes.save(&volume).await.unwrap();
        for route in routes_of(&volume.id) {
            let (status, answer) = call(
                &served.base,
                "member",
                named,
                route.method,
                &route.path,
                route.body,
            )
            .await;
            if !is_reached(route.on, &volume.id, status, &answer) {
                failures.push(format!(
                    "{}: {whose} volume was not reached in its own workspace: {status} {answer}",
                    route.name
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A volume is created in the workspace the request names, and in the
/// person's own when it names none.
#[tokio::test]
async fn a_volume_is_created_in_the_workspace_the_request_names() {
    let served = serve_volumes().await;
    let team = served.team.tenant_id.clone();
    for (named, label) in [(Some(&team), "for-the-team"), (None, "for-me")] {
        let (status, answer) = call(
            &served.base,
            "member",
            named,
            Method::POST,
            "/v1/volumes",
            Some(json!({ "label": label, "size_limit_bytes": 1024 * 1024 })),
        )
        .await;
        assert_eq!(status, 201, "{label}: {answer}");
    }
    assert_eq!(served.names_in(&team).await, ["for-the-team"]);
    assert_eq!(served.names_in(&own_workspace()).await, ["for-me"]);
}

/// The list and the use of the plan's storage are those of the workspace the
/// request names.
#[tokio::test]
async fn the_list_and_the_quota_are_those_of_the_workspace_the_request_names() {
    let served = serve_volumes().await;
    let team = served.team.tenant_id.clone();
    served.volume_in(&team, "team-one").await;
    served.volume_in(&team, "team-two").await;
    served.volume_in(&own_workspace(), "mine").await;
    let mut failures = Vec::new();
    for (named, expected) in [
        (Some(&team), vec!["team-one", "team-two"]),
        (None, vec!["mine"]),
    ] {
        let (status, list) = call(
            &served.base,
            "member",
            named,
            Method::GET,
            "/v1/volumes",
            None,
        )
        .await;
        let mut names: Vec<&str> = list
            .as_array()
            .map(|rows| rows.iter().filter_map(|row| row["name"].as_str()).collect())
            .unwrap_or_default();
        names.sort_unstable();
        if status != 200 || names != expected {
            failures.push(format!(
                "list, naming {named:?}: expected {expected:?}, got {status} {list}"
            ));
        }
        let (status, quota) = call(
            &served.base,
            "member",
            named,
            Method::GET,
            "/v1/volumes/quota",
            None,
        )
        .await;
        if status != 200 || quota["volume_count"] != json!(expected.len()) {
            failures.push(format!("quota, naming {named:?}: got {status} {quota}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A chat's attached file goes to the `chat-attachments` volume of the
/// workspace the request names, made there when there is none, and never to
/// the other workspace's.
#[tokio::test]
async fn a_chats_attached_file_goes_to_the_workspace_the_request_names() {
    let served = serve_volumes().await;
    let team = served.team.tenant_id.clone();
    let own = own_workspace();
    let upload = format!("/v1/volumes/{CHAT_ATTACHMENTS_VOLUME_NAME}/files/upload?path=a.txt");
    call(
        &served.base,
        "member",
        Some(&team),
        Method::POST,
        &upload,
        Some(json!("x")),
    )
    .await;
    assert_eq!(served.names_in(&team).await, [CHAT_ATTACHMENTS_VOLUME_NAME]);
    assert!(served.names_in(&own).await.is_empty());
    call(
        &served.base,
        "member",
        None,
        Method::POST,
        &upload,
        Some(json!("x")),
    )
    .await;
    assert_eq!(served.names_in(&own).await, [CHAT_ATTACHMENTS_VOLUME_NAME]);
    assert_eq!(served.names_in(&team).await.len(), 1);
}

/// A volume is its owner's: another member of the same team reaches it by no
/// route, has an empty list, and it is kept as it was.
#[tokio::test]
async fn another_member_reaches_only_their_own_volumes() {
    let served = serve_volumes().await;
    let team = served.team.tenant_id.clone();
    let volume = served.volume_in(&team, "kept").await;
    let mut failures = Vec::new();
    for route in routes_of(&volume.id) {
        let (status, answer) = call(
            &served.base,
            "second",
            Some(&team),
            route.method,
            &route.path,
            route.body,
        )
        .await;
        if !is_not_reached(route.on, &volume.id, status, &answer) {
            failures.push(format!("{}: {status} {answer}", route.name));
        }
    }
    let (status, list) = call(
        &served.base,
        "second",
        Some(&team),
        Method::GET,
        "/v1/volumes",
        None,
    )
    .await;
    if status != 200 || list != json!([]) {
        failures.push(format!("list: expected none, got {status} {list}"));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    let kept = served.volumes.find_by_id(volume.id).await.unwrap().unwrap();
    assert_eq!(kept.name, "kept");
    assert_eq!(kept.status, VolumeStatus::Available);
}

/// Every route answers another member's volume, whatever its status, with the
/// status and the words it has for a volume that does not exist.
#[tokio::test]
async fn another_members_volume_is_answered_as_one_that_does_not_exist() {
    let served = serve_volumes().await;
    let team = served.team.tenant_id.clone();
    let mut failures = Vec::new();
    for kept_as in [
        VolumeStatus::Available,
        VolumeStatus::Detached,
        VolumeStatus::Deleted,
    ] {
        let mut volume = served.volume_in(&team, &format!("{kept_as:?}")).await;
        volume.status = kept_as;
        served.volumes.save(&volume).await.unwrap();
        let unknown = VolumeId::new();
        for (theirs, none) in routes_of(&volume.id).into_iter().zip(routes_of(&unknown)) {
            let name = theirs.name;
            let mut answers = Vec::new();
            for (route, id) in [(theirs, volume.id), (none, unknown)] {
                let (status, answer) = call(
                    &served.base,
                    "second",
                    Some(&team),
                    route.method,
                    &route.path,
                    route.body,
                )
                .await;
                answers.push((status, answer.to_string().replace(&id.to_string(), "<id>")));
            }
            if answers[0].0 != 404 || answers[0] != answers[1] {
                failures.push(format!("{name}, {kept_as:?}: {answers:?}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A person who is no member of the team is refused 403 on every route that
/// names it, and nothing is made there.
#[tokio::test]
async fn a_non_member_is_refused_on_every_route_that_names_the_team() {
    let served = serve_volumes().await;
    let team = served.team.tenant_id.clone();
    let volume = served.volume_in(&team, "kept").await;
    let mut routes = routes_of(&volume.id);
    for (name, method, path, body) in [
        ("list", Method::GET, "/v1/volumes", None),
        ("quota", Method::GET, "/v1/volumes/quota", None),
        (
            "create",
            Method::POST,
            "/v1/volumes",
            Some(json!({ "label": "added", "size_limit_bytes": 1024 })),
        ),
        (
            "attach",
            Method::POST,
            "/v1/volumes/chat-attachments/files/upload?path=a.txt",
            Some(json!("x")),
        ),
    ] {
        routes.push(Route {
            name,
            on: On::Volume,
            method,
            path: path.to_string(),
            body,
        });
    }
    let mut failures = Vec::new();
    for route in routes {
        let (status, answer) = call(
            &served.base,
            "outsider",
            Some(&team),
            route.method,
            &route.path,
            route.body,
        )
        .await;
        if status != 403 || answer["error"] != "not_a_team_member" {
            failures.push(format!("{}: {status} {answer}", route.name));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    let in_team = served.volumes.find_by_tenant(team).await.unwrap();
    assert_eq!(in_team.len(), 1);
    assert_eq!(in_team[0].name, "kept");
}

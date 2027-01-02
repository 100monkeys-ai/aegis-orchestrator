// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The routes of agent runs act in the workspace the request names
//! (aegis-architecture ITEM-616; AEGIS ADR-111).
//!
//! A person who names a team they are a member of finds the team's runs, and
//! without it their own. Every member of a team sees its runs. Its owners and
//! admins also stop them and read their files (AEGIS ADR-087, Update of
//! 2026-12-25), and only its starter deletes a run. In a company's own tenant
//! a run is its starter's. A service account and an operator are answered as
//! before. Whoever sees a run is told who started it.
//!
//! Each test serves the module's own handlers through the daemon's real
//! authentication stack.

use std::collections::HashMap;
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::routing::{get, post};
use axum::Router;
use reqwest::Method;
use serde_json::{json, Value};
use tokio::time::{timeout_at, Instant};

use aegis_orchestrator_core::application::file_operations_service::FileOperationsService;
use aegis_orchestrator_core::application::CorrelatedActivityStreamService;
use aegis_orchestrator_core::domain::agent::AgentId;
use aegis_orchestrator_core::domain::events::StorageEvent;
use aegis_orchestrator_core::domain::execution::{
    Execution, ExecutionId, ExecutionInput, ExecutionStatus,
};
use aegis_orchestrator_core::domain::fsal::{AegisFSAL, EventPublisher};
use aegis_orchestrator_core::domain::iam::AegisRole;
use aegis_orchestrator_core::domain::repository::{
    ExecutionRepository, VolumeRepository, WorkflowRepository,
};
use aegis_orchestrator_core::domain::team::{Membership, MembershipRole, Team, TeamRepository};
use aegis_orchestrator_core::domain::tenancy::TenantTier;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::volume::{
    StorageClass, Volume, VolumeBackend, VolumeId, VolumeOwnership,
};
use aegis_orchestrator_core::domain::workload_identity_exchange::{
    machine_subject, MachineTokenBinding, WorkloadInitiator,
};
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::{
    InMemoryAgentRepository, InMemoryExecutionRepository, InMemoryVolumeRepository,
    InMemoryWorkflowExecutionRepository, InMemoryWorkflowRepository,
};
use aegis_orchestrator_core::infrastructure::storage::LocalHostStorageProvider;

use super::list_offset_tests::StoreListed;
use super::tests::two_state_workflow;
use super::{
    cancel_execution_handler, delete_execution_handler, get_execution_file_handler,
    get_execution_handler, list_executions_handler, stream_events_handler, RunRoutes,
    DEFAULT_MAX_EXECUTION_LIST_LIMIT,
};
use crate::daemon::handlers::test_support::{
    consumer, identity_provider, operator, serve_with_teams, service_account, tenant_user,
    ChangingMemberships, Teams,
};

const STARTER: &str = "11110000-starter";
const COLLEAGUE: &str = "22220000-colleague";
const ADMIN: &str = "33330000-admin";
const OWNER: &str = "44440000-owner";
const OUTSIDER: &str = "55550000-outsider";
/// Somebody who started a run in the team and is no member any more.
const LEFT: &str = "66660000-left";
/// A member of the team, and somebody who is none, whose own realm is the
/// team's, so that their requests act in it without naming it.
const OF_ITS_REALM: &str = "77770000-realm-member";
const REALM_OUTSIDER: &str = "88880000-realm-outsider";
const COMPANY: &str = "acme";

const SCOPES: &str =
    "execution:read execution:cancel execution:stream execution:remove execution:list";
const REPORT: &[u8] = b"what the run wrote";
const MAY_NOT_STOP: &str =
    "Only the person who started this run, or an owner or admin of the team, can stop it.";
const MAY_NOT_DELETE: &str = "Only the person who started this run can delete it.";
const READS_ONLY: &str = "An operator who may only read cannot delete a run.";
const MEMBERSHIP_NOT_READ: &str = "Your membership in this team could not be read just now, so nothing was done. Try again in a moment.";

struct NoStorageEvents;

#[async_trait::async_trait]
impl EventPublisher for NoStorageEvents {
    async fn publish_storage_event(&self, _: StorageEvent) {}
}

/// A running execution and the volume that holds its `report.txt`.
#[derive(Clone, Copy)]
struct Run {
    id: ExecutionId,
    volume: VolumeId,
}

struct World {
    _dir: tempfile::TempDir,
    base: String,
    team: TenantId,
    memberships: Arc<ChangingMemberships>,
    repo: Arc<InMemoryExecutionRepository>,
    /// The starter's run in the team.
    in_team: Run,
    /// A run in the team that no person started.
    nobodys: Run,
    /// A run in the team of a person who has left it.
    of_one_who_left: Run,
    /// The starter's run in their own workspace.
    personal: Run,
    /// The run of `company-starter` in a company's tenant.
    in_company: Run,
    /// The team's workflow, whose runs are `in_team` and `personal`.
    workflow: String,
}

async fn run_in(
    root: &FsPath,
    volumes: &InMemoryVolumeRepository,
    repo: &InMemoryExecutionRepository,
    tenant: &TenantId,
    starter: Option<&str>,
) -> Run {
    let mut run = Execution::new(
        AgentId::new(),
        ExecutionInput {
            intent: Some("work".to_string()),
            input: serde_json::json!({}),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        },
        1,
        "zaru-free".to_string(),
    );
    run.tenant_id = tenant.clone();
    run.initiating_user_sub = starter.map(str::to_string);
    let id = VolumeId::new();
    let mut volume = Volume::new(
        "workspace".to_string(),
        tenant.clone(),
        StorageClass::ephemeral_hours(1),
        VolumeBackend::HostPath {
            path: PathBuf::from(format!("/hosts/{id}")),
        },
        1024,
        VolumeOwnership::execution(run.id),
    )
    .expect("a volume");
    volume.id = id;
    volume.mark_available().expect("available");
    volumes.save(&volume).await.expect("the volume is saved");
    let on_disk = root.join(format!("hosts/{id}"));
    std::fs::create_dir_all(&on_disk).expect("the volume's folder");
    std::fs::write(on_disk.join("report.txt"), REPORT).expect("the report");
    run.input.workspace_volume_id = Some(id);
    run.start();
    repo.save_for_tenant(tenant, &run)
        .await
        .expect("the run is saved");
    Run {
        id: run.id,
        volume: id,
    }
}

async fn world() -> World {
    let dir = tempfile::tempdir().expect("a scratch root");
    let team = Team::provision("Runs".into(), OWNER.into(), TenantTier::Business).expect("a team");
    let tenant = team.tenant_id.clone();
    let memberships = Arc::new(ChangingMemberships::new(
        [
            (OWNER, MembershipRole::Owner),
            (ADMIN, MembershipRole::Admin),
            (STARTER, MembershipRole::Member),
            (COLLEAGUE, MembershipRole::Member),
            (OF_ITS_REALM, MembershipRole::Member),
        ]
        .into_iter()
        .map(|(sub, role)| Membership::new_active(team.id, sub.into(), role))
        .collect(),
    ));
    let teams: Arc<dyn TeamRepository> = Arc::new(Teams(vec![team]));

    let volumes = Arc::new(InMemoryVolumeRepository::new());
    let repo = Arc::new(InMemoryExecutionRepository::new());
    let own = TenantId::for_consumer_user(STARTER).expect("the starter's own tenant");
    let company = TenantId::from_realm_slug(COMPANY).expect("a company's tenant");
    let root = dir.path();
    let in_team = run_in(root, &volumes, &repo, &tenant, Some(STARTER)).await;
    let nobodys = run_in(root, &volumes, &repo, &tenant, None).await;
    let of_one_who_left = run_in(root, &volumes, &repo, &tenant, Some(LEFT)).await;
    let personal = run_in(root, &volumes, &repo, &own, Some(STARTER)).await;
    let in_company = run_in(root, &volumes, &repo, &company, Some("company-starter")).await;

    let fsal = AegisFSAL::new(
        Arc::new(LocalHostStorageProvider::new(root).expect("the storage root")),
        volumes.clone() as Arc<dyn VolumeRepository>,
        Arc::new(parking_lot::RwLock::new(HashMap::new())),
        Arc::new(NoStorageEvents),
    );
    let executions: Arc<dyn ExecutionRepository> = repo.clone();
    let workflow = two_state_workflow();
    let workflows = Arc::new(InMemoryWorkflowRepository::new());
    workflows
        .save_for_tenant(&tenant, &workflow)
        .await
        .expect("the workflow is saved");
    let routes = RunRoutes {
        execution_service: Arc::new(StoreListed {
            repo: repo.clone(),
            workflows: HashMap::from([(workflow.id, vec![in_team.id, personal.id])]),
        }),
        execution_repo: executions.clone(),
        workflow_execution_repo: Arc::new(InMemoryWorkflowExecutionRepository::new()),
        workflow_repo: workflows,
        activity: Arc::new(CorrelatedActivityStreamService::new(
            Arc::new(EventBus::new(16)),
            executions.clone(),
            None,
        )),
        files: Arc::new(FileOperationsService::new(
            Arc::new(fsal),
            executions,
            Arc::new(InMemoryAgentRepository::new()),
        )),
        goals: None,
        teams: Some(teams.clone()),
        memberships: Some(memberships.clone()),
        max_list_limit: DEFAULT_MAX_EXECUTION_LIST_LIMIT,
    };
    let router = Router::new()
        .route("/v1/executions", get(list_executions_handler))
        .route(
            "/v1/executions/{execution_id}",
            get(get_execution_handler).delete(delete_execution_handler),
        )
        .route(
            "/v1/executions/{execution_id}/cancel",
            post(cancel_execution_handler),
        )
        .route(
            "/v1/executions/{execution_id}/events",
            get(stream_events_handler),
        )
        .route(
            "/v1/executions/{execution_id}/files/{*path}",
            get(get_execution_file_handler),
        )
        .with_state(routes);
    let base = serve_with_teams(
        router,
        Some(identity_provider(&[
            (STARTER, consumer(STARTER), SCOPES),
            (COLLEAGUE, consumer(COLLEAGUE), SCOPES),
            (ADMIN, consumer(ADMIN), SCOPES),
            (OWNER, consumer(OWNER), SCOPES),
            (OUTSIDER, consumer(OUTSIDER), SCOPES),
            (
                OF_ITS_REALM,
                tenant_user(OF_ITS_REALM, tenant.as_str()),
                SCOPES,
            ),
            (
                REALM_OUTSIDER,
                tenant_user(REALM_OUTSIDER, tenant.as_str()),
                SCOPES,
            ),
            ("worker", service_account(), SCOPES),
            ("operator", operator(AegisRole::Admin), SCOPES),
            ("reader", operator(AegisRole::Readonly), SCOPES),
            (
                "company-starter",
                tenant_user("company-starter", COMPANY),
                SCOPES,
            ),
            (
                "company-colleague",
                tenant_user("company-colleague", COMPANY),
                SCOPES,
            ),
        ])),
        Some(memberships.clone()),
        Some(teams),
    )
    .await;
    World {
        _dir: dir,
        base,
        team: tenant,
        memberships,
        repo,
        in_team,
        nobodys,
        of_one_who_left,
        personal,
        in_company,
        workflow: workflow.metadata.name,
    }
}

impl World {
    /// `method path` as `bearer`, naming `workspace`: the status and the
    /// body, empty when the body breaks off.
    async fn ask(
        &self,
        method: Method,
        path: &str,
        bearer: &str,
        workspace: Option<&TenantId>,
    ) -> (u16, String) {
        let mut request = reqwest::Client::new()
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(bearer);
        if let Some(workspace) = workspace {
            request = request.header("X-Tenant-Id", workspace.as_str());
        }
        let response = request.send().await.expect("loopback request");
        let status = response.status().as_u16();
        (status, response.text().await.unwrap_or_default())
    }

    /// `ask`, refused with 403 and the sentence `why`.
    async fn refused(
        &self,
        method: Method,
        path: &str,
        bearer: &str,
        workspace: Option<&TenantId>,
        why: &str,
    ) {
        let (status, body) = self.ask(method.clone(), path, bearer, workspace).await;
        assert_eq!(status, 403, "{bearer} {method} {path}: {body}");
        let body: Value = serde_json::from_str(&body).expect("JSON");
        assert_eq!(body["error"], why, "{bearer} {method} {path}");
    }

    /// `ask`, answered 503 because the membership could not be read, and with
    /// nothing else.
    async fn membership_not_read(
        &self,
        method: Method,
        path: &str,
        bearer: &str,
        workspace: Option<&TenantId>,
    ) {
        let (status, body) = self.ask(method.clone(), path, bearer, workspace).await;
        assert_eq!(status, 503, "{bearer} {method} {path}: {body}");
        let body: Value = serde_json::from_str(&body).expect("JSON");
        let expected = json!({
            "error": "membership_unavailable",
            "message": MEMBERSHIP_NOT_READ,
        });
        assert_eq!(body, expected, "{bearer} {method} {path}");
    }

    /// The ids `GET /v1/executions` lists.
    async fn listed(&self, bearer: &str, workspace: Option<&TenantId>) -> Vec<String> {
        self.listed_by("", bearer, workspace).await
    }

    /// The ids `GET /v1/executions{query}` lists.
    async fn listed_by(
        &self,
        query: &str,
        bearer: &str,
        workspace: Option<&TenantId>,
    ) -> Vec<String> {
        self.rows(query, bearer, workspace)
            .await
            .iter()
            .map(|run| run["id"].as_str().expect("an id").to_string())
            .collect()
    }

    /// What `GET /v1/executions{query}` answers.
    async fn rows(&self, query: &str, bearer: &str, workspace: Option<&TenantId>) -> Vec<Value> {
        let path = format!("/v1/executions{query}");
        let (status, body) = self.ask(Method::GET, &path, bearer, workspace).await;
        assert_eq!(status, 200, "{body}");
        let body: Value = serde_json::from_str(&body).expect("JSON");
        body.as_array()
            .unwrap_or_else(|| panic!("a list, not {body}"))
            .clone()
    }

    /// The ids on each page of two of `GET /v1/executions`, with `filter`
    /// added to the query, from the first page on for as long as a page names
    /// the next one.
    async fn pages(
        &self,
        filter: &str,
        bearer: &str,
        workspace: Option<&TenantId>,
    ) -> Vec<Vec<String>> {
        let mut pages = Vec::new();
        let mut offset = "0".to_string();
        loop {
            let query = format!("?limit=2&offset={offset}{filter}");
            let mut request = reqwest::Client::new()
                .get(format!("{}/v1/executions{query}", self.base))
                .bearer_auth(bearer);
            if let Some(workspace) = workspace {
                request = request.header("X-Tenant-Id", workspace.as_str());
            }
            let response = request.send().await.expect("loopback request");
            assert_eq!(response.status().as_u16(), 200, "{bearer} {query}");
            let next = response
                .headers()
                .get("x-next-offset")
                .map(|value| value.to_str().expect("a number").to_string());
            let rows: Vec<Value> = response.json().await.expect("a list");
            pages.push(
                rows.iter()
                    .map(|run| run["id"].as_str().expect("an id").to_string())
                    .collect(),
            );
            match next {
                Some(next) if pages.len() < 20 => offset = next,
                _ => return pages,
            }
        }
    }

    /// The status of `run` and its row in the list both say that `starter`
    /// started it.
    async fn says_who_started(
        &self,
        run: Run,
        bearer: &str,
        workspace: Option<&TenantId>,
        starter: &Value,
    ) {
        let (status, body) = self.ask(Method::GET, &path(run), bearer, workspace).await;
        assert_eq!(status, 200, "{body}");
        let body: Value = serde_json::from_str(&body).expect("JSON");
        assert_eq!(&body["started_by"], starter, "{bearer}: the status");
        let rows = self.rows("", bearer, workspace).await;
        let row = rows
            .iter()
            .find(|row| row["id"] == run.id.0.to_string())
            .expect("the run is listed");
        assert_eq!(&row["started_by"], starter, "{bearer}: the list");
    }

    /// `change` the run as the store holds it in `tenant`.
    async fn change(&self, tenant: &TenantId, run: Run, change: impl FnOnce(&mut Execution)) {
        let mut held = self
            .repo
            .find_by_id_for_tenant(tenant, run.id)
            .await
            .expect("the store answers")
            .expect("the run is held");
        change(&mut held);
        self.repo
            .save_for_tenant(tenant, &held)
            .await
            .expect("the run is saved");
    }

    /// The open stream of `run`'s events.
    async fn follow(
        &self,
        run: Run,
        bearer: &str,
        workspace: Option<&TenantId>,
    ) -> reqwest::Response {
        let mut request = reqwest::Client::new()
            .get(format!("{}{}/events", self.base, path(run)))
            .bearer_auth(bearer);
        if let Some(workspace) = workspace {
            request = request.header("X-Tenant-Id", workspace.as_str());
        }
        let stream = request.send().await.expect("the stream");
        assert_eq!(stream.status().as_u16(), 200);
        stream
    }

    /// The run as the store holds it in `tenant`.
    async fn status_of(&self, tenant: &TenantId, run: Run) -> Option<ExecutionStatus> {
        self.repo
            .find_by_id_for_tenant(tenant, run.id)
            .await
            .expect("the store answers")
            .map(|run| run.status)
    }
}

fn path(run: Run) -> String {
    format!("/v1/executions/{}", run.id.0)
}

fn cancel(run: Run) -> String {
    format!("{}/cancel", path(run))
}

fn events(run: Run) -> String {
    format!("{}/events?follow=false", path(run))
}

fn file(run: Run) -> String {
    format!("{}/files/report.txt", path(run))
}

fn file_of_volume(run: Run) -> String {
    format!("{}?volume_id={}", file(run), run.volume.0)
}

/// Every route finds the starter's run in the workspace it lies in, and in
/// no other, in both directions.
#[tokio::test]
async fn each_route_finds_a_run_only_in_the_workspace_the_request_names() {
    let w = world().await;
    let own = TenantId::for_consumer_user(STARTER).unwrap();
    let team = w.team.clone();
    for (run, tenant, right, wrong) in [
        (w.in_team, &team, Some(&team), None),
        (w.personal, &own, None, Some(&team)),
    ] {
        for (method, path) in [
            (Method::GET, path(run)),
            (Method::GET, events(run)),
            (Method::GET, file(run)),
            (Method::GET, format!("{}?place=true", file(run))),
            (Method::GET, file_of_volume(run)),
            (Method::POST, cancel(run)),
            (Method::DELETE, path(run)),
        ] {
            let (status, body) = w.ask(method.clone(), &path, STARTER, wrong).await;
            assert_eq!(status, 404, "{method} {path} elsewhere: {body}");
        }
        assert_eq!(
            w.status_of(tenant, run).await,
            Some(ExecutionStatus::Running)
        );

        let (status, body) = w.ask(Method::GET, &path(run), STARTER, right).await;
        assert_eq!(status, 200, "{body}");
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["tenant_id"], tenant.as_str());
        let (_, body) = w.ask(Method::GET, &events(run), STARTER, right).await;
        assert!(body.contains("execution_started"), "{body}");
        for path in [file(run), file_of_volume(run)] {
            let (status, body) = w.ask(Method::GET, &path, STARTER, right).await;
            assert_eq!((status, body.as_bytes()), (200, REPORT), "{path}");
        }
        let (status, body) = w.ask(Method::POST, &cancel(run), STARTER, right).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(
            w.status_of(tenant, run).await,
            Some(ExecutionStatus::Cancelled)
        );
        let (status, body) = w.ask(Method::DELETE, &path(run), STARTER, right).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(w.status_of(tenant, run).await, None);
    }
}

/// The list of a team holds every run of the team for each of its members,
/// and that of a person's own workspace holds theirs.
#[tokio::test]
async fn the_list_holds_the_runs_of_the_workspace_named() {
    let w = world().await;
    let runs = [w.in_team, w.nobodys, w.of_one_who_left];
    let mut of_the_team = runs.map(|run| run.id.0.to_string());
    of_the_team.sort();
    for member in [STARTER, COLLEAGUE, ADMIN, OWNER] {
        let mut listed = w.listed(member, Some(&w.team)).await;
        listed.sort();
        assert_eq!(listed, of_the_team, "{member}");
    }
    assert_eq!(
        w.listed(STARTER, None).await,
        [w.personal.id.0.to_string()],
        "in their own workspace"
    );
}

/// A member's list of the team filtered by an agent or by a workflow's name
/// holds the team's runs of it, whoever started them, and none of another
/// workspace.
#[tokio::test]
async fn a_members_list_is_filtered_by_agent_and_by_workflow() {
    let w = world().await;
    let own = TenantId::for_consumer_user(STARTER).unwrap();
    let agent = AgentId::new();
    w.change(&w.team, w.in_team, |run| run.agent_id = agent)
        .await;
    w.change(&own, w.personal, |run| run.agent_id = agent).await;
    let by_agent = format!("?agent_id={}", agent.0);
    let by_workflow = format!("?workflow_name={}", w.workflow);
    for query in [&by_agent, &by_workflow] {
        for member in [STARTER, COLLEAGUE, ADMIN, OWNER] {
            assert_eq!(
                w.listed_by(query, member, Some(&w.team)).await,
                [w.in_team.id.0.to_string()],
                "{member} {query}"
            );
        }
    }
    assert_eq!(
        w.listed_by(&by_agent, STARTER, None).await,
        [w.personal.id.0.to_string()]
    );
    let path = format!("/v1/executions{by_workflow}");
    let (status, body) = w.ask(Method::GET, &path, STARTER, None).await;
    assert_eq!(status, 404, "the team's workflow: {body}");
    assert!(body.contains("not found"), "the team's workflow: {body}");
}

/// `started_by` of a run that the person `sub` started.
fn person(sub: &str) -> Value {
    json!({
        "kind": "person",
        "person": sub,
        "carbon_user": null,
        "seat": null,
    })
}

/// `started_by` of a run whose record names nobody.
fn nobody(kind: &str) -> Value {
    json!({
        "kind": kind,
        "person": null,
        "carbon_user": null,
        "seat": null,
    })
}

/// Everybody who sees a run is told who started it, in the list and in its
/// status: the person by their id, or what the token of a workload said. A
/// run whose record names nobody says that.
#[tokio::test]
async fn whoever_sees_a_run_is_told_who_started_it() {
    let w = world().await;
    for member in [STARTER, COLLEAGUE, ADMIN, OWNER] {
        for (run, starter) in [
            (w.in_team, person(STARTER)),
            (w.of_one_who_left, person(LEFT)),
            (w.nobodys, nobody("unrecorded")),
        ] {
            w.says_who_started(run, member, Some(&w.team), &starter)
                .await;
        }
    }
    w.says_who_started(w.personal, STARTER, None, &person(STARTER))
        .await;
    w.says_who_started(
        w.in_company,
        "company-starter",
        None,
        &person("company-starter"),
    )
    .await;

    let issuer = uuid::Uuid::new_v4();
    let subject = machine_subject(&w.team, issuer);
    w.change(&w.team, w.nobodys, |run| {
        run.initiating_user_sub = Some(subject);
    })
    .await;
    w.says_who_started(w.nobodys, COLLEAGUE, Some(&w.team), &nobody("workload"))
        .await;
    w.change(&w.team, w.nobodys, |run| {
        run.workload_initiator = Some(WorkloadInitiator {
            binding: MachineTokenBinding {
                id: uuid::Uuid::new_v4(),
                revision: 1,
            },
            issuer,
            src: json!({
                "started_as": "agent",
                "started_by": "carbon-user",
                "started_by_sub": STARTER,
                "seat_id": "seat-id",
                "seat": "SEAT-3 fleet",
                "seat_session": "session-1",
            }),
        });
    })
    .await;
    let agent = json!({
        "kind": "agent",
        "person": STARTER,
        "carbon_user": "carbon-user",
        "seat": {"id": "seat-id", "name": "SEAT-3 fleet", "session": "session-1"},
    });
    w.says_who_started(w.nobodys, COLLEAGUE, Some(&w.team), &agent)
        .await;
}

/// Another member of the team reads a run's status, its answer once it has
/// ended, and its events. They neither stop nor delete it, and are told so.
#[tokio::test]
async fn another_member_sees_a_run_and_neither_stops_nor_deletes_it() {
    let w = world().await;
    let team = Some(&w.team);
    for run in [w.in_team, w.nobodys, w.of_one_who_left] {
        let (status, body) = w.ask(Method::GET, &path(run), COLLEAGUE, team).await;
        assert_eq!(status, 200, "{body}");
        let (status, body) = w.ask(Method::GET, &events(run), COLLEAGUE, team).await;
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("execution_started"), "{body}");
        w.refused(Method::POST, &cancel(run), COLLEAGUE, team, MAY_NOT_STOP)
            .await;
        w.refused(Method::DELETE, &path(run), COLLEAGUE, team, MAY_NOT_DELETE)
            .await;
        assert_eq!(
            w.status_of(&w.team, run).await,
            Some(ExecutionStatus::Running)
        );
    }
    let (status, body) = w.ask(Method::POST, &cancel(w.in_team), STARTER, team).await;
    assert_eq!(status, 200, "{body}");
    let (_, body) = w.ask(Method::GET, &path(w.in_team), COLLEAGUE, team).await;
    assert!(body.contains("final_output"), "{body}");
}

/// A run that is not in the team is answered 404 to its members on every
/// route, and so are a run's files to a member who may not read them.
#[tokio::test]
async fn a_run_that_is_not_there_and_anothers_files_are_answered_404() {
    let w = world().await;
    let team = Some(&w.team);
    let missing = Run {
        id: ExecutionId::new(),
        volume: VolumeId::new(),
    };
    for (method, path) in [
        (Method::GET, path(missing)),
        (Method::GET, events(missing)),
        (Method::POST, cancel(missing)),
        (Method::DELETE, path(missing)),
    ] {
        let (status, body) = w.ask(method.clone(), &path, COLLEAGUE, team).await;
        assert_eq!(status, 404, "{method} {path}: {body}");
    }
    for run in [w.in_team, w.nobodys, w.of_one_who_left] {
        for (theirs, unknown) in [
            (file(run), file(missing)),
            (
                format!("{}?place=true", file(run)),
                format!("{}?place=true", file(missing)),
            ),
            (file_of_volume(run), file_of_volume(missing)),
        ] {
            let (status, body) = w.ask(Method::GET, &theirs, COLLEAGUE, team).await;
            let (absent_status, absent) = w.ask(Method::GET, &unknown, COLLEAGUE, team).await;
            assert_eq!(status, 404, "{theirs}: {body}");
            assert_eq!(absent_status, 404, "{unknown}: {absent}");
            assert_eq!(
                body,
                absent.replace(&missing.volume.0.to_string(), &run.volume.0.to_string()),
                "{theirs}"
            );
        }
    }
}

/// The team's owner and its admins stop another member's run and read its
/// files, also when that person has left or no person started it. They see
/// it as every member does, and do not delete its record.
#[tokio::test]
async fn the_teams_owner_and_admins_stop_a_members_run_and_read_its_files() {
    for manager in [OWNER, ADMIN] {
        let w = world().await;
        let team = Some(&w.team);
        for run in [w.in_team, w.nobodys, w.of_one_who_left] {
            for path in [file(run), file_of_volume(run)] {
                let (status, body) = w.ask(Method::GET, &path, manager, team).await;
                assert_eq!((status, body.as_bytes()), (200, REPORT), "{manager} {path}");
            }
            for path in [path(run), events(run)] {
                let (status, body) = w.ask(Method::GET, &path, manager, team).await;
                assert_eq!(status, 200, "{manager} {path}: {body}");
            }
            w.refused(Method::DELETE, &path(run), manager, team, MAY_NOT_DELETE)
                .await;
            let (status, body) = w.ask(Method::POST, &cancel(run), manager, team).await;
            assert_eq!(status, 200, "{manager}: {body}");
            assert_eq!(
                w.status_of(&w.team, run).await,
                Some(ExecutionStatus::Cancelled),
                "{manager}"
            );
        }
    }
}

/// Whether `stream` ends before `limit` has passed.
async fn ends_within(stream: &mut reqwest::Response, limit: Duration) -> bool {
    let until = Instant::now() + limit;
    loop {
        match timeout_at(until, stream.chunk()).await {
            Ok(Ok(Some(_))) => {}
            Ok(_) => return true,
            Err(_) => return false,
        }
    }
}

/// A followed stream of a team's run goes on while its reader is a member
/// and ends when they are none any more. One of a person's own run goes on.
#[tokio::test]
async fn a_followed_stream_of_a_teams_run_ends_with_the_membership() {
    let w = world().await;
    let mut in_team = w.follow(w.in_team, COLLEAGUE, Some(&w.team)).await;
    let mut personal = w.follow(w.personal, STARTER, None).await;
    assert!(!ends_within(&mut in_team, Duration::from_millis(700)).await);

    w.memberships.leave(COLLEAGUE);
    assert!(ends_within(&mut in_team, Duration::from_secs(5)).await);
    assert!(!ends_within(&mut personal, Duration::from_millis(700)).await);
}

/// While nobody can say whether its reader is still a member, a followed
/// stream of a team's run ends, for its starter too. One of a person's own
/// run goes on.
#[tokio::test]
async fn a_followed_stream_of_a_teams_run_ends_when_memberships_cannot_be_read() {
    let w = world().await;
    let mut colleague = w.follow(w.in_team, COLLEAGUE, Some(&w.team)).await;
    let mut starter = w.follow(w.in_team, STARTER, Some(&w.team)).await;
    let mut personal = w.follow(w.personal, STARTER, None).await;
    assert!(!ends_within(&mut colleague, Duration::from_millis(700)).await);

    w.memberships.stop_answering();
    assert!(ends_within(&mut colleague, Duration::from_secs(5)).await);
    assert!(ends_within(&mut starter, Duration::from_secs(5)).await);
    assert!(!ends_within(&mut personal, Duration::from_millis(700)).await);
}

/// The events of a team's run are opened only for somebody who is a member
/// when they ask, also while an earlier request of theirs is remembered.
/// When that cannot be read, they are told so and shown nothing of the run.
#[tokio::test]
async fn a_teams_events_are_opened_only_for_a_member_of_that_moment() {
    for unreadable in [false, true] {
        let w = world().await;
        let team = Some(&w.team);
        let run = w.in_team;
        let (status, body) = w.ask(Method::GET, &events(run), COLLEAGUE, team).await;
        assert_eq!(status, 200, "{body}");

        if unreadable {
            w.memberships.stop_answering();
        } else {
            w.memberships.leave(COLLEAGUE);
        }
        for path in [events(run), format!("{}/events", path(run))] {
            if unreadable {
                w.membership_not_read(Method::GET, &path, COLLEAGUE, team)
                    .await;
                continue;
            }
            let (status, body) = w.ask(Method::GET, &path, COLLEAGUE, team).await;
            assert_eq!(status, 403, "{path}: {body}");
            assert!(body.contains("not_a_team_member"), "{path}: {body}");
        }
    }
}

/// Somebody whose own realm is the team's is answered on every route while
/// they are a member of the team, and refused when they are none. When that
/// cannot be read, every route says so and does nothing.
#[tokio::test]
async fn a_user_of_the_teams_own_realm_is_answered_while_they_are_a_member() {
    let w = world().await;
    let run = w.in_team;
    let routes = [
        (Method::GET, "/v1/executions".to_string()),
        (Method::GET, path(run)),
        (Method::GET, events(run)),
        (Method::GET, file(run)),
        (Method::GET, file_of_volume(run)),
        (Method::POST, cancel(run)),
        (Method::DELETE, path(run)),
    ];
    for (method, path) in &routes[..3] {
        let (status, body) = w.ask(method.clone(), path, OF_ITS_REALM, None).await;
        assert_eq!(status, 200, "{method} {path}: {body}");
    }
    for (method, path) in &routes {
        let (status, body) = w.ask(method.clone(), path, REALM_OUTSIDER, None).await;
        assert_eq!(status, 403, "{method} {path}: {body}");
        assert!(
            body.contains("not_a_team_member"),
            "{method} {path}: {body}"
        );
    }
    w.memberships.stop_answering();
    for (method, path) in &routes {
        w.membership_not_read(method.clone(), path, OF_ITS_REALM, None)
            .await;
    }
    assert_eq!(
        w.status_of(&w.team, run).await,
        Some(ExecutionStatus::Running)
    );
}

/// An admin who is a member like any other from now on neither stops a
/// colleague's run nor reads its files.
#[tokio::test]
async fn an_admin_who_lost_the_role_neither_stops_a_run_nor_reads_its_files() {
    let w = world().await;
    let team = Some(&w.team);
    let run = w.in_team;
    for path in [file(run), file_of_volume(run)] {
        let (status, body) = w.ask(Method::GET, &path, ADMIN, team).await;
        assert_eq!((status, body.as_bytes()), (200, REPORT), "{path}");
    }

    w.memberships.change_role(ADMIN, MembershipRole::Member);
    for path in [file(run), file_of_volume(run)] {
        let (status, body) = w.ask(Method::GET, &path, ADMIN, team).await;
        assert_eq!(status, 404, "{path}: {body}");
    }
    w.refused(Method::POST, &cancel(run), ADMIN, team, MAY_NOT_STOP)
        .await;
    assert_eq!(
        w.status_of(&w.team, run).await,
        Some(ExecutionStatus::Running)
    );
}

/// Somebody who is not a member and names the team is refused on every
/// route.
#[tokio::test]
async fn a_non_member_who_names_the_team_is_refused_on_every_route() {
    let w = world().await;
    let run = w.in_team;
    for (method, path) in [
        (Method::GET, "/v1/executions".to_string()),
        (Method::GET, path(run)),
        (Method::GET, events(run)),
        (Method::GET, file(run)),
        (Method::GET, file_of_volume(run)),
        (Method::POST, cancel(run)),
        (Method::DELETE, path(run)),
    ] {
        let (status, body) = w.ask(method.clone(), &path, OUTSIDER, Some(&w.team)).await;
        assert_eq!(status, 403, "{method} {path}: {body}");
    }
    assert_eq!(
        w.status_of(&w.team, run).await,
        Some(ExecutionStatus::Running)
    );
}

/// In a company's tenant, which several people share, a run is its
/// starter's too.
#[tokio::test]
async fn in_a_companys_tenant_a_run_is_its_starters() {
    let w = world().await;
    let run = w.in_company;
    for (method, path) in [
        (Method::GET, path(run)),
        (Method::GET, events(run)),
        (Method::GET, file(run)),
        (Method::GET, file_of_volume(run)),
        (Method::POST, cancel(run)),
        (Method::DELETE, path(run)),
    ] {
        let (status, body) = w
            .ask(method.clone(), &path, "company-colleague", None)
            .await;
        assert_eq!(status, 404, "{method} {path}: {body}");
    }
    assert!(w.listed("company-colleague", None).await.is_empty());

    let (status, body) = w
        .ask(Method::GET, &path(run), "company-starter", None)
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        w.listed("company-starter", None).await,
        [run.id.0.to_string()]
    );
    let (status, body) = w
        .ask(Method::POST, &cancel(run), "company-starter", None)
        .await;
    assert_eq!(status, 200, "{body}");
}

/// In a company's tenant every page of the list holds runs its reader
/// started and no others, and says that another follows only when they
/// started more. A filter by agent changes nothing of it.
#[tokio::test]
async fn in_a_companys_tenant_each_page_holds_its_readers_runs_alone() {
    let w = world().await;
    let company = TenantId::from_realm_slug(COMPANY).unwrap();
    let held = w
        .repo
        .find_by_id_for_tenant(&company, w.in_company.id)
        .await
        .expect("the store answers")
        .expect("the run is held");
    let mut starters = vec![held.id.0.to_string()];
    let mut colleagues = Vec::new();
    for second in 1..=8 {
        let mut run = held.clone();
        run.id = ExecutionId::new();
        run.started_at = held.started_at - chrono::Duration::seconds(second);
        let (starter, theirs) = if second % 2 == 0 {
            ("company-starter", &mut starters)
        } else {
            ("company-colleague", &mut colleagues)
        };
        run.initiating_user_sub = Some(starter.to_string());
        theirs.push(run.id.0.to_string());
        w.repo
            .save_for_tenant(&company, &run)
            .await
            .expect("the run is saved");
    }
    let by_agent = format!("&agent_id={}", held.agent_id.0);
    for filter in ["", by_agent.as_str()] {
        for (reader, theirs) in [
            ("company-starter", &starters),
            ("company-colleague", &colleagues),
        ] {
            let expected: Vec<Vec<String>> = theirs.chunks(2).map(<[String]>::to_vec).collect();
            let pages = w.pages(filter, reader, None).await;
            assert_eq!(pages, expected, "{reader} {filter}");
        }
    }
}

/// Every member of a team pages through all of the team's runs, whoever
/// started them.
#[tokio::test]
async fn a_member_pages_through_all_runs_of_the_team() {
    let w = world().await;
    let mut of_the_team = [w.in_team, w.nobodys, w.of_one_who_left].map(|run| run.id.0.to_string());
    of_the_team.sort();
    for member in [STARTER, COLLEAGUE, ADMIN, OWNER] {
        let pages = w.pages("", member, Some(&w.team)).await;
        let sizes: Vec<usize> = pages.iter().map(Vec::len).collect();
        assert_eq!(sizes, [2, 1], "{member}");
        let mut listed = pages.concat();
        listed.sort();
        assert_eq!(listed, of_the_team, "{member}");
    }
}

/// A service account that names a tenant in `X-Tenant-Id` reads and cancels
/// that tenant's runs, a person's own and a team's, and without it stays in
/// the system tenant (ADR-100; aegis-architecture ITEM-406). Its other
/// routes follow no header.
#[tokio::test]
async fn a_service_account_acts_where_it_did() {
    let w = world().await;
    let own = TenantId::for_consumer_user(STARTER).unwrap();
    for (run, tenant) in [(w.in_team, &w.team), (w.personal, &own)] {
        let (status, body) = w.ask(Method::GET, &path(run), "worker", Some(tenant)).await;
        assert_eq!(status, 200, "{body}");
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["tenant_id"], tenant.as_str());

        let (status, body) = w.ask(Method::GET, &path(run), "worker", None).await;
        assert_eq!(status, 404, "{body}");
        let (status, body) = w.ask(Method::POST, &cancel(run), "worker", None).await;
        assert_eq!(status, 500, "{body}");
        let (status, body) = w.ask(Method::GET, &file(run), "worker", Some(tenant)).await;
        assert_eq!(status, 404, "{body}");
        assert!(w.listed("worker", Some(tenant)).await.is_empty());
        assert_eq!(
            w.status_of(tenant, run).await,
            Some(ExecutionStatus::Running)
        );

        let (status, body) = w
            .ask(Method::POST, &cancel(run), "worker", Some(tenant))
            .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(
            w.status_of(tenant, run).await,
            Some(ExecutionStatus::Cancelled)
        );
    }
}

/// An operator reads any run's status and lists the runs of every tenant,
/// and cancels none outside the system tenant.
#[tokio::test]
async fn an_operator_acts_where_it_did() {
    let w = world().await;
    for run in [w.in_team, w.personal, w.in_company] {
        let (status, body) = w.ask(Method::GET, &path(run), "operator", None).await;
        assert_eq!(status, 200, "{body}");
        let (status, body) = w.ask(Method::POST, &cancel(run), "operator", None).await;
        assert_eq!(status, 500, "{body}");
    }
    assert_eq!(w.listed("operator", None).await.len(), 5);
}

/// An operator who may only read deletes no run, and is told so whether or
/// not there is one by that id.
#[tokio::test]
async fn an_operator_who_may_only_read_deletes_no_run() {
    let w = world().await;
    let missing = Run {
        id: ExecutionId::new(),
        volume: VolumeId::new(),
    };
    for run in [w.in_team, missing] {
        w.refused(Method::DELETE, &path(run), "reader", None, READS_ONLY)
            .await;
    }
}

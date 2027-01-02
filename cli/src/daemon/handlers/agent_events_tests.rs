// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The route of an agent's events, `GET /v1/agents/{agent_id}/events`, in a
//! workspace that several people share (aegis-architecture ITEM-627; AEGIS
//! ADR-111).
//!
//! Every member of a team is shown every run of the agent there. In a
//! company's own tenant a person is shown the runs they started. In a
//! person's own workspace, for a service account and for an operator it is
//! every run. A followed stream of a team goes on while its reader may act in
//! the team. Each test serves the module's own handler through the daemon's
//! real authentication stack.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::routing::get;
use axum::Router;
use chrono::Utc;
use tokio::time::{timeout_at, Instant};

use aegis_orchestrator_core::application::CorrelatedActivityStreamService;
use aegis_orchestrator_core::domain::agent::AgentId;
use aegis_orchestrator_core::domain::events::ExecutionEvent;
use aegis_orchestrator_core::domain::execution::{
    Execution, ExecutionId, ExecutionInput, LlmInteraction,
};
use aegis_orchestrator_core::domain::iam::AegisRole;
use aegis_orchestrator_core::domain::repository::{ExecutionRepository, RepositoryError};
use aegis_orchestrator_core::domain::team::{
    Membership, MembershipRole, Team, TeamId, TeamRepository, TeamSlug,
};
use aegis_orchestrator_core::domain::tenancy::TenantTier;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::InMemoryExecutionRepository;

use super::{stream_agent_events_handler, AgentEventsRoute};
use crate::daemon::handlers::test_support::{
    consumer, identity_provider, operator, serve_with_teams, service_account, tenant_user,
    ChangingMemberships, Teams,
};

const STARTER: &str = "11110000-starter";
const COLLEAGUE: &str = "22220000-colleague";
const OWNER: &str = "33330000-owner";
const COMPANY: &str = "acme";
const COMPANY_STARTER: &str = "company-starter";
const COMPANY_COLLEAGUE: &str = "company-colleague";
const SCOPES: &str = "agent:logs";
/// Longer than a followed stream of a team waits before it asks again.
const ASKED_AGAIN: Duration = Duration::from_millis(700);

/// A team as it is now: a test suspends it while a stream is open.
struct ChangingTeam(parking_lot::Mutex<Team>);

impl ChangingTeam {
    fn now(&self) -> Teams {
        Teams(vec![self.0.lock().clone()])
    }

    fn suspend(&self) {
        self.0.lock().suspend().expect("the team is suspended");
    }
}

#[async_trait]
impl TeamRepository for ChangingTeam {
    async fn save(&self, _: &Team) -> Result<(), RepositoryError> {
        Ok(())
    }
    async fn find_by_id(&self, id: &TeamId) -> Result<Option<Team>, RepositoryError> {
        self.now().find_by_id(id).await
    }
    async fn find_by_slug(&self, slug: &TeamSlug) -> Result<Option<Team>, RepositoryError> {
        self.now().find_by_slug(slug).await
    }
    async fn find_by_owner(&self, owner: &str) -> Result<Vec<Team>, RepositoryError> {
        self.now().find_by_owner(owner).await
    }
    async fn find_by_tenant_id(&self, tenant: &TenantId) -> Result<Option<Team>, RepositoryError> {
        self.now().find_by_tenant_id(tenant).await
    }
    async fn delete(&self, _: &TeamId) -> Result<(), RepositoryError> {
        Ok(())
    }
}

struct World {
    base: String,
    team: TenantId,
    company: TenantId,
    agent: AgentId,
    repo: Arc<InMemoryExecutionRepository>,
    bus: Arc<EventBus>,
    teams: Arc<ChangingTeam>,
    memberships: Arc<ChangingMemberships>,
}

async fn world() -> World {
    let team =
        Team::provision("Agents".into(), OWNER.into(), TenantTier::Business).expect("a team");
    let tenant = team.tenant_id.clone();
    let memberships = Arc::new(ChangingMemberships::new(
        [
            (OWNER, MembershipRole::Owner),
            (STARTER, MembershipRole::Member),
            (COLLEAGUE, MembershipRole::Member),
        ]
        .into_iter()
        .map(|(sub, role)| Membership::new_active(team.id, sub.into(), role))
        .collect(),
    ));
    let teams = Arc::new(ChangingTeam(parking_lot::Mutex::new(team)));
    let repo = Arc::new(InMemoryExecutionRepository::new());
    let bus = Arc::new(EventBus::new(256));
    let router = Router::new()
        .route(
            "/v1/agents/{agent_id}/events",
            get(stream_agent_events_handler),
        )
        .with_state(AgentEventsRoute {
            activity: Arc::new(CorrelatedActivityStreamService::new(
                bus.clone(),
                repo.clone(),
                None,
            )),
            teams: Some(teams.clone()),
            memberships: Some(memberships.clone()),
        });
    let base = serve_with_teams(
        router,
        Some(identity_provider(&[
            (STARTER, consumer(STARTER), SCOPES),
            (COLLEAGUE, consumer(COLLEAGUE), SCOPES),
            (OWNER, consumer(OWNER), SCOPES),
            ("worker", service_account(), SCOPES),
            ("operator", operator(AegisRole::Admin), SCOPES),
            (
                COMPANY_STARTER,
                tenant_user(COMPANY_STARTER, COMPANY),
                SCOPES,
            ),
            (
                COMPANY_COLLEAGUE,
                tenant_user(COMPANY_COLLEAGUE, COMPANY),
                SCOPES,
            ),
        ])),
        Some(memberships.clone()),
        Some(teams.clone()),
    )
    .await;
    World {
        base,
        team: tenant,
        company: TenantId::from_realm_slug(COMPANY).expect("a company's tenant"),
        agent: AgentId::new(),
        repo,
        bus,
        teams,
        memberships,
    }
}

impl World {
    /// A run of the agent in `tenant`, started by `starter` `minutes` ago,
    /// whose model was asked and answered with the run's own id.
    async fn a_run(&self, tenant: &TenantId, starter: Option<&str>, minutes: i64) -> ExecutionId {
        let mut run = Execution::new(
            self.agent,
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
        run.started_at = Utc::now() - chrono::Duration::minutes(minutes);
        run.start();
        run.start_iteration("generate".to_string())
            .expect("an iteration");
        run.add_llm_interaction(
            1,
            LlmInteraction {
                provider: "openai".to_string(),
                model: "a-model".to_string(),
                prompt: asked(run.id),
                response: answered(run.id),
                timestamp: Utc::now(),
            },
        )
        .expect("the model's answer");
        self.repo
            .save_for_tenant(tenant, &run)
            .await
            .expect("the run is saved");
        run.id
    }

    async fn ask(
        &self,
        bearer: &str,
        workspace: Option<&TenantId>,
        follow: bool,
    ) -> reqwest::Response {
        let mut request = reqwest::Client::new()
            .get(format!(
                "{}/v1/agents/{}/events?follow={follow}",
                self.base, self.agent.0
            ))
            .bearer_auth(bearer);
        if let Some(workspace) = workspace {
            request = request.header("X-Tenant-Id", workspace.as_str());
        }
        request.send().await.expect("loopback request")
    }

    /// The events so far, asked for once.
    async fn once(&self, bearer: &str, workspace: Option<&TenantId>) -> String {
        let response = self.ask(bearer, workspace, false).await;
        assert_eq!(response.status().as_u16(), 200, "{bearer}");
        response.text().await.expect("the events")
    }

    async fn follow(&self, bearer: &str, workspace: Option<&TenantId>) -> Followed {
        let response = self.ask(bearer, workspace, true).await;
        assert_eq!(response.status().as_u16(), 200, "{bearer}");
        Followed {
            response,
            read: String::new(),
        }
    }

    /// `run` prints `line` now.
    fn prints(&self, run: ExecutionId, line: &str) {
        self.bus
            .publish_execution_event(ExecutionEvent::ConsoleOutput {
                execution_id: run,
                agent_id: self.agent,
                iteration_number: 1,
                stream: "stdout".to_string(),
                content: line.to_string(),
                timestamp: Utc::now(),
            });
    }
}

/// An open stream and what it has sent.
struct Followed {
    response: reqwest::Response,
    read: String,
}

impl Followed {
    /// Reads on until `text` has been sent; `false` when the stream ends or
    /// five seconds pass first.
    async fn sends(&mut self, text: &str) -> bool {
        let until = Instant::now() + Duration::from_secs(5);
        while !self.read.contains(text) {
            match timeout_at(until, self.response.chunk()).await {
                Ok(Ok(Some(bytes))) => self.read.push_str(&String::from_utf8_lossy(&bytes)),
                _ => return false,
            }
        }
        true
    }

    /// Whether the stream ends within `limit`.
    async fn ends_within(&mut self, limit: Duration) -> bool {
        let until = Instant::now() + limit;
        loop {
            match timeout_at(until, self.response.chunk()).await {
                Ok(Ok(Some(bytes))) => self.read.push_str(&String::from_utf8_lossy(&bytes)),
                Ok(_) => return true,
                Err(_) => return false,
            }
        }
    }
}

fn asked(run: ExecutionId) -> String {
    format!("asked in {}", run.0)
}

fn answered(run: ExecutionId) -> String {
    format!("answered in {}", run.0)
}

/// `events` hold what was asked and answered in each of `these`, and name
/// none of `others`.
fn assert_holds(who: &str, events: &str, these: &[ExecutionId], others: &[ExecutionId]) {
    for run in these {
        assert!(
            events.contains(&asked(*run)) && events.contains(&answered(*run)),
            "{who} is not shown run {run}: {events}"
        );
    }
    for run in others {
        assert!(
            !events.contains(&run.0.to_string()),
            "{who} is shown run {run}: {events}"
        );
    }
}

/// Each member of a team is shown every run of the agent there, whoever
/// started it, once and while they follow.
#[tokio::test]
async fn in_a_team_each_member_is_shown_every_run() {
    let w = world().await;
    let team = w.team.clone();
    let runs = [
        w.a_run(&team, Some(STARTER), 3).await,
        w.a_run(&team, Some(COLLEAGUE), 2).await,
        w.a_run(&team, None, 1).await,
    ];
    for member in [STARTER, COLLEAGUE, OWNER] {
        let events = w.once(member, Some(&team)).await;
        assert_holds(member, &events, &runs, &[]);

        let mut followed = w.follow(member, Some(&team)).await;
        assert!(followed.sends(&answered(runs[2])).await, "{member}");
        for (at, run) in runs.into_iter().enumerate() {
            let line = format!("line {at} for {member}");
            w.prints(run, &line);
            assert!(followed.sends(&line).await, "{member}: {}", followed.read);
        }
    }
}

/// In a company's tenant each person is shown the runs they started.
#[tokio::test]
async fn in_a_companys_tenant_each_person_is_shown_the_runs_they_started() {
    let w = world().await;
    let company = w.company.clone();
    let starters = w.a_run(&company, Some(COMPANY_STARTER), 3).await;
    let colleagues = w.a_run(&company, Some(COMPANY_COLLEAGUE), 2).await;
    let nobodys = w.a_run(&company, None, 1).await;
    for (who, own, other) in [
        (COMPANY_STARTER, starters, colleagues),
        (COMPANY_COLLEAGUE, colleagues, starters),
    ] {
        let events = w.once(who, None).await;
        assert_holds(who, &events, &[own], &[other, nobodys]);
    }
}

/// The same while the stream is followed: a run of somebody else that goes
/// on, and one that starts, send nothing on it.
#[tokio::test]
async fn in_a_companys_tenant_a_followed_stream_carries_its_readers_runs() {
    let w = world().await;
    let company = w.company.clone();
    let own = w.a_run(&company, Some(COMPANY_STARTER), 3).await;
    let other = w.a_run(&company, Some(COMPANY_COLLEAGUE), 2).await;
    let mut followed = w.follow(COMPANY_STARTER, None).await;
    assert!(followed.sends(&answered(own)).await, "{}", followed.read);

    let later = w.a_run(&company, Some(COMPANY_COLLEAGUE), 0).await;
    let own_later = w.a_run(&company, Some(COMPANY_STARTER), 0).await;
    w.prints(other, "a line of another's run");
    w.prints(later, "a line of another's later run");
    w.prints(own, "a line of their own run");
    w.prints(own_later, "a line of their own later run");
    assert!(
        followed.sends("a line of their own later run").await,
        "{}",
        followed.read
    );
    assert!(followed.read.contains("a line of their own run"));
    assert_holds(COMPANY_STARTER, &followed.read, &[own], &[other, later]);
}

/// Fifty newer runs of one person do not take the place of another's.
#[tokio::test]
async fn fifty_newer_runs_of_one_person_leave_the_other_theirs() {
    let w = world().await;
    let company = w.company.clone();
    let own = w.a_run(&company, Some(COMPANY_STARTER), 100).await;
    for minutes in 0..50 {
        w.a_run(&company, Some(COMPANY_COLLEAGUE), minutes).await;
    }
    let events = w.once(COMPANY_STARTER, None).await;
    assert_holds(COMPANY_STARTER, &events, &[own], &[]);
}

/// A followed stream of a team goes on while its reader is a member and ends
/// when they are none any more.
#[tokio::test]
async fn a_followed_stream_of_a_team_ends_with_the_membership() {
    let w = world().await;
    let run = w.a_run(&w.team, Some(STARTER), 1).await;
    let mut followed = w.follow(COLLEAGUE, Some(&w.team)).await;
    assert!(!followed.ends_within(ASKED_AGAIN).await);
    w.prints(run, "still a member");
    assert!(followed.sends("still a member").await, "{}", followed.read);

    w.memberships.leave(COLLEAGUE);
    assert!(followed.ends_within(Duration::from_secs(5)).await);
}

/// It ends too once nobody can say whether its reader is a member, and a
/// stream of a person's own workspace goes on.
#[tokio::test]
async fn a_followed_stream_of_a_team_ends_when_memberships_cannot_be_read() {
    let w = world().await;
    let mut in_team = w.follow(STARTER, Some(&w.team)).await;
    let mut personal = w.follow(STARTER, None).await;
    assert!(!in_team.ends_within(ASKED_AGAIN).await);

    w.memberships.stop_answering();
    assert!(in_team.ends_within(Duration::from_secs(5)).await);
    assert!(!personal.ends_within(ASKED_AGAIN).await);
}

/// It ends when the team is suspended.
#[tokio::test]
async fn a_followed_stream_of_a_team_ends_when_the_team_is_suspended() {
    let w = world().await;
    let mut followed = w.follow(OWNER, Some(&w.team)).await;
    assert!(!followed.ends_within(ASKED_AGAIN).await);

    w.teams.suspend();
    assert!(followed.ends_within(Duration::from_secs(5)).await);
}

/// The events of a team's agent are opened only for somebody who is a member
/// when they ask, also while an earlier request of theirs is remembered.
#[tokio::test]
async fn a_teams_events_are_opened_only_for_a_member_of_that_moment() {
    for (unreadable, status, error) in [
        (false, 403, "not_a_team_member"),
        (true, 503, "membership_unavailable"),
    ] {
        let w = world().await;
        let run = w.a_run(&w.team, Some(STARTER), 1).await;
        let events = w.once(COLLEAGUE, Some(&w.team)).await;
        assert_holds(COLLEAGUE, &events, &[run], &[]);

        if unreadable {
            w.memberships.stop_answering();
        } else {
            w.memberships.leave(COLLEAGUE);
        }
        for follow in [false, true] {
            let response = w.ask(COLLEAGUE, Some(&w.team), follow).await;
            assert_eq!(response.status().as_u16(), status, "follow: {follow}");
            let body = response.text().await.expect("the refusal");
            assert!(body.contains(error), "follow: {follow}: {body}");
            assert_holds(COLLEAGUE, &body, &[], &[run]);
        }
    }
}

/// In a person's own workspace every run of the agent is shown, also one
/// that no person started, once and followed; none of the team's is.
#[tokio::test]
async fn in_a_persons_own_workspace_every_run_is_shown() {
    let w = world().await;
    let own = TenantId::for_consumer_user(STARTER).expect("the starter's own tenant");
    let started = w.a_run(&own, Some(STARTER), 3).await;
    let nobodys = w.a_run(&own, None, 2).await;
    let in_team = w.a_run(&w.team, Some(STARTER), 1).await;

    let events = w.once(STARTER, None).await;
    assert_holds(STARTER, &events, &[started, nobodys], &[in_team]);

    let mut followed = w.follow(STARTER, None).await;
    assert!(!followed.ends_within(ASKED_AGAIN).await);
    w.prints(nobodys, "a line of a run no person started");
    assert!(
        followed.sends("a line of a run no person started").await,
        "{}",
        followed.read
    );
}

/// A service account that names a team is shown every run there, and an
/// operator every run of the system tenant.
#[tokio::test]
async fn a_service_account_and_an_operator_are_shown_every_run() {
    let w = world().await;
    let system = TenantId::system();
    let starters = w.a_run(&w.team, Some(STARTER), 4).await;
    let colleagues = w.a_run(&w.team, Some(COLLEAGUE), 3).await;
    let anothers = w.a_run(&system, Some("another-operator"), 2).await;
    let nobodys = w.a_run(&system, None, 1).await;

    let events = w.once("worker", Some(&w.team)).await;
    assert_holds("worker", &events, &[starters, colleagues], &[anothers]);
    let events = w.once("operator", None).await;
    assert_holds("operator", &events, &[anothers, nobodys], &[starters]);
}

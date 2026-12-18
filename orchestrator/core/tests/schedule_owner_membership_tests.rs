// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A schedule acts only while its owner is a member of its workspace
//!
//! A schedule made in a team's workspace runs in that workspace as its
//! owner. Its owner may run it now from any workspace they are standing in.
//! Once the owner is no longer a member of the team, a run asked for now, a
//! scheduled fire and a resume are each refused with a sentence naming the
//! workspace, and nothing starts. A schedule in the owner's own workspace is
//! never refused this way.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use aegis_orchestrator_core::application::ports::{
    ScheduleEnginePort, TemporalScheduleDescription, TemporalScheduleSpec,
};
use aegis_orchestrator_core::application::schedule_service::{
    ScheduleError, ScheduleReader, ScheduleService, ScheduledRunPort, MEMBERSHIP_UNREAD_REFUSAL,
    WORKSPACE_GONE_REFUSAL,
};
use aegis_orchestrator_core::domain::execution::{ExecutionId, ExecutionStatus};
use aegis_orchestrator_core::domain::iam::{IdentityKind, UserIdentity, ZaruTier};
use aegis_orchestrator_core::domain::repository::RepositoryError;
use aegis_orchestrator_core::domain::schedule::{
    FireOutcome, Schedule, ScheduleDraft, ScheduleRepository, ScheduleState, TargetKind,
};
use aegis_orchestrator_core::domain::team::{
    Membership, MembershipRepository, Team, TeamId, TeamRepository, TeamSlug,
};
use aegis_orchestrator_core::domain::tenancy::TenantTier;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::repositories::postgres_schedule::InMemoryScheduleRepository;
use async_trait::async_trait;
use chrono::{TimeZone, Utc};

const OWNER: &str = "owner";
const LEFT: &str = "the owner is no longer a member of Night Shift";

fn owner() -> UserIdentity {
    UserIdentity {
        sub: OWNER.into(),
        realm_slug: "zaru-consumer".into(),
        email: None,
        email_verified: true,
        name: None,
        identity_kind: IdentityKind::ConsumerUser {
            zaru_tier: ZaruTier::Pro,
            tenant_id: own_tenant(),
        },
    }
}

fn own_tenant() -> TenantId {
    TenantId::for_consumer_user(OWNER).unwrap()
}

struct NoEngine;

#[async_trait]
impl ScheduleEnginePort for NoEngine {
    async fn create_schedule(&self, _: &TemporalScheduleSpec) -> anyhow::Result<()> {
        Ok(())
    }
    async fn update_schedule(&self, _: &TemporalScheduleSpec) -> anyhow::Result<()> {
        Ok(())
    }
    async fn set_schedule_paused(&self, _: &str, _: bool) -> anyhow::Result<()> {
        Ok(())
    }
    async fn delete_schedule(&self, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn describe_schedule(
        &self,
        _: &str,
    ) -> anyhow::Result<Option<TemporalScheduleDescription>> {
        Ok(None)
    }
}

/// Records the tenant each started run acts in.
#[derive(Default)]
struct Starts(Mutex<Vec<String>>);

#[async_trait]
impl ScheduledRunPort for Starts {
    async fn start(&self, schedule: &Schedule, _: &UserIdentity) -> Result<ExecutionId, String> {
        self.0
            .lock()
            .unwrap()
            .push(schedule.tenant_id.as_str().to_string());
        Ok(ExecutionId::new())
    }
    async fn run_status(
        &self,
        _: TargetKind,
        _: &TenantId,
        _: ExecutionId,
    ) -> anyhow::Result<Option<ExecutionStatus>> {
        Ok(Some(ExecutionStatus::Completed))
    }
}

struct Teams(Team);

#[async_trait]
impl TeamRepository for Teams {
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
        Ok(Some(self.0.clone()).filter(|team| &team.tenant_id == tenant_id))
    }
    async fn delete(&self, _: &TeamId) -> Result<(), RepositoryError> {
        Ok(())
    }
}

/// The team's active members, by `sub`; while `unreadable` is set, the
/// read of a membership fails.
#[derive(Default)]
struct Members(Mutex<Vec<String>>, AtomicBool);

#[async_trait]
impl MembershipRepository for Members {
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
    async fn is_active_member(&self, user_id: &str, _: &TeamId) -> Result<bool, RepositoryError> {
        if self.1.load(Ordering::SeqCst) {
            return Err(RepositoryError::Database(
                "the store cannot be reached".into(),
            ));
        }
        Ok(self.0.lock().unwrap().iter().any(|sub| sub == user_id))
    }
    async fn count_active(&self, _: &TeamId) -> Result<u32, RepositoryError> {
        Ok(0)
    }
    async fn revoke(&self, _: &TeamId, user_id: &str) -> Result<(), RepositoryError> {
        self.0.lock().unwrap().retain(|sub| sub != user_id);
        Ok(())
    }
}

struct Fixture {
    service: ScheduleService,
    store: Arc<InMemoryScheduleRepository>,
    starts: Arc<Starts>,
    members: Arc<Members>,
    team: Team,
}

/// A service over a team "Night Shift" the owner is an active member of.
fn fixture() -> Fixture {
    let team = Team::provision("Night Shift".into(), "founder".into(), TenantTier::Business)
        .expect("team");
    let store = Arc::new(InMemoryScheduleRepository::new());
    let starts = Arc::new(Starts::default());
    let members = Arc::new(Members(
        Mutex::new(vec![OWNER.to_string()]),
        AtomicBool::new(false),
    ));
    let service = ScheduleService::new(store.clone(), Arc::new(NoEngine), starts.clone());
    service.set_teams(Arc::new(Teams(team.clone())), members.clone());
    Fixture {
        service,
        store,
        starts,
        members,
        team,
    }
}

/// A recurring schedule of the owner's in `tenant`, stored in `state`.
async fn stored(f: &Fixture, tenant: &TenantId, state: ScheduleState) -> Schedule {
    let draft: ScheduleDraft = serde_json::from_value(serde_json::json!({
        "name": "Weekday triage",
        "target_kind": "agent",
        "target": "mail-triage",
        "recurrence": { "cron": "0 15 * * 1-5", "timezone": "UTC" },
    }))
    .expect("draft");
    let mut schedule =
        Schedule::create(draft, &owner(), tenant.clone(), Utc::now()).expect("schedule");
    schedule.state = state;
    f.store.insert(&schedule).await.unwrap();
    schedule
}

async fn leaves(f: &Fixture) {
    f.members.revoke(&f.team.id, OWNER).await.unwrap();
}

/// Each fire of the schedule as (outcome, detail), newest first.
async fn fires(f: &Fixture, schedule: &Schedule) -> Vec<(FireOutcome, Option<String>)> {
    f.store
        .fires(schedule.id, 10)
        .await
        .unwrap()
        .into_iter()
        .map(|fire| (fire.outcome, fire.detail))
        .collect()
}

fn started(f: &Fixture) -> Vec<String> {
    f.starts.0.lock().unwrap().clone()
}

/// The owner, standing in their own workspace, runs a schedule made in a
/// team's workspace: it starts, in the team's workspace.
#[tokio::test]
async fn the_owner_runs_a_team_schedule_now_from_another_workspace() {
    let f = fixture();
    let schedule = stored(&f, &f.team.tenant_id, ScheduleState::Paused).await;
    let pressed = f
        .service
        .run_now(&owner(), schedule.id)
        .await
        .map(|run| run.fire.outcome);
    assert_eq!(
        (pressed, started(&f)),
        (
            Ok(FireOutcome::Started),
            vec![f.team.tenant_id.as_str().to_string()]
        ),
        "a run asked for now from another workspace did not start in the schedule's own"
    );
}

/// A run asked for now by an owner who left the team is refused with the
/// sentence, recorded as refused with it, and starts nothing.
#[tokio::test]
async fn run_now_is_refused_once_the_owner_left_the_schedules_workspace() {
    let f = fixture();
    let schedule = stored(&f, &f.team.tenant_id, ScheduleState::Paused).await;
    leaves(&f).await;
    let pressed = f
        .service
        .run_now(&owner(), schedule.id)
        .await
        .map(|run| run.fire.outcome);
    assert_eq!(
        (pressed, fires(&f, &schedule).await, started(&f)),
        (
            Err(ScheduleError::Refused(LEFT.into())),
            vec![(FireOutcome::Refused, Some(LEFT.to_string()))],
            Vec::new(),
        ),
        "a run asked for now by an owner who left the workspace was not refused and recorded"
    );
}

/// A scheduled fire for an owner who left the team is recorded as refused
/// with the sentence and starts nothing.
#[tokio::test]
async fn a_fire_is_refused_once_the_owner_left_the_schedules_workspace() {
    let f = fixture();
    let schedule = stored(&f, &f.team.tenant_id, ScheduleState::Active).await;
    leaves(&f).await;
    let fire = f
        .service
        .fire(
            &f.team.tenant_id,
            schedule.id,
            Utc.with_ymd_and_hms(2026, 12, 17, 15, 0, 0).unwrap(),
        )
        .await
        .map(|fire| (fire.outcome, fire.detail));
    assert_eq!(
        (fire, started(&f)),
        (
            Ok((FireOutcome::Refused, Some(LEFT.to_string()))),
            Vec::new()
        ),
        "a fire for an owner who left the workspace was not recorded as refused"
    );
}

/// A resume by an owner who left the team is refused with the sentence and
/// the schedule stays paused.
#[tokio::test]
async fn resume_is_refused_once_the_owner_left_the_schedules_workspace() {
    let f = fixture();
    let schedule = stored(&f, &f.team.tenant_id, ScheduleState::Paused).await;
    leaves(&f).await;
    let resumed = f
        .service
        .resume(&owner(), schedule.id)
        .await
        .map(|view| view.schedule.state);
    let state = f
        .service
        .get(&ScheduleReader::Owner { sub: OWNER.into() }, schedule.id)
        .await
        .map(|view| view.schedule.state);
    assert_eq!(
        (resumed, state),
        (
            Err(ScheduleError::Refused(LEFT.into())),
            Ok(ScheduleState::Paused)
        ),
        "a resume by an owner who left the workspace was not refused"
    );
}

/// A membership that cannot be read refuses: the run asked for now is
/// recorded refused and starts nothing.
#[tokio::test]
async fn a_membership_that_cannot_be_read_refuses() {
    let f = fixture();
    let schedule = stored(&f, &f.team.tenant_id, ScheduleState::Paused).await;
    f.members.1.store(true, Ordering::SeqCst);
    let pressed = f
        .service
        .run_now(&owner(), schedule.id)
        .await
        .map(|run| run.fire.outcome);
    assert_eq!(
        (pressed, started(&f)),
        (
            Err(ScheduleError::Refused(MEMBERSHIP_UNREAD_REFUSAL.into())),
            Vec::new()
        ),
        "a run started though its owner's membership could not be read"
    );
}

/// A schedule whose team no longer exists is refused and starts nothing.
#[tokio::test]
async fn a_schedule_of_a_team_that_is_gone_is_refused() {
    let f = fixture();
    let gone = Team::provision("Day Shift".into(), "founder".into(), TenantTier::Business)
        .expect("team")
        .tenant_id;
    let schedule = stored(&f, &gone, ScheduleState::Paused).await;
    let pressed = f
        .service
        .run_now(&owner(), schedule.id)
        .await
        .map(|run| run.fire.outcome);
    assert_eq!(
        (pressed, started(&f)),
        (
            Err(ScheduleError::Refused(WORKSPACE_GONE_REFUSAL.into())),
            Vec::new()
        ),
        "a run started in the workspace of a team that is gone"
    );
}

/// While the owner is a member, and in the owner's own workspace always,
/// a fire, a run asked for now and a resume go through.
#[tokio::test]
async fn a_member_and_a_personal_schedule_are_not_refused() {
    let f = fixture();
    let team = stored(&f, &f.team.tenant_id, ScheduleState::Active).await;
    let fired = f
        .service
        .fire(
            &f.team.tenant_id,
            team.id,
            Utc.with_ymd_and_hms(2026, 12, 17, 15, 0, 0).unwrap(),
        )
        .await
        .map(|fire| fire.outcome);
    leaves(&f).await;
    let own = stored(&f, &own_tenant(), ScheduleState::Paused).await;
    let pressed = f
        .service
        .run_now(&owner(), own.id)
        .await
        .map(|run| run.fire.outcome);
    let resumed = f
        .service
        .resume(&owner(), own.id)
        .await
        .map(|view| view.schedule.state);
    assert_eq!(
        (fired, pressed, resumed),
        (
            Ok(FireOutcome::Started),
            Ok(FireOutcome::Started),
            Ok(ScheduleState::Active)
        ),
        "a member's fire or a personal schedule was refused"
    );
}

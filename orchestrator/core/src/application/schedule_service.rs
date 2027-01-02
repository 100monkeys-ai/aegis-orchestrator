// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Schedule service (AEGIS ADR-139 N1 to N8)
//!
//! Creates, changes, pauses, resumes and deletes a person's schedules over a
//! Temporal Schedule each ([`ScheduleEnginePort`]); answers a Temporal
//! Schedule's fire by starting the run as the schedule's owner
//! ([`ScheduledRunPort`]); and, at boot, re-creates any Temporal Schedule
//! that has gone missing.
//!
//! The row is written first and the Temporal Schedule second; when Temporal
//! refuses, the row is taken back and the caller is told nothing was saved
//! (N5). A fire is decided once per (schedule, scheduled time): a repeated
//! fire answers the first one's row (N6).

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use crate::application::agent::AgentLifecycleService;
use crate::application::execution::ExecutionService;
use crate::application::ports::{ScheduleEnginePort, TemporalScheduleSpec};
use crate::application::start_workflow_execution::{
    StartWorkflowExecutionRequest, StartWorkflowExecutionUseCase,
};
use crate::application::workspace_suspension::{Suspension, Suspensions};
use crate::domain::execution::{ExecutionError, ExecutionId, ExecutionInput, ExecutionStatus};
use crate::domain::iam::UserIdentity;
use crate::domain::repository::{ArchivedTarget, RepositoryError, WorkflowExecutionRepository};
use crate::domain::schedule::{
    count_refusal, paused_after_refusals, FireClaim, FireOutcome, Schedule, ScheduleDraft,
    ScheduleFire, ScheduleId, SchedulePatch, ScheduleRepository, ScheduleState, TargetKind,
    MAX_SCHEDULES_PER_OWNER, OVERLAP_REFUSAL, REFUSALS_BEFORE_PAUSE,
    SCHEDULED_RUN_SECURITY_CONTEXT, UNAVAILABLE_REFUSAL,
};
use crate::domain::tenant::TenantId;

/// Why a schedule call was not done.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ScheduleError {
    /// The request was refused before anything was stored: the sentence.
    #[error("{0}")]
    Refused(String),
    /// No such schedule, or not the caller's.
    #[error("Not found")]
    NotFound,
    /// The caller may read but not do this.
    #[error("{0}")]
    Forbidden(String),
    /// Temporal could not be reached; nothing was saved (N5).
    #[error("{}", UNAVAILABLE_REFUSAL)]
    Unavailable,
    /// A run asked for now while the schedule's last run is still running.
    #[error("{}", OVERLAP_REFUSAL)]
    Overlap,
    #[error("Schedule store failed: {0}")]
    Repository(String),
    /// The schedule names an archived version; the refusal names the
    /// active one (AEGIS ADR-148, A10).
    #[error("{0}")]
    Archived(ArchivedTarget),
}

impl From<RepositoryError> for ScheduleError {
    fn from(e: RepositoryError) -> Self {
        Self::Repository(e.to_string())
    }
}

/// Starts a schedule's run as its owner, and reads a run's status (N7, N8).
#[async_trait]
pub trait ScheduledRunPort: Send + Sync {
    /// Start the run exactly as the starting tool would for the owner;
    /// `Err` carries the refusal's sentence.
    async fn start(&self, schedule: &Schedule, owner: &UserIdentity)
        -> Result<ExecutionId, String>;

    /// The status of a run the schedule started; `None` when it is gone.
    async fn run_status(
        &self,
        kind: TargetKind,
        tenant: &TenantId,
        execution_id: ExecutionId,
    ) -> anyhow::Result<Option<ExecutionStatus>>;

    /// The refusal a new schedule naming an archived version is answered
    /// with, its target resolved as a run's is (AEGIS ADR-148, A10);
    /// `None` when the target resolves to an active row or to none.
    async fn archived_target(
        &self,
        _schedule: &Schedule,
    ) -> anyhow::Result<Option<ArchivedTarget>> {
        Ok(None)
    }
}

/// Who reads a schedule.
#[derive(Debug, Clone)]
pub enum ScheduleReader {
    /// The owner, by `sub`.
    Owner { sub: String },
    /// An operator, reading one tenant's schedules.
    Operator { tenant: TenantId },
}

/// A schedule as its routes answer it.
#[derive(Debug, Clone)]
pub struct ScheduleView {
    pub schedule: Schedule,
    /// Temporal's next action time; `None` when paused or completed, and
    /// while its workspace is suspended.
    pub next_run_at: Option<DateTime<Utc>>,
    /// Its workspace's suspension, during which it starts nothing. Its own
    /// state stays its owner's, so it goes on when the workspace does.
    pub suspension: Option<Suspension>,
    /// The newest fire.
    pub last_run: Option<ScheduleFire>,
}

/// One fire with its run's status, for `GET /v1/schedules/{id}/runs`.
#[derive(Debug, Clone)]
pub struct ScheduleRunView {
    pub fire: ScheduleFire,
    pub kind: TargetKind,
    pub status: Option<ExecutionStatus>,
}

pub struct ScheduleService {
    repo: Arc<dyn ScheduleRepository>,
    engine: Arc<dyn ScheduleEnginePort>,
    runs: Arc<dyn ScheduledRunPort>,
    /// The owner's tier when a run starts (AEGIS ADR-081, Update of
    /// 2026-12-12). Unset on a node with no database: Free.
    person_tiers: Option<Arc<dyn crate::application::person_tier::PersonTiers>>,
    /// The owner's profiles, read to refuse a schedule naming a connection
    /// outside its profiles (AEGIS ADR-140 D10, relaxed by the Updates,
    /// 2026-12-13). Unset on a node without profiles.
    profiles: std::sync::OnceLock<Arc<dyn crate::application::profile_service::RunProfiles>>,
    /// The teams and their members, read when a schedule in a team's
    /// workspace is about to act ([`Self::owner_left`]). Unset on a node
    /// without teams.
    teams: std::sync::OnceLock<(
        Arc<dyn crate::domain::team::TeamRepository>,
        Arc<dyn crate::domain::team::MembershipRepository>,
    )>,
    /// Where a workspace's suspension is read. Unset, as on a node with no
    /// database, no workspace is suspended.
    suspensions: std::sync::OnceLock<Suspensions>,
}

fn engine_spec(schedule: &Schedule) -> TemporalScheduleSpec {
    TemporalScheduleSpec {
        temporal_schedule_id: schedule.temporal_schedule_id.clone(),
        schedule_id: schedule.id.to_string(),
        tenant_id: schedule.tenant_id.as_str().to_string(),
        timing: schedule.timing.clone(),
        paused: schedule.state != ScheduleState::Active,
    }
}

/// The refusal a schedule in a team's workspace is answered and recorded
/// with once its owner is no longer an active member of the team.
pub fn owner_left_refusal(workspace: &str) -> String {
    format!("the owner is no longer a member of {workspace}")
}

/// The refusal of a schedule whose team is gone.
pub const WORKSPACE_GONE_REFUSAL: &str = "the workspace this schedule belongs to no longer exists";

/// The refusal while the owner's membership cannot be read.
pub const MEMBERSHIP_UNREAD_REFUSAL: &str =
    "the owner's membership of the schedule's workspace could not be read";

fn is_running(status: &ExecutionStatus) -> bool {
    matches!(status, ExecutionStatus::Pending | ExecutionStatus::Running)
}

impl ScheduleService {
    pub fn new(
        repo: Arc<dyn ScheduleRepository>,
        engine: Arc<dyn ScheduleEnginePort>,
        runs: Arc<dyn ScheduledRunPort>,
    ) -> Self {
        Self {
            repo,
            engine,
            runs,
            person_tiers: None,
            profiles: std::sync::OnceLock::new(),
            teams: std::sync::OnceLock::new(),
            suspensions: std::sync::OnceLock::new(),
        }
    }

    /// Start nothing in a suspended workspace, as a node wires it after the
    /// schedule service is built; a second call keeps the first.
    pub fn set_suspensions(&self, suspensions: Suspensions) {
        let _ = self.suspensions.set(suspensions);
    }

    /// The suspension of the schedule's workspace now.
    async fn suspension(&self, schedule: &Schedule) -> Result<Option<Suspension>, RepositoryError> {
        match self.suspensions.get() {
            Some(suspensions) => suspensions.of(&schedule.tenant_id).await,
            None => Ok(None),
        }
    }

    /// Read the teams and their members, as a node wires them after the
    /// schedule service is built; a second call keeps the first.
    pub fn set_teams(
        &self,
        teams: Arc<dyn crate::domain::team::TeamRepository>,
        memberships: Arc<dyn crate::domain::team::MembershipRepository>,
    ) {
        let _ = self.teams.set((teams, memberships));
    }

    /// Read the owner's profiles when a schedule names its own connections
    /// beside a profile.
    pub fn with_profiles(
        self,
        profiles: Arc<dyn crate::application::profile_service::RunProfiles>,
    ) -> Self {
        self.set_profiles(profiles);
        self
    }

    /// [`Self::with_profiles`] on a service already shared, as a node wires
    /// its profiles after the schedule service is built; a second call
    /// keeps the first.
    pub fn set_profiles(
        &self,
        profiles: Arc<dyn crate::application::profile_service::RunProfiles>,
    ) {
        let _ = self.profiles.set(profiles);
    }

    /// AEGIS ADR-140 D10, relaxed (Updates, 2026-12-13): a schedule on a
    /// profile may name a subset of its profiles' connections, read as its
    /// owner's; one naming a connection outside them is refused with the
    /// profile named, before anything is stored.
    async fn refuse_connections_outside(&self, schedule: &Schedule) -> Result<(), ScheduleError> {
        use crate::application::profile_chain::{contexts_outside_chain, ChainRefusal};
        let chain = crate::domain::execution::ProfileChain::of(
            schedule.profile_id,
            schedule.profile_bounds.iter().copied(),
        );
        let profiles = self.profiles.get().map(|profiles| profiles.as_ref());
        match contexts_outside_chain(
            profiles,
            &schedule.tenant_id,
            Some(schedule.owner.sub.as_str()),
            &chain,
            schedule.contexts.as_ref(),
        )
        .await
        {
            Ok(None) => Ok(()),
            Ok(Some(sentence)) | Err(ChainRefusal::Refused(sentence)) => {
                Err(ScheduleError::Refused(sentence))
            }
            Err(ChainRefusal::Failed(reason)) => Err(ScheduleError::Repository(reason)),
        }
    }

    /// Start each run at its owner's tier now, read from the database.
    pub fn with_person_tiers(
        mut self,
        tiers: Arc<dyn crate::application::person_tier::PersonTiers>,
    ) -> Self {
        self.person_tiers = Some(tiers);
        self
    }

    /// The identity a run of `schedule` starts as: its owner, at the
    /// owner's tier now.
    async fn owner_identity(&self, schedule: &Schedule) -> Result<UserIdentity, String> {
        let tier = match (&self.person_tiers, schedule.owner.kind) {
            (Some(tiers), crate::domain::schedule::OwnerKind::ConsumerUser) => tiers
                .tier_of(&schedule.owner.sub)
                .await
                .map_err(|e| e.to_string())?,
            _ => crate::domain::iam::ZaruTier::Free,
        };
        schedule.owner.to_identity(&schedule.tenant_id, tier)
    }

    /// Why `schedule` may not act now, when its workspace is a team's and
    /// its owner is no longer an active member of that team; `None` while it
    /// may. A schedule in any other workspace, and every schedule on a node
    /// without teams, may act. Read when a run is asked for now, when a fire
    /// comes due and when the schedule is resumed, so a person removed from
    /// a team starts nothing more in it. A membership that cannot be read
    /// refuses.
    async fn owner_left(&self, schedule: &Schedule) -> Option<String> {
        let (teams, memberships) = self.teams.get()?;
        let team = match teams.find_by_tenant_id(&schedule.tenant_id).await {
            Ok(Some(team)) => team,
            Ok(None) => {
                return crate::domain::team::TeamSlug::parse(schedule.tenant_id.as_str())
                    .is_ok()
                    .then(|| WORKSPACE_GONE_REFUSAL.to_string());
            }
            Err(e) => {
                tracing::error!(schedule_id = %schedule.id, error = %e, "a schedule's team could not be read");
                return Some(MEMBERSHIP_UNREAD_REFUSAL.to_string());
            }
        };
        match memberships
            .is_active_member(&schedule.owner.sub, &team.id)
            .await
        {
            Ok(true) => None,
            Ok(false) => Some(owner_left_refusal(&team.display_name)),
            Err(e) => {
                tracing::error!(schedule_id = %schedule.id, error = %e, "a schedule owner's membership could not be read");
                Some(MEMBERSHIP_UNREAD_REFUSAL.to_string())
            }
        }
    }

    /// Start `schedule`'s run as its owner, in its own workspace; `Err`
    /// carries the refusal's sentence.
    async fn start_as_owner(&self, schedule: &Schedule) -> Result<ExecutionId, String> {
        if let Some(sentence) = self.owner_left(schedule).await {
            return Err(sentence);
        }
        let owner = self.owner_identity(schedule).await?;
        self.runs.start(schedule, &owner).await
    }

    /// The schedule if `reader` may read it.
    async fn readable(
        &self,
        reader: &ScheduleReader,
        id: ScheduleId,
    ) -> Result<Schedule, ScheduleError> {
        let schedule = self
            .repo
            .get(id)
            .await?
            .filter(|s| s.deleted_at.is_none())
            .ok_or(ScheduleError::NotFound)?;
        let allowed = match reader {
            ScheduleReader::Owner { sub } => &schedule.owner.sub == sub,
            ScheduleReader::Operator { tenant } => &schedule.tenant_id == tenant,
        };
        if !allowed {
            return Err(ScheduleError::NotFound);
        }
        Ok(schedule)
    }

    /// The schedule if `owner` owns it.
    async fn owned(&self, owner: &UserIdentity, id: ScheduleId) -> Result<Schedule, ScheduleError> {
        self.readable(
            &ScheduleReader::Owner {
                sub: owner.sub.clone(),
            },
            id,
        )
        .await
    }

    async fn view(&self, schedule: Schedule) -> Result<ScheduleView, ScheduleError> {
        let suspension = if schedule.state == ScheduleState::Completed {
            None
        } else {
            self.suspension(&schedule).await.unwrap_or_else(|e| {
                tracing::warn!(schedule_id = %schedule.id, error = %e, "whether a schedule's workspace is suspended could not be read");
                None
            })
        };
        let next_run_at = if schedule.state == ScheduleState::Active && suspension.is_none() {
            match self
                .engine
                .describe_schedule(&schedule.temporal_schedule_id)
                .await
            {
                Ok(Some(description)) if !description.paused => {
                    description.next_action_times.first().copied()
                }
                Ok(_) => None,
                Err(e) => {
                    tracing::warn!(schedule_id = %schedule.id, error = %e, "DescribeSchedule failed");
                    None
                }
            }
        } else {
            None
        };
        let last_run = self.repo.fires(schedule.id, 1).await?.into_iter().next();
        Ok(ScheduleView {
            schedule,
            next_run_at,
            suspension,
            last_run,
        })
    }

    /// `POST /v1/schedules` (N1 to N5).
    pub async fn create(
        &self,
        owner: &UserIdentity,
        tenant: &TenantId,
        draft: ScheduleDraft,
    ) -> Result<ScheduleView, ScheduleError> {
        let schedule = Schedule::create(draft, owner, tenant.clone(), Utc::now())
            .map_err(ScheduleError::Refused)?;
        self.refuse_connections_outside(&schedule).await?;
        let held = self.repo.list_for_owner(&schedule.owner.sub).await?;
        if held.len() >= MAX_SCHEDULES_PER_OWNER {
            return Err(ScheduleError::Refused(count_refusal()));
        }
        if let Some(target) = self
            .runs
            .archived_target(&schedule)
            .await
            .map_err(|e| ScheduleError::Repository(e.to_string()))?
        {
            return Err(ScheduleError::Archived(target));
        }
        self.repo.insert(&schedule).await?;
        if let Err(e) = self.engine.create_schedule(&engine_spec(&schedule)).await {
            tracing::error!(schedule_id = %schedule.id, error = %e, "CreateSchedule failed; the row is taken back");
            self.repo.remove(schedule.id).await?;
            return Err(ScheduleError::Unavailable);
        }
        self.view(schedule).await
    }

    /// `GET /v1/schedules`.
    pub async fn list(&self, reader: &ScheduleReader) -> Result<Vec<ScheduleView>, ScheduleError> {
        let schedules = match reader {
            ScheduleReader::Owner { sub } => self.repo.list_for_owner(sub).await?,
            ScheduleReader::Operator { tenant } => self.repo.list_for_tenant(tenant).await?,
        };
        let mut views = Vec::with_capacity(schedules.len());
        for schedule in schedules {
            views.push(self.view(schedule).await?);
        }
        Ok(views)
    }

    /// `GET /v1/schedules/{id}`.
    pub async fn get(
        &self,
        reader: &ScheduleReader,
        id: ScheduleId,
    ) -> Result<ScheduleView, ScheduleError> {
        let schedule = self.readable(reader, id).await?;
        self.view(schedule).await
    }

    /// Write `next` and its Temporal Schedule; on Temporal's refusal put
    /// `previous` back and answer that nothing was saved.
    async fn store_with_engine(
        &self,
        previous: &Schedule,
        next: &Schedule,
        call: impl std::future::Future<Output = anyhow::Result<()>>,
    ) -> Result<(), ScheduleError> {
        self.repo.update(next).await?;
        if let Err(e) = call.await {
            tracing::error!(schedule_id = %next.id, error = %e, "Temporal schedule call failed; the row is put back");
            self.repo.update(previous).await?;
            return Err(ScheduleError::Unavailable);
        }
        Ok(())
    }

    /// `PATCH /v1/schedules/{id}` (N10): the Temporal Schedule updated in
    /// the same request.
    pub async fn update(
        &self,
        owner: &UserIdentity,
        id: ScheduleId,
        patch: SchedulePatch,
    ) -> Result<ScheduleView, ScheduleError> {
        let previous = self.owned(owner, id).await?;
        let mut next = previous.clone();
        next.apply(patch, owner, Utc::now())
            .map_err(ScheduleError::Refused)?;
        self.refuse_connections_outside(&next).await?;
        let spec = engine_spec(&next);
        let engine = self.engine.clone();
        let was_completed = previous.state == ScheduleState::Completed;
        self.store_with_engine(&previous, &next, async move {
            if was_completed {
                // A completed schedule's Temporal Schedule may be gone or
                // spent: make it again.
                engine.delete_schedule(&spec.temporal_schedule_id).await?;
                engine.create_schedule(&spec).await
            } else {
                engine.update_schedule(&spec).await
            }
        })
        .await?;
        self.view(next).await
    }

    /// `POST /v1/schedules/{id}/pause`.
    pub async fn pause(
        &self,
        owner: &UserIdentity,
        id: ScheduleId,
    ) -> Result<ScheduleView, ScheduleError> {
        let previous = self.owned(owner, id).await?;
        if previous.state != ScheduleState::Active {
            return self.view(previous).await;
        }
        let mut next = previous.clone();
        next.state = ScheduleState::Paused;
        next.updated_at = Utc::now();
        let engine = self.engine.clone();
        let temporal_id = next.temporal_schedule_id.clone();
        self.store_with_engine(&previous, &next, async move {
            engine.set_schedule_paused(&temporal_id, true).await
        })
        .await?;
        self.view(next).await
    }

    /// `POST /v1/schedules/{id}/resume`: the owner's projection written
    /// again from their live token.
    pub async fn resume(
        &self,
        owner: &UserIdentity,
        id: ScheduleId,
    ) -> Result<ScheduleView, ScheduleError> {
        let previous = self.owned(owner, id).await?;
        if previous.state != ScheduleState::Paused {
            return self.view(previous).await;
        }
        if let Some(sentence) = self.owner_left(&previous).await {
            return Err(ScheduleError::Refused(sentence));
        }
        let mut next = previous.clone();
        next.owner = crate::domain::schedule::ScheduleOwner::from_identity(owner)
            .map_err(ScheduleError::Refused)?;
        next.state = ScheduleState::Active;
        next.paused_reason = None;
        next.updated_at = Utc::now();
        let engine = self.engine.clone();
        let temporal_id = next.temporal_schedule_id.clone();
        self.store_with_engine(&previous, &next, async move {
            engine.set_schedule_paused(&temporal_id, false).await
        })
        .await?;
        self.view(next).await
    }

    /// `DELETE /v1/schedules/{id}`: the Temporal Schedule deleted, the row's
    /// `deleted_at` set; its runs keep their `schedule_id`.
    pub async fn delete(&self, owner: &UserIdentity, id: ScheduleId) -> Result<(), ScheduleError> {
        let mut schedule = self.owned(owner, id).await?;
        if let Err(e) = self
            .engine
            .delete_schedule(&schedule.temporal_schedule_id)
            .await
        {
            tracing::error!(schedule_id = %schedule.id, error = %e, "DeleteSchedule failed");
            return Err(ScheduleError::Unavailable);
        }
        let now = Utc::now();
        schedule.deleted_at = Some(now);
        schedule.updated_at = now;
        self.repo.update(&schedule).await?;
        Ok(())
    }

    /// `GET /v1/schedules/{id}/runs`: its fires newest first, each with its
    /// run's status.
    pub async fn runs(
        &self,
        reader: &ScheduleReader,
        id: ScheduleId,
        limit: usize,
    ) -> Result<Vec<ScheduleRunView>, ScheduleError> {
        let schedule = self.readable(reader, id).await?;
        let fires = self.repo.fires(id, limit).await?;
        let mut views = Vec::with_capacity(fires.len());
        for fire in fires {
            let status = match fire.execution_id {
                Some(execution) => self
                    .runs
                    .run_status(schedule.target_kind, &schedule.tenant_id, execution)
                    .await
                    .unwrap_or_else(|e| {
                        tracing::warn!(error = %e, "a scheduled run's status could not be read");
                        None
                    }),
                None => None,
            };
            views.push(ScheduleRunView {
                fire,
                kind: schedule.target_kind,
                status,
            });
        }
        Ok(views)
    }

    /// `POST /v1/internal/schedules/{id}/fire` (N6, N7): decided once per
    /// scheduled time, in the tenant the worker names. A time that comes
    /// while the schedule's workspace is suspended is recorded as skipped,
    /// which is no refusal, and is not run later. While that cannot be read
    /// the time is not decided, and the worker asks again.
    pub async fn fire(
        &self,
        tenant: &TenantId,
        id: ScheduleId,
        scheduled_time: DateTime<Utc>,
    ) -> Result<ScheduleFire, ScheduleError> {
        let mut schedule = self
            .repo
            .get(id)
            .await?
            .filter(|s| s.deleted_at.is_none() && &s.tenant_id == tenant)
            .ok_or(ScheduleError::NotFound)?;
        let suspension = self.suspension(&schedule).await?;
        let mut fire = match self
            .repo
            .claim_fire(id, Some(scheduled_time), Utc::now())
            .await?
        {
            FireClaim::Repeated(first) => return Ok(first),
            FireClaim::Claimed(fire) => fire,
        };

        if schedule.state != ScheduleState::Active {
            fire.outcome = FireOutcome::SkippedPaused;
            self.repo.finish_fire(&fire).await?;
            return Ok(fire);
        }

        if let Some(suspension) = suspension {
            self.skip_suspended(&mut fire, &suspension).await?;
            self.complete_once(&mut schedule).await?;
            return Ok(fire);
        }

        if self.last_run_is_running(&schedule).await {
            fire.outcome = FireOutcome::SkippedOverlap;
            self.repo.finish_fire(&fire).await?;
            return Ok(fire);
        }

        let started = self.start_as_owner(&schedule).await;
        match started {
            Ok(execution_id) => {
                self.repo
                    .bind_execution(schedule.target_kind, execution_id, schedule.id)
                    .await?;
                fire.outcome = FireOutcome::Started;
                fire.execution_id = Some(execution_id);
                self.repo.finish_fire(&fire).await?;
            }
            Err(sentence) => {
                fire.outcome = FireOutcome::Refused;
                fire.detail = Some(sentence.clone());
                self.repo.finish_fire(&fire).await?;
                if !schedule.is_once() && self.refused_in_a_row(schedule.id).await? {
                    schedule.state = ScheduleState::Paused;
                    schedule.paused_reason = Some(paused_after_refusals(&sentence));
                    schedule.updated_at = Utc::now();
                    self.repo.update(&schedule).await?;
                    if let Err(e) = self
                        .engine
                        .set_schedule_paused(&schedule.temporal_schedule_id, true)
                        .await
                    {
                        // The row is paused, so a later fire is skipped
                        // whatever Temporal holds; the boot re-creation and
                        // the next resume bring the two back together.
                        tracing::warn!(schedule_id = %schedule.id, error = %e, "PatchSchedule (pause) failed");
                    }
                }
            }
        }
        self.complete_once(&mut schedule).await?;
        Ok(fire)
    }

    /// Record `fire` as skipped because its workspace is suspended.
    async fn skip_suspended(
        &self,
        fire: &mut ScheduleFire,
        suspension: &Suspension,
    ) -> Result<(), ScheduleError> {
        fire.outcome = FireOutcome::SkippedSuspended;
        fire.detail = Some(suspension.sentence().to_string());
        Ok(self.repo.finish_fire(fire).await?)
    }

    /// A one-time schedule is over once its time has come.
    async fn complete_once(&self, schedule: &mut Schedule) -> Result<(), ScheduleError> {
        if schedule.is_once() && schedule.state == ScheduleState::Active {
            schedule.state = ScheduleState::Completed;
            schedule.updated_at = Utc::now();
            self.repo.update(schedule).await?;
        }
        Ok(())
    }

    /// `POST /v1/schedules/{id}/run`: one run of the owner's schedule
    /// started now, on the owner's word, whether the schedule is active or
    /// paused, and whichever workspace the owner is standing in. It is
    /// started exactly as a fire starts it (in the schedule's own workspace,
    /// the owner rebuilt from the schedule's row; its target, input, contexts
    /// or profile and attachments) and recorded among the schedule's fires
    /// with no scheduled time. An owner who is no longer a member of the
    /// schedule's workspace is refused as a fire is. A schedule whose last run is still running is
    /// refused with [`OVERLAP_REFUSAL`], its press recorded as a skipped
    /// overlap; a refused start is recorded as refused and answered with its
    /// sentence. While the schedule's workspace is suspended the press is
    /// refused and recorded as skipped. Nothing else of the schedule changes:
    /// a run asked for now
    /// never pauses the schedule after refusals and never completes a
    /// one-time schedule.
    ///
    /// Asked for by an API key, the run is held to what both the key and the
    /// schedule may do, `key_scopes` being the key's (aa ITEM-417); the
    /// schedule's own record is unchanged.
    pub async fn run_now(
        &self,
        owner: &UserIdentity,
        id: ScheduleId,
        key_scopes: Option<Vec<String>>,
    ) -> Result<ScheduleRunView, ScheduleError> {
        let mut schedule = self.owned(owner, id).await?;
        schedule.key_scopes =
            crate::domain::api_scope::narrower_scopes(schedule.key_scopes, key_scopes);
        let suspension = self.suspension(&schedule).await?;
        let mut fire = match self.repo.claim_fire(id, None, Utc::now()).await? {
            FireClaim::Claimed(fire) | FireClaim::Repeated(fire) => fire,
        };

        if let Some(suspension) = suspension {
            self.skip_suspended(&mut fire, &suspension).await?;
            return Err(ScheduleError::Refused(suspension.sentence().to_string()));
        }

        if self.last_run_is_running(&schedule).await {
            fire.outcome = FireOutcome::SkippedOverlap;
            self.repo.finish_fire(&fire).await?;
            return Err(ScheduleError::Overlap);
        }

        let started = self.start_as_owner(&schedule).await;
        match started {
            Ok(execution_id) => {
                self.repo
                    .bind_execution(schedule.target_kind, execution_id, schedule.id)
                    .await?;
                fire.outcome = FireOutcome::Started;
                fire.execution_id = Some(execution_id);
                self.repo.finish_fire(&fire).await?;
                let status = self
                    .runs
                    .run_status(schedule.target_kind, &schedule.tenant_id, execution_id)
                    .await
                    .unwrap_or_else(|e| {
                        tracing::warn!(error = %e, "a scheduled run's status could not be read");
                        None
                    });
                Ok(ScheduleRunView {
                    fire,
                    kind: schedule.target_kind,
                    status,
                })
            }
            Err(sentence) => {
                fire.outcome = FireOutcome::Refused;
                fire.detail = Some(sentence.clone());
                self.repo.finish_fire(&fire).await?;
                Err(ScheduleError::Refused(sentence))
            }
        }
    }

    /// Whether the run the newest started fire began is still running.
    async fn last_run_is_running(&self, schedule: &Schedule) -> bool {
        let fires = match self.repo.fires(schedule.id, 50).await {
            Ok(fires) => fires,
            Err(_) => return false,
        };
        let Some(execution_id) = fires
            .iter()
            .find(|f| f.outcome == FireOutcome::Started)
            .and_then(|f| f.execution_id)
        else {
            return false;
        };
        match self
            .runs
            .run_status(schedule.target_kind, &schedule.tenant_id, execution_id)
            .await
        {
            Ok(Some(status)) => is_running(&status),
            Ok(None) => false,
            Err(e) => {
                tracing::warn!(schedule_id = %schedule.id, error = %e, "the last run's status could not be read");
                false
            }
        }
    }

    /// The newest fires that decided anything are all refusals, as many as
    /// the bound.
    async fn refused_in_a_row(&self, id: ScheduleId) -> Result<bool, ScheduleError> {
        let fires = self.repo.fires(id, REFUSALS_BEFORE_PAUSE).await?;
        Ok(fires.len() == REFUSALS_BEFORE_PAUSE
            && fires.iter().all(|f| f.outcome == FireOutcome::Refused))
    }

    /// At boot: describe each active or paused schedule's Temporal Schedule
    /// and create any that is missing (N5). Answers how many were made.
    pub async fn recreate_missing(&self) -> Result<usize, ScheduleError> {
        let mut made = 0;
        for schedule in self.repo.list_live().await? {
            match self
                .engine
                .describe_schedule(&schedule.temporal_schedule_id)
                .await
            {
                Ok(Some(_)) => {}
                Ok(None) => match self.engine.create_schedule(&engine_spec(&schedule)).await {
                    Ok(()) => made += 1,
                    Err(e) => {
                        tracing::error!(schedule_id = %schedule.id, error = %e, "re-creating a missing Temporal Schedule failed")
                    }
                },
                Err(e) => {
                    tracing::error!(schedule_id = %schedule.id, error = %e, "DescribeSchedule failed at boot")
                }
            }
        }
        Ok(made)
    }
}

// ── The production run starter ───────────────────────────────────────────────

/// Starts a schedule's run through the services the starting tools use,
/// with the same checks, as the owner (N7, N8).
pub struct ServiceRunStarter {
    execution_service: Arc<dyn ExecutionService>,
    agent_lifecycle: Arc<dyn AgentLifecycleService>,
    workflow_start: Option<Arc<dyn StartWorkflowExecutionUseCase>>,
    workflow_executions: Option<Arc<dyn WorkflowExecutionRepository>>,
}

impl ServiceRunStarter {
    pub fn new(
        execution_service: Arc<dyn ExecutionService>,
        agent_lifecycle: Arc<dyn AgentLifecycleService>,
        workflow_start: Option<Arc<dyn StartWorkflowExecutionUseCase>>,
        workflow_executions: Option<Arc<dyn WorkflowExecutionRepository>>,
    ) -> Self {
        Self {
            execution_service,
            agent_lifecycle,
            workflow_start,
            workflow_executions,
        }
    }

    async fn start_agent(
        &self,
        schedule: &Schedule,
        owner: &UserIdentity,
    ) -> Result<ExecutionId, String> {
        let agent_id = self.resolve_agent(schedule).await?;
        // The run's tenant is the schedule's, written over the input: never
        // `or_insert`, which keeps a tenant the owner typed (ITEM-150).
        let mut input = schedule.start_input();
        crate::application::tool_invocation_service::bind_input_tenant(
            &mut input,
            &schedule.tenant_id,
        );
        if let (true, Some(entries)) = (schedule.input_chooser_unknown, input.as_object_mut()) {
            entries.insert(
                crate::domain::execution::INPUT_CHOOSER_UNKNOWN_KEY.to_string(),
                serde_json::Value::Bool(true),
            );
        }
        self.start_agent_run(schedule, owner, agent_id, input).await
    }

    /// The agent a schedule names, resolved as the starting tool resolves it.
    async fn resolve_agent(
        &self,
        schedule: &Schedule,
    ) -> Result<crate::domain::agent::AgentId, String> {
        let tenant = &schedule.tenant_id;
        let target = &schedule.target;
        let agent_id = if let Ok(uuid) = uuid::Uuid::parse_str(target) {
            if schedule.target_version.is_some() {
                return Err(
                    "version parameter is only supported when identifying agents by name, not UUID"
                        .to_string(),
                );
            }
            crate::domain::agent::AgentId(uuid)
        } else if let Some(version) = &schedule.target_version {
            match self
                .agent_lifecycle
                .lookup_agent_for_tenant_with_version(tenant, target, version)
                .await
            {
                Ok(Some(id)) => id,
                _ => return Err(format!("Agent '{target}' version '{version}' not found")),
            }
        } else {
            match self
                .agent_lifecycle
                .lookup_agent_visible_for_tenant(tenant, target)
                .await
            {
                Ok(Some(id)) => id,
                _ => return Err(format!("Agent '{target}' not found")),
            }
        };
        Ok(agent_id)
    }

    async fn start_agent_run(
        &self,
        schedule: &Schedule,
        owner: &UserIdentity,
        agent_id: crate::domain::agent::AgentId,
        input: serde_json::Value,
    ) -> Result<ExecutionId, String> {
        // The schedule's tenant, verified when it was made, is the run's
        // scope: the start refuses any other tenant in the input (ITEM-174).
        let scope = crate::domain::iam::TenantScope::new(
            schedule.tenant_id.clone(),
            owner.identity_kind.clone(),
        )
        .with_key_scopes(schedule.key_scopes.clone());
        self.execution_service
            .start_execution_in_scope(
                agent_id,
                ExecutionInput {
                    intent: schedule.intent.clone(),
                    input,
                    workspace_volume_id: None,
                    workspace_volume_mount_path: None,
                    workspace_remote_path: None,
                    workflow_execution_id: None,
                    attachments: schedule.attachments.clone(),
                },
                SCHEDULED_RUN_SECURITY_CONTEXT.to_string(),
                Some(owner),
                &scope,
            )
            .await
            .map_err(|e| match e.downcast_ref::<ExecutionError>() {
                Some(refused @ ExecutionError::Refused(_)) => refused.to_string(),
                _ => format!("Failed to start task execution: {e}"),
            })
    }

    async fn start_workflow(
        &self,
        schedule: &Schedule,
        owner: &UserIdentity,
    ) -> Result<ExecutionId, String> {
        let start = self
            .workflow_start
            .as_ref()
            .ok_or_else(|| "Workflow execution service not configured".to_string())?;
        let started = start
            .start_execution_for_tenant(
                &schedule.tenant_id,
                StartWorkflowExecutionRequest {
                    key_scopes: schedule.key_scopes.clone(),
                    workload_initiator: None,
                    seal_attestation: None,
                    workflow_id: schedule.target.clone(),
                    input: schedule.start_input(),
                    blackboard: schedule.input_chooser_unknown.then(|| {
                        serde_json::json!({
                            crate::domain::workflow::INPUT_CHOOSER_UNKNOWN_BLACKBOARD_KEY: true
                        })
                    }),
                    version: schedule.target_version.clone(),
                    tenant_id: Some(schedule.tenant_id.clone()),
                    security_context_name: Some(SCHEDULED_RUN_SECURITY_CONTEXT.to_string()),
                    intent: schedule.intent.clone(),
                },
                Some(owner),
            )
            .await
            .map_err(|e| format!("Failed to start workflow: {e}"))?;
        uuid::Uuid::parse_str(&started.execution_id)
            .map(ExecutionId)
            .map_err(|e| format!("Failed to start workflow: {e}"))
    }
}

#[async_trait]
impl ScheduledRunPort for ServiceRunStarter {
    async fn archived_target(&self, schedule: &Schedule) -> anyhow::Result<Option<ArchivedTarget>> {
        let tenant = &schedule.tenant_id;
        match schedule.target_kind {
            TargetKind::Workflow => match &self.workflow_start {
                Some(start) => {
                    start
                        .archived_target(
                            tenant,
                            &schedule.target,
                            schedule.target_version.as_deref(),
                        )
                        .await
                }
                None => Ok(None),
            },
            TargetKind::Agent => {
                // A target the starting tool cannot resolve is the run's to
                // refuse, as before.
                let Ok(agent_id) = self.resolve_agent(schedule).await else {
                    return Ok(None);
                };
                let Ok(agent) = self
                    .agent_lifecycle
                    .get_agent_visible(tenant, agent_id)
                    .await
                else {
                    return Ok(None);
                };
                if agent.status != crate::domain::agent::AgentStatus::Archived {
                    return Ok(None);
                }
                let active_version = match self
                    .agent_lifecycle
                    .lookup_agent_visible_for_tenant(tenant, &agent.name)
                    .await?
                {
                    Some(id) => Some(
                        self.agent_lifecycle
                            .get_agent_visible(tenant, id)
                            .await?
                            .manifest
                            .metadata
                            .version,
                    ),
                    None => None,
                };
                Ok(Some(ArchivedTarget::agent(&agent, active_version)))
            }
        }
    }

    async fn start(
        &self,
        schedule: &Schedule,
        owner: &UserIdentity,
    ) -> Result<ExecutionId, String> {
        match schedule.target_kind {
            TargetKind::Agent => self.start_agent(schedule, owner).await,
            TargetKind::Workflow => self.start_workflow(schedule, owner).await,
        }
    }

    async fn run_status(
        &self,
        kind: TargetKind,
        tenant: &TenantId,
        execution_id: ExecutionId,
    ) -> anyhow::Result<Option<ExecutionStatus>> {
        match kind {
            TargetKind::Agent => Ok(self
                .execution_service
                .get_execution_for_tenant(tenant, execution_id)
                .await
                .ok()
                .map(|e| e.status)),
            TargetKind::Workflow => match &self.workflow_executions {
                Some(repo) => Ok(repo
                    .find_by_id_for_tenant(tenant, execution_id)
                    .await?
                    .map(|e| e.status)),
                None => Ok(None),
            },
        }
    }
}

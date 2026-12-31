// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # What happens when a team's plan ends (AEGIS ADR-111, Update
//! `a-plan-ends-2026-12-23`, E1 to E3; aegis-architecture ITEM-189)
//!
//! A daily job looks at every team. When nothing pays for one (neither its
//! owner's own subscription, nor its own, nor a plan an operator gave it), it
//! stores the day, and from then on the team and the operators are told when
//! the team closes, and its owner by mail, once at first and once more three
//! days before. Only when that day has come, and nothing pays still, is
//! the team suspended. When something pays again, the day is cleared and a
//! suspended team goes on.
//!
//! The job acts on what Stripe says today, not on a webhook that may have
//! been lost: it asks Stripe about every subscription that the database holds
//! as ended. **On a day when Stripe does not answer it changes nothing**, for
//! any team. Where Stripe says that a plan is paid and the database does not,
//! the team is left as it is and the difference is logged.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{Duration, NaiveDate};
use serde_json::{json, Value};
use tracing::{error, info, warn};

use crate::application::effective_tier_service::EffectiveTierService;
use crate::domain::repository::RepositoryError;
use crate::domain::shared_kernel::TenantId;
use crate::domain::team::{Team, TeamStatus};
use crate::infrastructure::event_bus::EventBus;

/// The days a team stays open after its plan ended.
pub const OPEN_DAYS: i64 = 14;

/// A plan that ends again within this many days of its first end is counted
/// from the first one, so that nobody lives on the days.
pub const SAME_END_DAYS: i64 = 30;

/// The fewest days between the first notice of an end and the suspension.
pub const NOTICE_DAYS: i64 = 3;

/// The end of a team's plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanEnd {
    pub tenant_id: TenantId,
    pub ended_on: NaiveDate,
    /// The day the team is suspended when nothing pays for it by then.
    pub closes_on: NaiveDate,
    /// The day something paid for the team again: the end is over.
    pub paid_again_on: Option<NaiveDate>,
}

impl PlanEnd {
    /// The end of a plan first seen `today`, after the end `before` it.
    fn seen(tenant_id: &TenantId, today: NaiveDate, before: Option<&PlanEnd>) -> Self {
        let ended_on = before
            .map(|end| end.ended_on)
            .filter(|first| (today - *first).num_days() < SAME_END_DAYS)
            .unwrap_or(today);
        Self {
            tenant_id: tenant_id.clone(),
            ended_on,
            closes_on: (ended_on + Duration::days(OPEN_DAYS))
                .max(today + Duration::days(NOTICE_DAYS)),
            paid_again_on: None,
        }
    }

    /// What the owner is told on the day `today` before the team closes.
    fn notice(&self, today: NaiveDate) -> OwnerNotice {
        match (self.closes_on - today).num_days() <= NOTICE_DAYS {
            true => OwnerNotice::ClosesSoon,
            false => OwnerNotice::PlanEnded,
        }
    }

    /// What the team is told.
    pub fn told(&self) -> Value {
        json!({
            "ended_on": self.ended_on.to_string(),
            "closes_on": self.closes_on.to_string(),
        })
    }
}

/// What the database holds about who pays for a team.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Payments {
    /// Whether an active subscription or a given plan pays for the team.
    pub paid: bool,
    /// The Stripe ids of its owner's subscription and of its own, those that
    /// have one.
    pub stripe_subscriptions: Vec<String>,
}

/// The teams, who pays for them, and the ends of their plans.
#[async_trait]
pub trait PlanEndStore: Send + Sync {
    async fn teams(&self) -> Result<Vec<Team>, RepositoryError>;
    async fn save_team(&self, team: &Team) -> Result<(), RepositoryError>;
    async fn payments(&self, team: &Team) -> Result<Payments, RepositoryError>;
    /// The last end of the team's plan, over or not.
    async fn end_of(&self, tenant: &TenantId) -> Result<Option<PlanEnd>, RepositoryError>;
    /// Every end that is not over, the first to close first.
    async fn open_ends(&self) -> Result<Vec<PlanEnd>, RepositoryError>;
    async fn save_end(&self, end: &PlanEnd) -> Result<(), RepositoryError>;
}

/// Stripe did not answer, or not with an answer that can be read.
#[derive(Debug, Clone, thiserror::Error)]
#[error("Stripe did not answer: {0}")]
pub struct StripeSilent(pub String);

/// What Stripe itself says.
#[async_trait]
pub trait StripePlans: Send + Sync {
    /// Whether Stripe answers at all.
    async fn answers(&self) -> Result<(), StripeSilent>;
    /// Whether the subscription is active and pays for a team.
    async fn pays_for_a_team(&self, subscription: &str) -> Result<bool, StripeSilent>;
}

/// What the owner of a team is told of the end of its plan (E2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerNotice {
    /// The plan ended, and the team closes on a day still some days away.
    PlanEnded,
    /// The team closes within [`NOTICE_DAYS`].
    ClosesSoon,
}

/// The owners of teams.
#[async_trait]
pub trait TeamOwners: Send + Sync {
    /// Tell the owner of `team`. The job asks on every day the notice holds,
    /// so that one that failed is tried again; the owner gets it once.
    async fn tell(&self, team: &Team, end: &PlanEnd, notice: OwnerNotice) -> Result<(), String>;
}

/// Why a day's run changed nothing.
#[derive(Debug, thiserror::Error)]
pub enum DayWithoutActs {
    #[error(transparent)]
    Stripe(#[from] StripeSilent),
    #[error("the teams could not be read: {0}")]
    Store(#[from] RepositoryError),
}

/// What a day's run did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DayDone {
    /// Teams told for the first time that their plan ended.
    pub told: usize,
    pub suspended: usize,
    /// Teams something pays for again.
    pub paid_again: usize,
    /// Teams that could not be changed; the next day tries again.
    pub failed: usize,
    /// Owners who could not be told; the next day tries again.
    pub untold: usize,
}

/// Who pays for a team, as the database and Stripe say together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Standing {
    Paid,
    Unpaid,
    /// Stripe says it is paid and the database does not.
    Disputed,
}

pub struct TeamPlanEndJob {
    store: Arc<dyn PlanEndStore>,
    stripe: Arc<dyn StripePlans>,
    owners: Arc<dyn TeamOwners>,
    /// Recomputes the members' tiers after a team's status changed.
    tiers: Option<Arc<dyn EffectiveTierService>>,
    /// Tells every node that a team's status changed.
    bus: Arc<EventBus>,
}

impl TeamPlanEndJob {
    pub fn new(
        store: Arc<dyn PlanEndStore>,
        stripe: Arc<dyn StripePlans>,
        owners: Arc<dyn TeamOwners>,
        tiers: Option<Arc<dyn EffectiveTierService>>,
        bus: Arc<EventBus>,
    ) -> Self {
        Self {
            store,
            stripe,
            owners,
            tiers,
            bus,
        }
    }

    /// The run of the day `today` (UTC). Everything is read, and Stripe asked,
    /// before anything is changed. A second run on the same day changes
    /// nothing more.
    pub async fn run(&self, today: NaiveDate) -> Result<DayDone, DayWithoutActs> {
        self.stripe.answers().await?;
        let mut read = Vec::new();
        for team in self.store.teams().await? {
            let standing = self.standing(&team).await?;
            let end = self.store.end_of(&team.tenant_id).await?;
            read.push((team, standing, end));
        }

        let mut done = DayDone::default();
        for (team, standing, end) in read {
            let tenant = team.tenant_id.clone();
            let changed = match standing {
                Standing::Paid => self.paid(team, end, today, &mut done).await,
                Standing::Unpaid => self.unpaid(team, end, today, &mut done).await,
                Standing::Disputed => Ok(()),
            };
            if let Err(e) = changed {
                error!(error = %e, tenant_id = %tenant, "the end of a team's plan was not handled");
                done.failed += 1;
            }
        }
        Ok(done)
    }

    async fn standing(&self, team: &Team) -> Result<Standing, DayWithoutActs> {
        let payments = self.store.payments(team).await?;
        if payments.paid {
            return Ok(Standing::Paid);
        }
        for subscription in &payments.stripe_subscriptions {
            if self.stripe.pays_for_a_team(subscription).await? {
                error!(
                    tenant_id = %team.tenant_id,
                    "Stripe says that a team's plan is paid and the database does not; \
                     the team is left as it is"
                );
                return Ok(Standing::Disputed);
            }
        }
        Ok(Standing::Unpaid)
    }

    async fn paid(
        &self,
        mut team: Team,
        end: Option<PlanEnd>,
        today: NaiveDate,
        done: &mut DayDone,
    ) -> Result<(), RepositoryError> {
        if team.status == TeamStatus::Suspended {
            team.resume().map_err(RepositoryError::Unknown)?;
            self.save(&mut team).await?;
            info!(
                tenant_id = %team.tenant_id,
                "something pays for a suspended team again; it goes on"
            );
        }
        if let Some(end) = end.filter(|end| end.paid_again_on.is_none()) {
            let paid_again_on = Some(today);
            self.store
                .save_end(&PlanEnd {
                    paid_again_on,
                    ..end
                })
                .await?;
            done.paid_again += 1;
        }
        Ok(())
    }

    async fn unpaid(
        &self,
        mut team: Team,
        end: Option<PlanEnd>,
        today: NaiveDate,
        done: &mut DayDone,
    ) -> Result<(), RepositoryError> {
        if team.status == TeamStatus::Suspended {
            return Ok(());
        }
        let Some(open) = end.as_ref().filter(|end| end.paid_again_on.is_none()) else {
            let seen = PlanEnd::seen(&team.tenant_id, today, end.as_ref());
            self.store.save_end(&seen).await?;
            warn!(
                tenant_id = %team.tenant_id,
                closes_on = %seen.closes_on,
                "nothing pays for a team any more; it is told when it closes"
            );
            done.told += 1;
            self.tell_owner(&team, &seen, today, done).await;
            return Ok(());
        };
        if today < open.closes_on {
            self.tell_owner(&team, open, today, done).await;
            return Ok(());
        }
        team.suspend().map_err(RepositoryError::Unknown)?;
        self.save(&mut team).await?;
        warn!(
            tenant_id = %team.tenant_id,
            ended_on = %open.ended_on,
            "a team nothing pays for was suspended"
        );
        done.suspended += 1;
        Ok(())
    }

    /// An owner who cannot be told is counted, and holds nothing up: the
    /// team's pages say the same.
    async fn tell_owner(&self, team: &Team, end: &PlanEnd, today: NaiveDate, done: &mut DayDone) {
        if let Err(e) = self.owners.tell(team, end, end.notice(today)).await {
            warn!(
                error = %e,
                tenant_id = %team.tenant_id,
                "a team's owner could not be told that its plan ended"
            );
            done.untold += 1;
        }
    }

    async fn save(&self, team: &mut Team) -> Result<(), RepositoryError> {
        self.store.save_team(team).await?;
        for event in team.take_events() {
            self.bus.publish_team_event(event);
        }
        if let Some(tiers) = &self.tiers {
            if let Err(e) = tiers.recompute_for_team(&team.id).await {
                warn!(error = %e, team_id = %team.id, "failed to recompute the members' tiers");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "team_plan_end_tests.rs"]
mod tests;

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The daily job of ADR-111's Update `a-plan-ends-2026-12-23`.

use super::*;

use std::sync::Mutex;

use crate::domain::team::TeamEvent;
use crate::domain::tenancy::TenantTier;
use crate::infrastructure::event_bus::DomainEvent;

/// One team, what the database holds of it, and what Stripe answers.
struct World {
    team: Mutex<Team>,
    payments: Mutex<Payments>,
    end: Mutex<Option<PlanEnd>>,
    /// `None` when Stripe does not answer.
    stripe_says_paid: Mutex<Option<bool>>,
    /// What the owner was told since it was last looked at.
    notices: Mutex<Vec<OwnerNotice>>,
    /// Set, the owner cannot be told.
    owner_away: Mutex<bool>,
    bus: Arc<EventBus>,
}

#[async_trait]
impl TeamOwners for World {
    async fn tell(&self, _: &Team, _: &PlanEnd, notice: OwnerNotice) -> Result<(), String> {
        if *self.owner_away.lock().unwrap() {
            return Err("no connection".into());
        }
        self.notices.lock().unwrap().push(notice);
        Ok(())
    }
}

#[async_trait]
impl PlanEndStore for World {
    async fn teams(&self) -> Result<Vec<Team>, RepositoryError> {
        Ok(vec![self.team.lock().unwrap().clone()])
    }
    async fn save_team(&self, team: &Team) -> Result<(), RepositoryError> {
        // A stored team keeps no event.
        let mut kept = team.clone();
        let _ = kept.take_events();
        *self.team.lock().unwrap() = kept;
        Ok(())
    }
    async fn payments(&self, _: &Team) -> Result<Payments, RepositoryError> {
        Ok(self.payments.lock().unwrap().clone())
    }
    async fn end_of(&self, _: &TenantId) -> Result<Option<PlanEnd>, RepositoryError> {
        Ok(self.end.lock().unwrap().clone())
    }
    async fn open_ends(&self) -> Result<Vec<PlanEnd>, RepositoryError> {
        Ok(self.end.lock().unwrap().iter().cloned().collect())
    }
    async fn save_end(&self, end: &PlanEnd) -> Result<(), RepositoryError> {
        *self.end.lock().unwrap() = Some(end.clone());
        Ok(())
    }
}

#[async_trait]
impl StripePlans for World {
    async fn answers(&self) -> Result<(), StripeSilent> {
        self.pays_for_a_team("").await.map(|_| ())
    }
    async fn pays_for_a_team(&self, _: &str) -> Result<bool, StripeSilent> {
        let says = *self.stripe_says_paid.lock().unwrap();
        says.ok_or_else(|| StripeSilent("timed out".into()))
    }
}

impl World {
    /// A team whose subscription ended.
    fn unpaid() -> Arc<Self> {
        let mut team =
            Team::provision("Acme".into(), "owner-1".into(), TenantTier::Business).unwrap();
        let _ = team.take_events();
        Arc::new(Self {
            team: Mutex::new(team),
            payments: Mutex::new(Payments {
                paid: false,
                stripe_subscriptions: vec!["sub_1".into()],
            }),
            end: Mutex::new(None),
            stripe_says_paid: Mutex::new(Some(false)),
            notices: Mutex::default(),
            owner_away: Mutex::new(false),
            bus: Arc::new(EventBus::new(16)),
        })
    }

    async fn run(self: &Arc<Self>, day: &str) -> Result<DayDone, DayWithoutActs> {
        let today = day.parse().unwrap();
        let (store, stripe, owners) = (self.clone(), self.clone(), self.clone());
        TeamPlanEndJob::new(store, stripe, owners, None, self.bus.clone())
            .run(today)
            .await
    }

    fn notices(&self) -> Vec<OwnerNotice> {
        std::mem::take(&mut *self.notices.lock().unwrap())
    }

    fn pays(&self, paid: bool) {
        self.payments.lock().unwrap().paid = paid;
    }

    fn stripe(&self, says_paid: Option<bool>) {
        *self.stripe_says_paid.lock().unwrap() = says_paid;
    }

    fn status(&self) -> TeamStatus {
        self.team.lock().unwrap().status
    }

    /// The first and the last day of the end that is told.
    fn told(&self) -> Option<(String, String)> {
        let end = self.end.lock().unwrap().clone()?;
        let open = end.paid_again_on.is_none();
        open.then(|| (end.ended_on.to_string(), end.closes_on.to_string()))
    }
}

fn days(ended_on: &str, closes_on: &str) -> Option<(String, String)> {
    Some((ended_on.to_string(), closes_on.to_string()))
}

#[tokio::test]
async fn a_team_nothing_pays_for_is_told_first_and_suspended_on_the_fifteenth_day() {
    let world = World::unpaid();
    assert_eq!(world.run("2027-01-01").await.unwrap().told, 1);
    assert_eq!(world.told(), days("2027-01-01", "2027-01-15"));

    // The same day again, and every day before the last, change nothing.
    for day in ["2027-01-01", "2027-01-02", "2027-01-14"] {
        assert_eq!(world.run(day).await.unwrap(), DayDone::default(), "{day}");
        assert_eq!(world.status(), TeamStatus::Active, "{day}");
    }
    assert_eq!(world.run("2027-01-15").await.unwrap().suspended, 1);
    assert_eq!(world.status(), TeamStatus::Suspended);
    assert_eq!(world.run("2027-01-16").await.unwrap(), DayDone::default());
}

/// E2: that the plan ended, and from three days before the end that the team
/// closes. The web client mails each of the two once.
#[tokio::test]
async fn the_owner_is_told_from_the_first_day_and_from_three_days_before_the_end() {
    use OwnerNotice::{ClosesSoon, PlanEnded};
    let world = World::unpaid();
    for (day, told) in [
        ("2027-01-01", vec![PlanEnded]),
        ("2027-01-02", vec![PlanEnded]),
        ("2027-01-11", vec![PlanEnded]),
        ("2027-01-12", vec![ClosesSoon]),
        ("2027-01-14", vec![ClosesSoon]),
        ("2027-01-15", vec![]),
        ("2027-01-16", vec![]),
    ] {
        world.run(day).await.unwrap();
        assert_eq!(world.notices(), told, "{day}");
    }

    // An end counted from an earlier one can leave three days from its start.
    let world = World::unpaid();
    world.run("2027-01-01").await.unwrap();
    world.pays(true);
    world.run("2027-01-05").await.unwrap();
    world.pays(false);
    world.notices();
    world.run("2027-01-20").await.unwrap();
    assert_eq!(world.notices(), [ClosesSoon]);
}

#[tokio::test]
async fn nobody_is_told_of_a_team_that_is_paid_for_or_may_be() {
    let world = World::unpaid();
    world.run("2027-01-01").await.unwrap();
    assert_eq!(world.notices().len(), 1);
    world.stripe(Some(true));
    world.run("2027-01-02").await.unwrap();
    world.stripe(None);
    assert!(world.run("2027-01-03").await.is_err());
    world.stripe(Some(false));
    world.pays(true);
    world.run("2027-01-04").await.unwrap();
    let more = world.notices();
    assert!(more.is_empty(), "{more:?}");
}

/// A mail that cannot be sent holds nothing up, and is tried the next day.
#[tokio::test]
async fn an_owner_who_could_not_be_told_is_told_the_next_day() {
    let world = World::unpaid();
    *world.owner_away.lock().unwrap() = true;
    let first = world.run("2027-01-01").await.unwrap();
    assert_eq!((first.told, first.untold, first.failed), (1, 1, 0));
    assert_eq!(world.told(), days("2027-01-01", "2027-01-15"));

    *world.owner_away.lock().unwrap() = false;
    assert_eq!(world.run("2027-01-02").await.unwrap(), DayDone::default());
    assert_eq!(world.notices(), [OwnerNotice::PlanEnded]);
}

/// Every node forgets what it remembers of the team at once.
#[tokio::test]
async fn a_suspension_and_a_resumption_are_each_announced_once() {
    let world = World::unpaid();
    let mut events = world.bus.subscribe();
    world.run("2027-01-01").await.unwrap();
    assert!(events.try_recv().is_err(), "a notice changes no status");

    for (day, paid, status) in [
        ("2027-01-15", false, TeamStatus::Suspended),
        ("2027-01-16", true, TeamStatus::Active),
    ] {
        world.pays(paid);
        world.run(day).await.unwrap();
        match events.try_recv() {
            Ok(DomainEvent::Team(TeamEvent::StatusChanged { current, .. })) => {
                assert_eq!(current, status, "{day}")
            }
            other => panic!("{day}: the change was not announced: {other:?}"),
        }
        world.run(day).await.unwrap();
        assert!(events.try_recv().is_err(), "{day}: announced again");
    }
}

#[tokio::test]
async fn on_a_day_stripe_does_not_answer_nothing_changes() {
    let world = World::unpaid();
    world.stripe(None);
    assert!(world.run("2027-01-01").await.is_err());
    assert_eq!(world.told(), None);

    world.stripe(Some(false));
    world.run("2027-01-01").await.unwrap();
    world.stripe(None);
    for day in ["2027-01-15", "2027-01-20"] {
        let silent = world.run(day).await;
        assert!(matches!(silent, Err(DayWithoutActs::Stripe(_))), "{day}");
        assert_eq!(world.status(), TeamStatus::Active, "{day}");
    }
    // Nor for a team that never had a subscription to ask about.
    world.payments.lock().unwrap().stripe_subscriptions.clear();
    assert!(world.run("2027-01-21").await.is_err());
    assert_eq!(world.status(), TeamStatus::Active);
}

#[tokio::test]
async fn a_team_stripe_says_is_paid_is_left_as_it_is() {
    let world = World::unpaid();
    world.run("2027-01-01").await.unwrap();
    world.stripe(Some(true));
    assert_eq!(world.run("2027-01-15").await.unwrap(), DayDone::default());
    assert_eq!(world.status(), TeamStatus::Active);
}

#[tokio::test]
async fn a_team_paid_for_again_goes_on() {
    let world = World::unpaid();
    world.run("2027-01-01").await.unwrap();
    world.pays(true);
    assert_eq!(world.run("2027-01-05").await.unwrap().paid_again, 1);
    assert_eq!(world.told(), None);

    let world = World::unpaid();
    world.run("2027-01-01").await.unwrap();
    world.run("2027-01-15").await.unwrap();
    world.pays(true);
    world.run("2027-03-01").await.unwrap();
    assert_eq!(world.status(), TeamStatus::Active);
    assert_eq!(world.told(), None);
}

/// A plan that ends again soon is counted from its first end, with notice
/// all the same; one that ends much later is a new end.
#[tokio::test]
async fn a_plan_that_ends_again_soon_is_counted_from_its_first_end() {
    for (again, expected) in [
        ("2027-01-06", days("2027-01-01", "2027-01-15")),
        ("2027-01-20", days("2027-01-01", "2027-01-23")),
        ("2027-02-10", days("2027-02-10", "2027-02-24")),
    ] {
        let world = World::unpaid();
        world.run("2027-01-01").await.unwrap();
        world.pays(true);
        world.run("2027-01-05").await.unwrap();
        world.pays(false);
        assert_eq!(world.run(again).await.unwrap().told, 1);
        assert_eq!(world.told(), expected, "ended again on {again}");
        assert_eq!(world.status(), TeamStatus::Active);
    }
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The routes of plans given by hand, driven through the daemon's request
//! authentication (AEGIS ADR-111, Update `plan-by-hand-2026-12-23`).

use super::*;

use std::sync::Mutex;

use aegis_orchestrator_core::application::effective_tier_service::EffectiveTierError;
use aegis_orchestrator_core::domain::billing::{SubscriptionStatus, TenantSubscription};
use aegis_orchestrator_core::domain::team::{TeamEvent, TeamId, TeamSlug, TeamStatus};
use aegis_orchestrator_core::domain::team_plan_grant::{PlanEnd, PlanGiven};
use aegis_orchestrator_core::domain::tenancy::TenantTier;
use aegis_orchestrator_core::infrastructure::event_bus::DomainEvent;
use aegis_orchestrator_core::infrastructure::repositories::BillingRepository;
use async_trait::async_trait;
use chrono::{DateTime, Duration};
use reqwest::Method;

use crate::daemon::handlers::billing::reconcile_teams_of_subscription;
use crate::daemon::handlers::test_support::{
    consumer, identity_provider, operator, send, serve, service_account, tenant_user,
};

/// The given plans in memory; every act is refused while `broken`.
#[derive(Default)]
struct Grants {
    given: Mutex<Vec<GivenPlan>>,
    broken: bool,
}

impl Grants {
    fn close(&self, tenant: &TenantId, reason: &str, by: &PlanOperator) -> Option<GivenPlan> {
        let mut given = self.given.lock().unwrap();
        let open = given
            .iter_mut()
            .find(|plan| &plan.tenant_id == tenant && plan.ended.is_none())?;
        open.ended = Some(PlanEnd {
            at: Utc::now(),
            by: by.clone(),
            reason: reason.to_string(),
        });
        Some(open.clone())
    }

    fn works(&self) -> Result<(), RepositoryError> {
        match self.broken {
            true => Err(RepositoryError::Database("the audit row failed".into())),
            false => Ok(()),
        }
    }
}

#[async_trait]
impl TeamPlanGrantRepository for Grants {
    async fn history(&self, tenant: &TenantId) -> Result<Vec<GivenPlan>, RepositoryError> {
        let given = self.given.lock().unwrap();
        let of_team = given.iter().rev().filter(|plan| &plan.tenant_id == tenant);
        Ok(of_team.cloned().collect())
    }

    async fn holding(&self) -> Result<Vec<GivenPlan>, RepositoryError> {
        let given = self.given.lock().unwrap();
        let open = given.iter().filter(|plan| plan.ended.is_none());
        Ok(open.cloned().collect())
    }

    async fn give(
        &self,
        tenant: &TenantId,
        plan: &PlanToGive,
        operator: &PlanOperator,
    ) -> Result<PlanGiven, RepositoryError> {
        self.works()?;
        let replaced = self.close(tenant, "replaced", operator);
        let plan = GivenPlan {
            id: uuid::Uuid::new_v4(),
            tenant_id: tenant.clone(),
            tier: plan.tier,
            until: plan.until,
            reason: plan.reason.clone(),
            given_by: operator.clone(),
            given_at: Utc::now(),
            ended: None,
        };
        self.given.lock().unwrap().push(plan.clone());
        Ok(PlanGiven { plan, replaced })
    }

    async fn end(
        &self,
        tenant: &TenantId,
        reason: &str,
        operator: &PlanOperator,
    ) -> Result<Option<GivenPlan>, RepositoryError> {
        self.works()?;
        Ok(self.close(tenant, reason, operator))
    }
}

/// One team, kept as it is saved.
struct OneTeam(Mutex<Team>);

#[async_trait]
impl TeamRepository for OneTeam {
    async fn save(&self, team: &Team) -> Result<(), RepositoryError> {
        *self.0.lock().unwrap() = team.clone();
        Ok(())
    }
    async fn find_by_id(&self, id: &TeamId) -> Result<Option<Team>, RepositoryError> {
        Ok(Some(self.0.lock().unwrap().clone()).filter(|team| &team.id == id))
    }
    async fn find_by_slug(&self, _: &TeamSlug) -> Result<Option<Team>, RepositoryError> {
        Ok(None)
    }
    async fn find_by_owner(&self, _: &str) -> Result<Vec<Team>, RepositoryError> {
        Ok(Vec::new())
    }
    async fn find_by_tenant_id(&self, tenant: &TenantId) -> Result<Option<Team>, RepositoryError> {
        Ok(Some(self.0.lock().unwrap().clone()).filter(|team| &team.tenant_id == tenant))
    }
    async fn delete(&self, _: &TeamId) -> Result<(), RepositoryError> {
        Ok(())
    }
}

/// Counts the recomputes of the team's members.
#[derive(Default)]
struct Recomputes(Mutex<usize>);

#[async_trait]
impl EffectiveTierService for Recomputes {
    async fn recompute_for_user(&self, _: &str) -> Result<TenantTier, EffectiveTierError> {
        Ok(TenantTier::Free)
    }
    async fn recompute_for_team(&self, _: &TeamId) -> Result<(), EffectiveTierError> {
        *self.0.lock().unwrap() += 1;
        Ok(())
    }
    async fn own_tier(&self, _: &str) -> Result<TenantTier, EffectiveTierError> {
        Ok(TenantTier::Free)
    }
    async fn compute_effective_tier(&self, _: &str) -> Result<TenantTier, EffectiveTierError> {
        Ok(TenantTier::Free)
    }
}

struct Served {
    base: String,
    team: Arc<OneTeam>,
    grants: Arc<Grants>,
    recomputes: Arc<Recomputes>,
    bus: Arc<EventBus>,
}

impl Served {
    async fn new(status: TeamStatus, broken: bool) -> Self {
        let mut team =
            Team::provision("Acme".into(), "owner-1".into(), TenantTier::Business).unwrap();
        // As a stored team is read: with no event of its own.
        let _ = team.take_events();
        team.status = status;
        let team = Arc::new(OneTeam(Mutex::new(team)));
        let grants = Arc::new(Grants {
            broken,
            ..Default::default()
        });
        let recomputes = Arc::new(Recomputes::default());
        let bus = Arc::new(EventBus::new(16));
        let router = team_plans_router(TeamPlansState {
            grants: Some(grants.clone()),
            teams: Some(team.clone()),
            tiers: Some(recomputes.clone()),
            event_bus: bus.clone(),
        });
        let iam = identity_provider(&[
            ("admin", operator(AegisRole::Admin), ""),
            ("operator", operator(AegisRole::Operator), ""),
            ("readonly", operator(AegisRole::Readonly), ""),
            ("consumer", consumer("consumer-sub"), ""),
            ("tenant-user", tenant_user("tenant-user-sub", "acme"), ""),
            ("service-account", service_account(), ""),
        ]);
        Self {
            base: serve(router, Some(iam), None).await,
            team,
            grants,
            recomputes,
            bus,
        }
    }

    fn path(&self) -> String {
        let tenant = self.team.0.lock().unwrap().tenant_id.clone();
        format!("/v1/admin/tenants/{}/plan", tenant.as_str())
    }

    async fn ask(&self, method: Method, body: Option<Value>, who: &str) -> (u16, Value) {
        send(&self.base, &method, &self.path(), &body, Some(who)).await
    }

    fn status(&self) -> TeamStatus {
        self.team.0.lock().unwrap().status
    }

    fn acts(&self) -> usize {
        self.grants.given.lock().unwrap().len()
    }
}

fn in_days(days: i64) -> String {
    (Utc::now().date_naive() + Duration::days(days)).to_string()
}

fn enterprise(days: i64) -> Option<Value> {
    Some(json!({"tier": "enterprise", "until": in_days(days), "reason": "contract 7"}))
}

#[tokio::test]
async fn an_operator_gives_replaces_and_ends_a_teams_plan() {
    let served = Served::new(TeamStatus::Active, false).await;

    let (status, given) = served.ask(Method::PUT, enterprise(20), "operator").await;
    assert_eq!(status, 200, "{given}");
    assert_eq!(given["plan"]["tier"], "enterprise");
    assert_eq!(given["plan"]["until"], in_days(20));
    assert_eq!(given["plan"]["ends_soon"], true);
    assert_eq!(given["plan"]["given_by"], operator(AegisRole::Operator).sub);
    assert_eq!(given["replaced"], Value::Null);

    let (status, given) = served.ask(Method::PUT, enterprise(200), "admin").await;
    assert_eq!(status, 200, "{given}");
    assert_eq!(given["replaced"]["until"], in_days(20));

    let (status, read) = served.ask(Method::GET, None, "readonly").await;
    assert_eq!(status, 200, "{read}");
    assert_eq!(read["plan"]["until"], in_days(200));
    assert_eq!(read["plan"]["ends_soon"], false);
    assert_eq!(read["history"].as_array().unwrap().len(), 2);

    let list = "/v1/admin/team-plans";
    let (status, all) = send(&served.base, &Method::GET, list, &None, Some("readonly")).await;
    assert_eq!(status, 200, "{all}");
    assert_eq!(all["plans"].as_array().unwrap().len(), 1);

    let because = json!({"reason": "the contract ended"});
    let (status, ended) = served
        .ask(Method::DELETE, Some(because.clone()), "operator")
        .await;
    assert_eq!(status, 200, "{ended}");
    assert_eq!(ended["ended"]["end_reason"], "the contract ended");
    let (status, _) = served.ask(Method::DELETE, Some(because), "operator").await;
    assert_eq!(status, 404);
    assert_eq!(*served.recomputes.0.lock().unwrap(), 3);
}

#[tokio::test]
async fn readonly_only_reads_and_no_one_else_reaches_a_teams_plan() {
    let served = Served::new(TeamStatus::Active, false).await;
    let because = Some(json!({"reason": "r"}));
    let everyone_else = ["consumer", "tenant-user", "service-account"];

    for who in ["readonly"].iter().chain(&everyone_else) {
        let (status, _) = served.ask(Method::PUT, enterprise(20), who).await;
        assert_eq!(status, 403, "PUT as {who}");
        let (status, _) = served.ask(Method::DELETE, because.clone(), who).await;
        assert_eq!(status, 403, "DELETE as {who}");
    }
    let list = "/v1/admin/team-plans";
    for who in everyone_else {
        let (status, _) = served.ask(Method::GET, None, who).await;
        assert_eq!(status, 403, "GET as {who}");
        let (status, _) = send(&served.base, &Method::GET, list, &None, Some(who)).await;
        assert_eq!(status, 403, "the list as {who}");
    }
    for path in [served.path().as_str(), list] {
        let (status, _) = send(&served.base, &Method::GET, path, &None, None).await;
        assert_eq!(status, 401, "{path} with no sign-in");
    }
    assert_eq!(served.acts(), 0);
}

#[tokio::test]
async fn a_plan_outside_the_rule_is_refused() {
    let served = Served::new(TeamStatus::Active, false).await;
    for (tier, until, reason) in [
        ("pro", in_days(20), "r"),
        ("business", in_days(-1), "r"),
        ("business", in_days(367), "r"),
        ("business", "soon".to_string(), "r"),
        ("business", in_days(20), " "),
    ] {
        let body = json!({"tier": tier, "until": until, "reason": reason});
        let (status, answer) = served.ask(Method::PUT, Some(body), "admin").await;
        assert_eq!(status, 400, "{tier} until {until}: {answer}");
    }
    for (tenant, expected) in [
        ("u-0123456789abcdef0123456789abcdef", 400),
        ("aegis-system", 400),
        ("t-0123456789abcdef0123456789abcdef", 404),
    ] {
        let path = format!("/v1/admin/tenants/{tenant}/plan");
        let body = enterprise(20);
        let (status, answer) = send(&served.base, &Method::PUT, &path, &body, Some("admin")).await;
        assert_eq!(status, expected, "{tenant}: {answer}");
    }
    assert_eq!(served.acts(), 0);
}

/// Every node is told, so that none goes on refusing the team.
#[tokio::test]
async fn a_suspended_team_given_a_plan_goes_on() {
    let served = Served::new(TeamStatus::Suspended, false).await;
    let mut events = served.bus.subscribe();
    let (status, given) = served.ask(Method::PUT, enterprise(20), "admin").await;
    assert_eq!(status, 200, "{given}");
    assert_eq!(given["team_status"], "active");
    assert_eq!(served.status(), TeamStatus::Active);
    let told = events.try_recv();
    assert!(
        matches!(
            told,
            Ok(DomainEvent::Team(TeamEvent::StatusChanged {
                current: TeamStatus::Active,
                ..
            }))
        ),
        "the resumption was not announced: {told:?}"
    );
}

#[tokio::test]
async fn an_act_that_is_not_stored_changes_nothing() {
    let served = Served::new(TeamStatus::Suspended, true).await;
    let (status, _) = served.ask(Method::PUT, enterprise(20), "admin").await;
    assert_eq!(status, 500);
    assert_eq!(served.status(), TeamStatus::Suspended);
    assert_eq!(*served.recomputes.0.lock().unwrap(), 0);
}

/// A billing store that answers the given plan alone, or cannot read it.
struct Given(Option<GivenPlan>, bool);

#[async_trait]
impl BillingRepository for Given {
    async fn given_plan(&self, _: &TenantId) -> Result<Option<GivenPlan>, RepositoryError> {
        match self.1 {
            true => Ok(self.0.clone()),
            false => Err(RepositoryError::Database("no connection".into())),
        }
    }
    async fn upsert_subscription(&self, _: &TenantSubscription) -> Result<(), RepositoryError> {
        unreachable!()
    }
    async fn get_subscription(
        &self,
        _: &TenantId,
    ) -> Result<Option<TenantSubscription>, RepositoryError> {
        Ok(None)
    }
    async fn get_subscription_by_customer(
        &self,
        _: &str,
    ) -> Result<Option<TenantSubscription>, RepositoryError> {
        unreachable!()
    }
    async fn get_subscription_by_stripe_sub_id(
        &self,
        _: &str,
    ) -> Result<Option<TenantSubscription>, RepositoryError> {
        unreachable!()
    }
    async fn get_subscription_by_user_sub(
        &self,
        _: &str,
    ) -> Result<Option<TenantSubscription>, RepositoryError> {
        unreachable!()
    }
    async fn update_tenant_id_for_user_sub(
        &self,
        _: &str,
        _: &TenantId,
    ) -> Result<(), RepositoryError> {
        unreachable!()
    }
    async fn clear_stripe_subscription_id(&self, _: &TenantId) -> Result<(), RepositoryError> {
        unreachable!()
    }
    async fn update_tier(
        &self,
        _: &TenantId,
        _: &TenantTier,
        _: &SubscriptionStatus,
        _: Option<DateTime<Utc>>,
    ) -> Result<(), RepositoryError> {
        unreachable!()
    }
    async fn update_seat_count_by_customer(&self, _: &str, _: u32) -> Result<(), RepositoryError> {
        unreachable!()
    }
}

/// A billing event of a team with a given plan: the team is open, whatever
/// was paid (G5). Without one a suspended team stays suspended, and a plan
/// that cannot be read decides nothing.
#[tokio::test]
async fn a_given_plan_keeps_a_team_open_at_a_billing_event() {
    let served = Served::new(TeamStatus::Active, false).await;
    served.ask(Method::PUT, enterprise(20), "admin").await;
    let held = served.grants.given.lock().unwrap()[0].clone();
    let tenant = held.tenant_id.clone();
    for (store, read, expected) in [
        (Given(None, true), true, TeamStatus::Suspended),
        (Given(None, false), false, TeamStatus::Suspended),
        (Given(Some(held), true), true, TeamStatus::Active),
    ] {
        served.team.0.lock().unwrap().status = TeamStatus::Suspended;
        let (team, tiers) = (served.team.as_ref(), served.recomputes.as_ref());
        let done = reconcile_teams_of_subscription(team, &store, tiers, &tenant, None).await;
        assert_eq!(done.is_ok(), read);
        assert_eq!(served.status(), expected);
    }
}

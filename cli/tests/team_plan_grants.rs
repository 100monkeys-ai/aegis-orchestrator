// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A plan an operator gives a team by hand, against a real PostgreSQL
//! (AEGIS ADR-111, Update `plan-by-hand-2026-12-23`; DEC-111 clause 9;
//! aegis-architecture ITEM-335):
//!
//! - the team and its members are held to it through its day and not after;
//! - a payment and a cancellation leave it as it is, and giving or ending it
//!   leaves `tenant_subscriptions` as it is;
//! - giving, replacing and ending each write one `admin_audit_log` row, and
//!   an act whose row cannot be written does not happen;
//! - a given plan that cannot be read is an error, never Free.
//!
//! CI sets `AEGIS_TEST_POSTGRES_URL`; elsewhere the tests say they were
//! skipped and pass.

use std::sync::Arc;

use aegis_orchestrator_core::application::person_tier::{PersonTiers, RepositoryPersonTiers};
use aegis_orchestrator_core::application::tenant_quota::quota_tier;
use aegis_orchestrator_core::domain::billing::{SubscriptionStatus, TenantSubscription};
use aegis_orchestrator_core::domain::iam::ZaruTier;
use aegis_orchestrator_core::domain::team_plan_grant::{
    PlanOperator, PlanToGive, TeamPlanGrantRepository,
};
use aegis_orchestrator_core::domain::tenancy::TenantTier;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::repositories::{
    BillingRepository, PgMembershipRepository, PgTeamRepository, PostgresBillingRepository,
    PostgresTeamPlanGrantRepository,
};
use chrono::{Duration, Utc};
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use uuid::Uuid;

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

const TEAM: &str = "t-5b1f0a52-8f5e-4c1d-9a37-2f3d6f1c0e11";
const OWNER: &str = "11111111-2222-3333-4444-555555555555";
const MEMBER: &str = "66666666-7777-8888-9999-000000000000";

fn postgres_url() -> Option<String> {
    match std::env::var("AEGIS_TEST_POSTGRES_URL") {
        Ok(url) if !url.is_empty() => Some(url),
        _ if std::env::var_os("CI").is_some() => {
            panic!("AEGIS_TEST_POSTGRES_URL is not set; in CI these tests must reach PostgreSQL")
        }
        _ => {
            eprintln!("skipped: AEGIS_TEST_POSTGRES_URL is not set");
            None
        }
    }
}

struct TestDb {
    server: PgPool,
    name: String,
    pool: PgPool,
    team: Uuid,
}

impl TestDb {
    /// A migrated database with one Business team, its owner and a member,
    /// and no subscription of anyone.
    async fn create() -> Option<Self> {
        let url = postgres_url()?;
        let server = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("connect to the test PostgreSQL");
        let name = format!("aegis_team_plan_grants_{}", Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&server)
            .await
            .expect("create the test database");
        let options: PgConnectOptions = url.parse::<PgConnectOptions>().unwrap().database(&name);
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await
            .expect("connect to the test database");
        MIGRATOR.run(&pool).await.expect("apply every migration");
        let db = Self {
            server,
            name,
            pool,
            team: Uuid::new_v4(),
        };
        let owner = TenantId::for_consumer_user(OWNER).unwrap();
        for tenant in [TEAM, owner.as_str()] {
            db.run(&format!(
                "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
                 VALUES ('{tenant}', 'Test', 'zaru-consumer', 'tenant-zaru-consumer')"
            ))
            .await;
        }
        let id = db.team;
        db.run(&format!(
            "INSERT INTO teams (id, slug, display_name, owner_user_id, tier, tenant_id) \
             VALUES ('{id}', '{TEAM}', 'Team', '{OWNER}', 'business', '{TEAM}')"
        ))
        .await;
        db.run(&format!(
            "INSERT INTO team_memberships (team_id, user_id, role, status, joined_at) \
             VALUES ('{id}', '{MEMBER}', 'member', 'active', now())"
        ))
        .await;
        Some(db)
    }

    async fn run(&self, sql: &str) {
        sqlx::query(sql).execute(&self.pool).await.expect(sql);
    }

    async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sql)
            .fetch_one(&self.pool)
            .await
            .expect(sql)
    }

    fn grants(&self) -> PostgresTeamPlanGrantRepository {
        PostgresTeamPlanGrantRepository::new(self.pool.clone())
    }

    fn billing(&self) -> Arc<PostgresBillingRepository> {
        Arc::new(PostgresBillingRepository::new(self.pool.clone()))
    }

    fn people(&self) -> RepositoryPersonTiers {
        RepositoryPersonTiers::new(
            Arc::new(PgTeamRepository::new(self.pool.clone())),
            Arc::new(PgMembershipRepository::new(self.pool.clone())),
            self.billing(),
        )
    }

    /// The tier the team is held to now, or why it cannot be read.
    async fn team_tier(&self) -> Result<TenantTier, String> {
        quota_tier(&self.people(), self.billing().as_ref(), &team())
            .await
            .map_err(|e| e.to_string())
    }

    async fn remove(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP DATABASE {} WITH (FORCE)", self.name))
            .execute(&self.server)
            .await
            .expect("drop the test database");
    }
}

fn team() -> TenantId {
    TenantId::new(TEAM).unwrap()
}

fn an_operator() -> PlanOperator {
    PlanOperator {
        sub: "op-1".into(),
        name: Some("An Operator".into()),
    }
}

fn plan(tier: &str, days: i64) -> PlanToGive {
    let today = Utc::now().date_naive();
    let until = (today + Duration::days(days)).to_string();
    PlanToGive::parse(tier, &until, "contract 7", today).unwrap()
}

fn subscription(tenant: TenantId, tier: TenantTier) -> TenantSubscription {
    TenantSubscription {
        stripe_customer_id: format!("cus_{}", tenant.as_str()),
        stripe_subscription_id: Some(format!("sub_{}", tenant.as_str())),
        tenant_id: tenant,
        tier,
        status: SubscriptionStatus::Active,
        current_period_end: None,
        cancel_at_period_end: false,
        created_at: Utc::now(),
        updated_at: Utc::now(),
        seat_count: 5,
        user_sub: None,
    }
}

#[tokio::test]
async fn a_team_and_its_members_are_held_to_a_given_plan_through_its_day() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    assert_eq!(db.team_tier().await, Ok(TenantTier::Free));

    let grants = db.grants();
    let given = grants
        .give(&team(), &plan("enterprise", 0), &an_operator())
        .await
        .unwrap();
    assert!(given.replaced.is_none());
    assert_eq!(db.team_tier().await, Ok(TenantTier::Enterprise));
    let member = db.people().tier_of(MEMBER).await.unwrap();
    assert_eq!(member, ZaruTier::Enterprise);
    // What its members share is held to it too.
    let shared = db.people().tier_of_team(db.team).await.unwrap();
    assert_eq!(shared, Some(ZaruTier::Enterprise));

    // The day after its last day, with no job to run.
    db.run("UPDATE team_plan_grants SET until_date = until_date - 1")
        .await;
    assert_eq!(db.team_tier().await, Ok(TenantTier::Free));
    let member = db.people().tier_of(MEMBER).await.unwrap();
    assert_eq!(member, ZaruTier::Business, "the team's own tier");
    let shared = db.people().tier_of_team(db.team).await.unwrap();
    assert_eq!(shared, Some(ZaruTier::Business));
    assert!(grants.holding().await.unwrap().is_empty());
    assert_eq!(grants.history(&team()).await.unwrap().len(), 1);

    db.remove().await;
}

#[tokio::test]
async fn a_payment_and_a_cancellation_leave_the_given_plan_as_it_is() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let (grants, billing) = (db.grants(), db.billing());
    let given = grants
        .give(&team(), &plan("business", 60), &an_operator())
        .await
        .unwrap()
        .plan;
    let subscriptions = "SELECT COUNT(*) FROM tenant_subscriptions";
    assert_eq!(db.count(subscriptions).await, 0, "giving writes no payment");

    // Someone pays for more: the team is held to the highest.
    billing
        .upsert_subscription(&subscription(team(), TenantTier::Enterprise))
        .await
        .unwrap();
    assert_eq!(db.team_tier().await, Ok(TenantTier::Enterprise));
    billing
        .update_tier(
            &team(),
            &TenantTier::Free,
            &SubscriptionStatus::Canceled,
            None,
        )
        .await
        .unwrap();
    assert_eq!(db.team_tier().await, Ok(TenantTier::Business));
    assert_eq!(grants.history(&team()).await.unwrap(), [given]);

    // The owner's own subscription counts beside it, and is what is left.
    let owner = TenantId::for_consumer_user(OWNER).unwrap();
    billing
        .upsert_subscription(&subscription(owner.clone(), TenantTier::Enterprise))
        .await
        .unwrap();
    assert_eq!(db.team_tier().await, Ok(TenantTier::Enterprise));
    let ended = grants
        .end(&team(), "the contract ended", &an_operator())
        .await
        .unwrap()
        .expect("the plan it held");
    assert_eq!(ended.ended.unwrap().reason, "the contract ended");
    assert_eq!(db.team_tier().await, Ok(TenantTier::Enterprise));
    let paid = billing.get_subscription(&owner).await.unwrap().unwrap();
    assert_eq!(paid.status, SubscriptionStatus::Active);

    db.remove().await;
}

#[tokio::test]
async fn every_act_writes_one_audit_row_and_none_happens_without_it() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let (grants, operator) = (db.grants(), an_operator());
    let first = grants
        .give(&team(), &plan("business", 60), &operator)
        .await
        .unwrap();
    let second = grants
        .give(&team(), &plan("enterprise", 90), &operator)
        .await
        .unwrap();
    assert_eq!(second.replaced, Some(first.plan));
    grants
        .end(&team(), "the contract ended", &operator)
        .await
        .unwrap();
    assert!(grants
        .end(&team(), "again", &operator)
        .await
        .unwrap()
        .is_none());

    let rows: Vec<(String, String, Option<serde_json::Value>, serde_json::Value)> =
        sqlx::query_as(
            "SELECT action, actor_id, before_state, after_state FROM admin_audit_log \
             WHERE target_resource = $1 ORDER BY created_at",
        )
        .bind(format!("team-plan:{TEAM}"))
        .fetch_all(&db.pool)
        .await
        .unwrap();
    let actions: Vec<&str> = rows.iter().map(|row| row.0.as_str()).collect();
    assert_eq!(
        actions,
        ["team_plan.given", "team_plan.replaced", "team_plan.ended"]
    );
    assert!(rows.iter().all(|row| row.1 == "op-1"));
    assert!(rows[0].2.is_none());
    assert_eq!(rows[1].2.as_ref().unwrap()["tier"], "business");
    assert_eq!(rows[1].3["reason"], "contract 7");
    assert_eq!(rows[2].3["end_reason"], "the contract ended");

    // The row cannot be written, so the act does not happen.
    grants
        .give(&team(), &plan("business", 60), &operator)
        .await
        .unwrap();
    let before = grants.history(&team()).await.unwrap();
    db.run("ALTER TABLE admin_audit_log RENAME TO admin_audit_log_away")
        .await;
    assert!(grants
        .give(&team(), &plan("enterprise", 90), &operator)
        .await
        .is_err());
    assert!(grants.end(&team(), "r", &operator).await.is_err());
    assert_eq!(grants.history(&team()).await.unwrap(), before);
    assert_eq!(db.team_tier().await, Ok(TenantTier::Business));

    db.remove().await;
}

#[tokio::test]
async fn a_given_plan_that_cannot_be_read_is_an_error() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    db.run("ALTER TABLE team_plan_grants RENAME TO team_plan_grants_away")
        .await;
    assert!(db.team_tier().await.is_err());
    assert!(db.people().tier_of(MEMBER).await.is_err());
    assert!(db.people().tier_of_team(db.team).await.is_err());

    db.remove().await;
}

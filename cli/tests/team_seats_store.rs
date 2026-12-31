// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A team's joins and removals against a real PostgreSQL (ADR-111, DEC-111
//! clause 4): the member, the seat count and the bill owed at Stripe are
//! stored together or not at all, and the bill is sent afterwards, until
//! Stripe answers.
//!
//! CI sets `AEGIS_TEST_POSTGRES_URL`; elsewhere the tests say they were
//! skipped and pass.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use aegis_orchestrator_core::application::billing_service::{BillingService, BillingServiceError};
use aegis_orchestrator_core::application::team_bill_outbox::{TeamBillDrain, TeamBillQueue};
use aegis_orchestrator_core::application::team_service::{
    AcceptInvitationCommand, InviteMemberCommand, ProvisionTeamCommand, StandardTeamService,
    TeamService, TeamServiceError,
};
use aegis_orchestrator_core::application::vault_delete_outbox::{CLAIM_LEASE, FIRST_BACKOFF};
use aegis_orchestrator_core::domain::secrets::SensitiveBytes;
use aegis_orchestrator_core::domain::team::{Team, TeamId};
use aegis_orchestrator_core::domain::tenancy::TenantTier;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::postgres_team::{
    PgMembershipRepository, PgTeamInvitationRepository, PgTeamRepository,
};
use aegis_orchestrator_core::infrastructure::repositories::postgres_team_bill_queue::PgTeamBillQueue;
use aegis_orchestrator_core::infrastructure::repositories::postgres_tenant::PostgresTenantRepository;
use async_trait::async_trait;
use chrono::Utc;
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use uuid::Uuid;

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");
const OWNER: &str = "owner-sub";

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
}

impl TestDb {
    async fn create() -> Option<Self> {
        let url = postgres_url()?;
        let server = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("connect to the test PostgreSQL");
        let name = format!("aegis_team_seats_{}", Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&server)
            .await
            .expect("create the test database");
        let options: PgConnectOptions = url.parse::<PgConnectOptions>().unwrap().database(&name);
        let pool = PgPoolOptions::new()
            .max_connections(6)
            .connect_with(options)
            .await
            .expect("connect to the test database");
        MIGRATOR.run(&pool).await.expect("apply every migration");
        Some(Self { server, name, pool })
    }

    async fn remove(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP DATABASE {} WITH (FORCE)", self.name))
            .execute(&self.server)
            .await
            .expect("drop the test database");
    }

    async fn run(&self, sql: &str) {
        sqlx::query(sql).execute(&self.pool).await.expect(sql);
    }

    async fn is_member(&self, user: &str) -> bool {
        sqlx::query("SELECT 1 FROM team_memberships WHERE user_id = $1 AND status = 'active'")
            .bind(user)
            .fetch_optional(&self.pool)
            .await
            .expect("read the membership")
            .is_some()
    }

    async fn seat_count(&self) -> i32 {
        sqlx::query_scalar("SELECT seat_count FROM tenant_subscriptions")
            .fetch_one(&self.pool)
            .await
            .expect("read the seat count")
    }

    async fn owed(&self) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM pending_team_bills")
            .fetch_one(&self.pool)
            .await
            .expect("count the bills owed")
    }

    async fn invitation(&self, user: &str) -> String {
        sqlx::query_scalar("SELECT status FROM team_invitations WHERE invitee_email = $1")
            .bind(format!("{user}@example.com"))
            .fetch_one(&self.pool)
            .await
            .expect("read the invitation")
    }
}

/// Stripe as the drain sees it: it can be down, and keeps what it was told.
#[derive(Default)]
struct Stripe {
    down: AtomicBool,
    told: Mutex<Vec<u32>>,
}

#[async_trait]
impl BillingService for Stripe {
    async fn bill_seats(
        &self,
        _tenant_id: &TenantId,
        members: u32,
        _owed: Uuid,
    ) -> Result<(), BillingServiceError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(BillingServiceError::Stripe("503".to_string()));
        }
        self.told.lock().unwrap().push(members);
        Ok(())
    }
    async fn provision_team_customer(
        &self,
        _team_id: TeamId,
        _owner_email: String,
        _tenant_id: &TenantId,
        _tier: TenantTier,
    ) -> Result<String, BillingServiceError> {
        Ok("cus_team".to_string())
    }
    async fn cancel_team_subscription(
        &self,
        _tenant_id: &TenantId,
    ) -> Result<(), BillingServiceError> {
        Ok(())
    }
}

fn service(pool: &PgPool) -> StandardTeamService {
    StandardTeamService::new(
        Arc::new(PgTeamRepository::new(pool.clone())),
        Arc::new(PgMembershipRepository::new(pool.clone())),
        Arc::new(PgTeamInvitationRepository::new(pool.clone())),
        Arc::new(PostgresTenantRepository::new(pool.clone())),
        Arc::new(Stripe::default()),
        Arc::new(EventBus::with_default_capacity()),
        Some(SensitiveBytes::new(b"test-key-not-a-secret".to_vec())),
        None,
        None,
    )
}

fn drain(pool: &PgPool, stripe: &Arc<Stripe>) -> TeamBillDrain {
    TeamBillDrain::new(
        Arc::new(PgTeamBillQueue::new(pool.clone())),
        Arc::new(PgTeamRepository::new(pool.clone())),
        Arc::new(PgMembershipRepository::new(pool.clone())),
        stripe.clone(),
        "node-a",
    )
}

/// A team of its owner, with the subscription `stripe_id` names.
async fn team(db: &TestDb, svc: &StandardTeamService, stripe_id: Option<&str>) -> Team {
    let team = svc
        .provision_team(ProvisionTeamCommand {
            display_name: "Acme".to_string(),
            owner_user_id: OWNER.to_string(),
            owner_email: "owner@example.com".to_string(),
            tier: TenantTier::Business,
        })
        .await
        .expect("provision the team");
    sqlx::query(
        "INSERT INTO tenant_subscriptions \
         (tenant_id, stripe_customer_id, stripe_subscription_id, tier, status) \
         VALUES ($1, 'cus_team', $2, 'business', $3)",
    )
    .bind(team.tenant_id.as_str())
    .bind(stripe_id)
    .bind(if stripe_id.is_some() { "active" } else { "none" })
    .execute(&db.pool)
    .await
    .expect("insert the team's subscription");
    team
}

async fn join(svc: &StandardTeamService, team: &Team, user: &str) -> Result<(), TeamServiceError> {
    let email = format!("{user}@example.com");
    let issued = svc
        .invite_member(InviteMemberCommand {
            team_id: team.id,
            invitee_email: email.clone(),
            invited_by_user_id: OWNER.to_string(),
        })
        .await
        .expect("invite");
    svc.accept_invitation(AcceptInvitationCommand {
        token: issued.raw_token,
        authenticated_email: email,
        authenticated_email_verified: true,
        authenticated_user_id: user.to_string(),
    })
    .await
    .map(|_| ())
}

/// Two people accept at once: neither count misses the other, and the team
/// owes one bill, not two.
#[tokio::test]
async fn two_joins_at_once_are_both_counted_and_owe_one_bill() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let svc = service(&db.pool);
    let team = team(&db, &svc, Some("sub_team")).await;

    let (ada, bo) = tokio::join!(join(&svc, &team, "ada"), join(&svc, &team, "bo"));
    ada.expect("join");
    bo.expect("join");
    assert_eq!(db.seat_count().await, 3);
    assert_eq!(db.owed().await, 1);

    svc.revoke_membership(team.id, "bo".to_string(), OWNER.to_string())
        .await
        .expect("remove");
    assert_eq!(db.seat_count().await, 2);
    assert_eq!(db.owed().await, 1);
    db.remove().await;
}

/// Stripe is down: the join stands, the bill waits for its backoff, and once
/// Stripe answers it is told once.
#[tokio::test]
async fn a_bill_is_sent_again_until_stripe_answers_and_then_no_more() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let svc = service(&db.pool);
    let team = team(&db, &svc, Some("sub_team")).await;
    let stripe = Arc::new(Stripe::default());
    let drain = drain(&db.pool, &stripe);
    stripe.down.store(true, Ordering::SeqCst);

    join(&svc, &team, "ada").await.expect("join");
    let start = Utc::now() + chrono::Duration::seconds(5);
    assert_eq!(drain.drain_once(start).await.unwrap().retried, 1);
    assert!(db.is_member("ada").await);

    stripe.down.store(false, Ordering::SeqCst);
    let early = drain.drain_once(start).await.unwrap();
    assert_eq!(early.claimed, 0, "sent before its backoff");
    let due = start + chrono::Duration::from_std(FIRST_BACKOFF).unwrap();
    assert_eq!(drain.drain_once(due).await.unwrap().completed, 1);
    assert_eq!(drain.drain_once(due).await.unwrap().claimed, 0);
    assert_eq!(*stripe.told.lock().unwrap(), [2]);
    db.remove().await;
}

/// Someone joins while an earlier bill is being sent: finishing that one does
/// not settle what the new member owes, and the two are never sent at once.
#[tokio::test]
async fn a_join_during_a_bill_is_billed_after_it() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let svc = service(&db.pool);
    let team = team(&db, &svc, Some("sub_team")).await;
    let queue = PgTeamBillQueue::new(db.pool.clone());
    let stripe = Arc::new(Stripe::default());
    let drain = drain(&db.pool, &stripe);

    join(&svc, &team, "ada").await.expect("join");
    let start = Utc::now() + chrono::Duration::seconds(5);
    let sending = queue.claim("node-b", 10, CLAIM_LEASE, start).await.unwrap();
    assert_eq!(sending.len(), 1);
    join(&svc, &team, "bo").await.expect("join");
    let meanwhile = start + chrono::Duration::seconds(5);
    assert_eq!(drain.drain_once(meanwhile).await.unwrap().claimed, 0);
    queue.complete(sending[0].id).await.unwrap();
    assert_eq!(db.owed().await, 1);

    let after = start + chrono::Duration::from_std(CLAIM_LEASE).unwrap();
    let after = after + chrono::Duration::seconds(1);
    assert_eq!(drain.drain_once(after).await.unwrap().completed, 1);
    assert_eq!(*stripe.told.lock().unwrap(), [3]);
    assert_eq!(db.owed().await, 0);
    db.remove().await;
}

/// A team that has not paid at Stripe is counted and owes no bill.
#[tokio::test]
async fn a_team_with_no_stripe_subscription_owes_no_bill() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let svc = service(&db.pool);
    let team = team(&db, &svc, None).await;

    join(&svc, &team, "ada").await.expect("join");
    assert_eq!(db.seat_count().await, 2);
    assert_eq!(db.owed().await, 0);
    db.remove().await;
}

/// The database refuses the seat count: the join is not half made, and the
/// invitation is still pending. The same for a removal.
#[tokio::test]
async fn a_change_of_members_whose_seat_count_is_not_stored_is_not_made() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let svc = service(&db.pool);
    let team = team(&db, &svc, Some("sub_team")).await;

    db.run("ALTER TABLE tenant_subscriptions ADD CONSTRAINT fault CHECK (seat_count < 2)")
        .await;
    assert!(join(&svc, &team, "ada").await.is_err(), "half a join");
    assert!(!db.is_member("ada").await);
    assert_eq!(db.invitation("ada").await, "pending");
    assert_eq!(db.owed().await, 0);

    db.run("ALTER TABLE tenant_subscriptions DROP CONSTRAINT fault")
        .await;
    join(&svc, &team, "bo").await.expect("join");
    db.run("ALTER TABLE tenant_subscriptions ADD CONSTRAINT fault CHECK (seat_count > 1)")
        .await;
    let removed = svc
        .revoke_membership(team.id, "bo".to_string(), OWNER.to_string())
        .await;
    assert!(removed.is_err(), "half a removal");
    assert!(db.is_member("bo").await);
    db.remove().await;
}

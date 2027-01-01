// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A team's joins, removals and deletion against a real PostgreSQL (ADR-111,
//! DEC-111 clauses 1 and 4): the change and what it owes at Stripe are stored
//! together or not at all, and Stripe is told afterwards, until it answers.
//!
//! CI sets `AEGIS_TEST_POSTGRES_URL`; elsewhere the tests say they were
//! skipped and pass.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use aegis_orchestrator_core::application::billing_service::{BillingService, BillingServiceError};
use aegis_orchestrator_core::application::team_bill_outbox::{TeamBillDrain, TeamBillQueue};
use aegis_orchestrator_core::application::team_service::{
    AcceptInvitationCommand, InvitationMail, InvitationMailer, InviteMemberCommand,
    ProvisionTeamCommand, StandardTeamService, TeamService, TeamServiceError,
};
use aegis_orchestrator_core::application::vault_delete_outbox::{CLAIM_LEASE, FIRST_BACKOFF};
use aegis_orchestrator_core::domain::secrets::{SensitiveBytes, SensitiveString};
use aegis_orchestrator_core::domain::team::{Team, TeamId, TeamInvitationId, TeamRepository};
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
    cancelled: Mutex<Vec<String>>,
    /// The owner's tenant and the most extra seats it may keep.
    lowered: Mutex<Vec<(String, u32)>>,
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
        tenant_id: &TenantId,
    ) -> Result<(), BillingServiceError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(BillingServiceError::Stripe("503".to_string()));
        }
        let tenant = tenant_id.as_str().to_string();
        self.cancelled.lock().unwrap().push(tenant);
        Ok(())
    }
    async fn lower_owner_seats(
        &self,
        owner: &TenantId,
        needed: u32,
    ) -> Result<(), BillingServiceError> {
        let owner = owner.as_str().to_string();
        self.lowered.lock().unwrap().push((owner, needed));
        Ok(())
    }
    async fn bill_owner_seats(
        &self,
        _owner: &TenantId,
        _teams: &[(TenantId, u32)],
        _owed: Uuid,
    ) -> Result<(), BillingServiceError> {
        panic!("no team is handed over here")
    }
}

/// What the invitees were mailed: each invitation's token, kept here. Nothing
/// is sent.
static MAILED: Mutex<Vec<(TeamInvitationId, SensitiveString)>> = Mutex::new(Vec::new());

struct KeptMail;

#[async_trait]
impl InvitationMailer for KeptMail {
    async fn send(&self, mail: &InvitationMail) -> Result<(), String> {
        let kept = (mail.invitation_id, mail.token.clone());
        MAILED.lock().unwrap().push(kept);
        Ok(())
    }
}

/// The token the invitee of `invitation` was mailed.
fn mailed_token(invitation: TeamInvitationId) -> SensitiveString {
    let mailed = MAILED.lock().unwrap();
    let kept = mailed.iter().find(|(id, _)| *id == invitation);
    kept.map(|(_, token)| token.clone())
        .expect("the invitation was mailed")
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
    .with_invitation_mailer(Some(Arc::new(KeptMail)))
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
    .bind(if stripe_id.is_some() {
        "active"
    } else {
        "none"
    })
    .execute(&db.pool)
    .await
    .expect("insert the team's subscription");
    team
}

/// The owner's own tenant, with a running Stripe subscription.
async fn owner_pays(db: &TestDb) {
    db.run(
        "INSERT INTO tenants (slug, display_name, status, keycloak_realm, openbao_namespace, \
         created_at, updated_at) VALUES ('u-ownersub', 'Owner', 'active', 'zaru-consumer', \
         'tenant-u-ownersub', now(), now())",
    )
    .await;
    db.run(
        "INSERT INTO tenant_subscriptions \
         (tenant_id, stripe_customer_id, stripe_subscription_id, tier, status) \
         VALUES ('u-ownersub', 'cus_owner', 'sub_owner', 'business', 'active')",
    )
    .await;
}

async fn delete(db: &TestDb, team: &Team) -> bool {
    let teams = PgTeamRepository::new(db.pool.clone());
    teams.delete(&team.id).await.is_ok()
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
        token: mailed_token(issued.invitation_id),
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

/// A deleted team's own subscription is cancelled, and again after Stripe was
/// down: the deletion stands and does not wait for it.
#[tokio::test]
async fn a_deleted_team_is_cancelled_at_stripe_until_stripe_answers() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let svc = service(&db.pool);
    let team = team(&db, &svc, Some("sub_team")).await;
    let stripe = Arc::new(Stripe::default());
    let drain = drain(&db.pool, &stripe);
    stripe.down.store(true, Ordering::SeqCst);

    assert!(delete(&db, &team).await);
    let start = Utc::now() + chrono::Duration::seconds(5);
    assert_eq!(drain.drain_once(start).await.unwrap().retried, 1);
    assert_eq!(db.owed().await, 1, "still owed");

    stripe.down.store(false, Ordering::SeqCst);
    let due = start + chrono::Duration::from_std(FIRST_BACKOFF).unwrap();
    assert_eq!(drain.drain_once(due).await.unwrap().completed, 1);
    assert_eq!(*stripe.cancelled.lock().unwrap(), [team.tenant_id.as_str()]);
    assert!(
        stripe.told.lock().unwrap().is_empty(),
        "no seats are billed"
    );
    assert_eq!(db.owed().await, 0);
    db.remove().await;
}

/// The owner pays for the seats: after one of their teams is deleted they
/// keep what the other one uses beyond its five included seats, no more.
#[tokio::test]
async fn an_owner_keeps_only_the_seats_their_other_teams_use() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let svc = service(&db.pool);
    owner_pays(&db).await;
    let gone = team(&db, &svc, None).await;
    let kept = team(&db, &svc, None).await;
    db.run(&format!(
        "INSERT INTO team_memberships (team_id, user_id, role, status, joined_at) \
         SELECT '{}', 'member-' || n, 'member', 'active', now() FROM generate_series(1, 6) n",
        kept.id.0
    ))
    .await;
    let stripe = Arc::new(Stripe::default());
    let drain = drain(&db.pool, &stripe);

    assert!(delete(&db, &gone).await);
    let first = Utc::now() + chrono::Duration::seconds(5);
    assert_eq!(drain.drain_once(first).await.unwrap().completed, 1);
    assert!(delete(&db, &kept).await);
    let second = Utc::now() + chrono::Duration::seconds(5);
    assert_eq!(drain.drain_once(second).await.unwrap().completed, 1);

    let owner = "u-ownersub".to_string();
    assert_eq!(
        *stripe.lowered.lock().unwrap(),
        [(owner.clone(), 2), (owner, 0)]
    );
    db.remove().await;
}

/// Nobody pays at Stripe: a deletion owes nothing.
#[tokio::test]
async fn a_deleted_team_nobody_pays_for_owes_nothing() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let svc = service(&db.pool);
    let team = team(&db, &svc, None).await;

    assert!(delete(&db, &team).await);
    assert_eq!(db.owed().await, 0);
    db.remove().await;
}

/// What a deletion owes cannot be stored: the team is not deleted.
#[tokio::test]
async fn a_team_whose_end_of_billing_is_not_stored_is_not_deleted() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let svc = service(&db.pool);
    let team = team(&db, &svc, Some("sub_team")).await;
    db.run("ALTER TABLE pending_team_bills ADD CONSTRAINT fault CHECK (attempts < 0)")
        .await;

    assert!(!delete(&db, &team).await);
    let teams = PgTeamRepository::new(db.pool.clone());
    assert!(teams.find_by_id(&team.id).await.unwrap().is_some());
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

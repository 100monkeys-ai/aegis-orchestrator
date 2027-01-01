// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A team's ownership is handed over, against a real PostgreSQL (ADR-111,
//! Update `ownership-transfer-2026-12-31`; DEC-111 clause 11): who may offer
//! and accept, what an acceptance changes in one transaction, and that Stripe
//! is told afterwards, until it answers.
//!
//! CI sets `AEGIS_TEST_POSTGRES_URL`; elsewhere the tests say they were
//! skipped and pass. No mail is sent: the mailer here keeps what it is given.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use aegis_orchestrator_core::application::billing_service::{BillingService, BillingServiceError};
use aegis_orchestrator_core::application::team_bill_outbox::TeamBillDrain;
use aegis_orchestrator_core::application::team_ownership::{
    OfferMail, OfferMailer, OwnershipError, OwnershipTransferService,
};
use aegis_orchestrator_core::application::vault_delete_outbox::FIRST_BACKOFF;
use aegis_orchestrator_core::domain::team::{
    Membership, MembershipRepository, MembershipRole, MembershipStatus, Team, TeamEvent, TeamId,
    TeamRepository,
};
use aegis_orchestrator_core::domain::team_ownership::OfferStatus;
use aegis_orchestrator_core::domain::tenancy::TenantTier;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::event_bus::{DomainEvent, EventBus};
use aegis_orchestrator_core::infrastructure::repositories::postgres_team::{
    PgMembershipRepository, PgTeamRepository,
};
use aegis_orchestrator_core::infrastructure::repositories::postgres_team_bill_queue::PgTeamBillQueue;
use aegis_orchestrator_core::infrastructure::repositories::postgres_team_ownership::PgOwnershipOfferRepository;
use aegis_orchestrator_core::infrastructure::repositories::PostgresBillingRepository;
use async_trait::async_trait;
use chrono::{Duration, Utc};
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use uuid::Uuid;

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");
const OWNER: &str = "owner-sub";
const HEIR: &str = "heir-sub";
const ADMIN: &str = "admin-sub";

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

/// Stripe as the drain sees it: it can be down, and keeps what it was told.
/// Teams, each with how many members it has.
type TeamSizes = Vec<(String, u32)>;

#[derive(Default)]
struct Stripe {
    down: AtomicBool,
    cancelled: Mutex<Vec<String>>,
    lowered: Mutex<Vec<(String, u32)>>,
    /// The owner's tenant, and each of their teams with its members.
    billed: Mutex<Vec<(String, TeamSizes)>>,
}

impl Stripe {
    fn answers(&self) -> Result<(), BillingServiceError> {
        match self.down.load(Ordering::SeqCst) {
            true => Err(BillingServiceError::Stripe("503".to_string())),
            false => Ok(()),
        }
    }

    fn was_told_nothing(&self) -> bool {
        self.cancelled.lock().unwrap().is_empty()
            && self.lowered.lock().unwrap().is_empty()
            && self.billed.lock().unwrap().is_empty()
    }
}

#[async_trait]
impl BillingService for Stripe {
    async fn bill_seats(&self, _: &TenantId, _: u32, _: Uuid) -> Result<(), BillingServiceError> {
        panic!("a team that was handed over is billed on its owner's subscription")
    }
    async fn provision_team_customer(
        &self,
        _: TeamId,
        _: String,
        _: &TenantId,
        _: TenantTier,
    ) -> Result<String, BillingServiceError> {
        Ok("cus_team".to_string())
    }
    async fn cancel_team_subscription(&self, tenant: &TenantId) -> Result<(), BillingServiceError> {
        self.answers()?;
        self.cancelled.lock().unwrap().push(tenant.to_string());
        Ok(())
    }
    async fn lower_owner_seats(
        &self,
        owner: &TenantId,
        needed: u32,
    ) -> Result<(), BillingServiceError> {
        self.answers()?;
        self.lowered
            .lock()
            .unwrap()
            .push((owner.to_string(), needed));
        Ok(())
    }
    async fn bill_owner_seats(
        &self,
        owner: &TenantId,
        teams: &[(TenantId, u32)],
        _: Uuid,
    ) -> Result<(), BillingServiceError> {
        self.answers()?;
        let teams = teams
            .iter()
            .map(|(team, members)| (team.to_string(), *members))
            .collect();
        self.billed.lock().unwrap().push((owner.to_string(), teams));
        Ok(())
    }
}

#[derive(Default)]
struct KeptMail {
    mails: Mutex<Vec<OfferMail>>,
    fails: AtomicBool,
}

#[async_trait]
impl OfferMailer for KeptMail {
    async fn send(&self, mail: &OfferMail) -> Result<(), String> {
        if self.fails.load(Ordering::SeqCst) {
            return Err("the web client answered 502".to_string());
        }
        self.mails.lock().unwrap().push(mail.clone());
        Ok(())
    }
}

/// The service as every node builds it, with nothing switched.
fn as_built(pool: &PgPool, mail: &Arc<KeptMail>, bus: &Arc<EventBus>) -> OwnershipTransferService {
    OwnershipTransferService::new(
        Arc::new(PgOwnershipOfferRepository::new(pool.clone())),
        Arc::new(PgTeamRepository::new(pool.clone())),
        Arc::new(PgMembershipRepository::new(pool.clone())),
        Arc::new(PostgresBillingRepository::new(pool.clone())),
        None,
        Some(mail.clone()),
        bus.clone(),
    )
}

/// A team of `OWNER` with the members `HEIR` and `ADMIN`, in a database of
/// its own. Its `service` hands teams over.
struct World {
    server: PgPool,
    name: String,
    pool: PgPool,
    team: Team,
    bus: Arc<EventBus>,
    mail: Arc<KeptMail>,
    stripe: Arc<Stripe>,
    service: OwnershipTransferService,
}

impl World {
    async fn new() -> Option<Self> {
        let url = postgres_url()?;
        let server = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("connect to the test PostgreSQL");
        let name = format!("aegis_team_owner_{}", Uuid::new_v4().simple());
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

        let team = new_team(&pool, OWNER).await;
        let members = PgMembershipRepository::new(pool.clone());
        for (user, role) in [
            (HEIR, MembershipRole::Member),
            (ADMIN, MembershipRole::Admin),
        ] {
            let member = Membership::new_active(team.id, user.to_string(), role);
            members.save(&member).await.expect("store a member");
        }
        let bus = Arc::new(EventBus::with_default_capacity());
        let mail = Arc::new(KeptMail::default());
        let service = as_built(&pool, &mail, &bus).switched(true);
        Some(Self {
            server,
            name,
            pool,
            team,
            bus,
            mail,
            stripe: Arc::new(Stripe::default()),
            service,
        })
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

    /// Who the team's row and its memberships say it belongs to.
    async fn standing(&self) -> (String, Vec<(String, String)>) {
        let owner = sqlx::query_scalar("SELECT owner_user_id FROM teams WHERE id = $1")
            .bind(self.team.id.0)
            .fetch_one(&self.pool)
            .await
            .expect("read the owner");
        let roles = sqlx::query_as(
            "SELECT user_id, role FROM team_memberships WHERE team_id = $1 ORDER BY user_id",
        )
        .bind(self.team.id.0)
        .fetch_all(&self.pool)
        .await
        .expect("read the roles");
        (owner, roles)
    }

    async fn owed(&self) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM pending_team_bills")
            .fetch_one(&self.pool)
            .await
            .expect("count the bills owed")
    }

    async fn last_offer(&self) -> OfferStatus {
        let seen = self.service.view(&self.team.id, OWNER).await.unwrap();
        seen.expect("the owner sees the last offer").offer.status
    }

    async fn offer(&self) {
        self.service
            .offer(&self.team.id, OWNER, HEIR)
            .await
            .expect("the owner offers the team");
    }

    async fn accept(&self) -> Result<(), OwnershipError> {
        self.service.accept(&self.team.id, HEIR).await.map(|_| ())
    }

    fn drain(&self) -> TeamBillDrain {
        TeamBillDrain::new(
            Arc::new(PgTeamBillQueue::new(self.pool.clone())),
            Arc::new(PgTeamRepository::new(self.pool.clone())),
            Arc::new(PgMembershipRepository::new(self.pool.clone())),
            self.stripe.clone(),
            "node-a",
        )
    }

    /// Nothing of the team changed, and nobody is billed.
    async fn assert_as_it_was(&self, when: &str) {
        assert_eq!(self.standing().await, before(), "{when}");
        assert_eq!(self.owed().await, 0, "{when}");
    }
}

fn roles(of: [(&str, &str); 3]) -> Vec<(String, String)> {
    of.iter()
        .map(|(user, role)| (user.to_string(), role.to_string()))
        .collect()
}

fn before() -> (String, Vec<(String, String)>) {
    let roles = roles([(ADMIN, "admin"), (HEIR, "member"), (OWNER, "owner")]);
    (OWNER.to_string(), roles)
}

async fn tenant(pool: &PgPool, slug: &str) {
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, status, keycloak_realm, openbao_namespace, \
         created_at, updated_at) VALUES ($1, $1, 'active', 'zaru-consumer', 'tenant-' || $1, \
         now(), now())",
    )
    .bind(slug)
    .execute(pool)
    .await
    .expect("store a tenant");
}

async fn new_team(pool: &PgPool, owner: &str) -> Team {
    let team = Team::provision("Acme".into(), owner.into(), TenantTier::Business).unwrap();
    tenant(pool, team.tenant_id.as_str()).await;
    PgTeamRepository::new(pool.clone())
        .save(&team)
        .await
        .expect("store the team");
    let member = Membership::new_active(team.id, owner.to_string(), MembershipRole::Owner);
    PgMembershipRepository::new(pool.clone())
        .save(&member)
        .await
        .expect("store the owner");
    team
}

/// A Stripe subscription of `tenant`.
async fn subscription(pool: &PgPool, tenant: &str, tier: &str, status: &str) {
    sqlx::query(
        "INSERT INTO tenant_subscriptions \
         (tenant_id, stripe_customer_id, stripe_subscription_id, tier, status) \
         VALUES ($1, 'cus_' || $1, 'sub_' || $1, $2, $3)",
    )
    .bind(tenant)
    .bind(tier)
    .bind(status)
    .execute(pool)
    .await
    .expect("store a subscription");
}

/// The receiver's own plan.
async fn heir_has(world: &World, tier: &str, status: &str) {
    tenant(&world.pool, "u-heirsub").await;
    subscription(&world.pool, "u-heirsub", tier, status).await;
}

/// A node hands no team over unless that is switched on. An offer and an
/// acceptance are refused, also of an offer that waits already and by a
/// receiver who could pay: nobody is mailed, the team stays its owner's, and
/// no bill is owed or told to Stripe.
#[tokio::test]
async fn as_built_no_team_is_handed_over_and_no_bill_changes() {
    let Some(world) = World::new().await else {
        return;
    };
    heir_has(&world, "business", "active").await;
    world.offer().await;
    let mailed = world.mail.mails.lock().unwrap().len();
    let off = as_built(&world.pool, &world.mail, &world.bus);
    let team = &world.team.id;

    let offered = off.offer(team, OWNER, ADMIN).await;
    assert!(
        matches!(offered, Err(OwnershipError::NotAvailable)),
        "{offered:?}"
    );
    let accepted = off.accept(team, HEIR).await;
    assert!(
        matches!(accepted, Err(OwnershipError::NotAvailable)),
        "{accepted:?}"
    );
    for who in [OWNER, HEIR] {
        let seen = off.view(team, who).await;
        assert!(
            matches!(seen, Err(OwnershipError::NotAvailable)),
            "{who}: {seen:?}"
        );
    }

    assert_eq!(world.mail.mails.lock().unwrap().len(), mailed);
    assert_eq!(world.last_offer().await, OfferStatus::Pending);
    world.assert_as_it_was("switched off").await;
    let due = Utc::now() + Duration::seconds(5);
    assert_eq!(world.drain().drain_once(due).await.unwrap().claimed, 0);
    assert!(world.stripe.was_told_nothing());
    world.remove().await;
}

/// T1, T2: the Owner alone offers, to another active member. The receiver is
/// mailed, and nothing of the team changes by it.
#[tokio::test]
async fn only_the_owner_offers_and_only_to_another_active_member() {
    let Some(world) = World::new().await else {
        return;
    };
    let team = &world.team.id;
    for nobody in [ADMIN, HEIR, "a-stranger"] {
        let refused = world.service.offer(team, nobody, HEIR).await;
        assert!(
            matches!(refused, Err(OwnershipError::NotOwner)),
            "{nobody}: {refused:?}"
        );
    }
    for to in [OWNER, "a-stranger"] {
        let refused = world.service.offer(team, OWNER, to).await;
        assert!(
            matches!(refused, Err(OwnershipError::NotAMember)),
            "{to}: {refused:?}"
        );
    }
    assert!(world.mail.mails.lock().unwrap().is_empty());

    let offered = world.service.offer(team, OWNER, HEIR).await.unwrap();
    assert!(offered.mailed);
    assert_eq!(offered.offer.status, OfferStatus::Pending);
    assert_eq!(
        offered.offer.expires_at - offered.offer.offered_at,
        Duration::days(7)
    );
    let mails = world.mail.mails.lock().unwrap().clone();
    assert_eq!(mails.len(), 1);
    assert_eq!(mails[0].to_user_id, HEIR);
    assert_eq!(mails[0].team_name, "Acme");
    world.assert_as_it_was("an offer waits").await;
    world.remove().await;
}

/// A mail that could not be sent is said, and the offer stands.
#[tokio::test]
async fn an_offer_whose_mail_fails_still_waits() {
    let Some(world) = World::new().await else {
        return;
    };
    world.mail.fails.store(true, Ordering::SeqCst);
    let offered = world.service.offer(&world.team.id, OWNER, HEIR).await;
    assert!(!offered.unwrap().mailed);
    assert_eq!(world.last_offer().await, OfferStatus::Pending);
    world.remove().await;
}

/// T1: one offer at a time. A new one takes the place of the one that waits,
/// whose receiver can then accept nothing.
#[tokio::test]
async fn a_new_offer_takes_the_place_of_the_one_that_waits() {
    let Some(world) = World::new().await else {
        return;
    };
    heir_has(&world, "business", "active").await;
    world.offer().await;
    world
        .service
        .offer(&world.team.id, OWNER, ADMIN)
        .await
        .expect("another offer");
    let waiting: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM team_ownership_offers WHERE status = 'pending'")
            .fetch_one(&world.pool)
            .await
            .unwrap();
    assert_eq!(waiting, 1);
    assert!(matches!(world.accept().await, Err(OwnershipError::NoOffer)));
    world.assert_as_it_was("a replaced offer").await;
    world.remove().await;
}

/// T2: only the receiver accepts or declines, and only the Owner withdraws.
#[tokio::test]
async fn an_offer_is_answered_by_its_receiver_alone() {
    let Some(world) = World::new().await else {
        return;
    };
    heir_has(&world, "business", "active").await;
    world.offer().await;
    let team = &world.team.id;
    for other in [OWNER, ADMIN, "a-stranger"] {
        let accepted = world.service.accept(team, other).await;
        assert!(
            matches!(accepted, Err(OwnershipError::NoOffer)),
            "{other}: {accepted:?}"
        );
        let declined = world.service.decline(team, other).await;
        assert!(
            matches!(declined, Err(OwnershipError::NoOffer)),
            "{other}: {declined:?}"
        );
    }
    for other in [HEIR, ADMIN] {
        let withdrawn = world.service.withdraw(team, other).await;
        assert!(
            matches!(withdrawn, Err(OwnershipError::NotOwner)),
            "{other}: {withdrawn:?}"
        );
    }
    assert!(world.service.view(team, ADMIN).await.unwrap().is_none());
    assert_eq!(world.last_offer().await, OfferStatus::Pending);
    world.assert_as_it_was("answered by others").await;
    world.remove().await;
}

/// T3: an acceptance needs an active Business or Enterprise subscription of
/// the receiver's own. The offer stays, and is accepted once there is one.
#[tokio::test]
async fn a_receiver_without_a_paying_plan_of_their_own_is_refused_and_can_accept_later() {
    let Some(world) = World::new().await else {
        return;
    };
    world.offer().await;
    let refused = world.accept().await;
    assert!(
        matches!(refused, Err(OwnershipError::NoPlan { payment_due: false })),
        "no subscription: {refused:?}"
    );
    heir_has(&world, "pro", "active").await;
    for (tier, status, due) in [
        ("pro", "active", false),
        ("business", "canceled", false),
        ("business", "past_due", true),
        ("enterprise", "past_due", true),
    ] {
        world
            .run(&format!(
                "UPDATE tenant_subscriptions SET tier = '{tier}', status = '{status}' \
                 WHERE tenant_id = 'u-heirsub'"
            ))
            .await;
        let refused = world.accept().await;
        assert!(
            matches!(&refused, Err(OwnershipError::NoPlan { payment_due }) if *payment_due == due),
            "{tier}, {status}: {refused:?}"
        );
        world.assert_as_it_was(status).await;
    }
    world
        .run("UPDATE tenant_subscriptions SET tier = 'business', status = 'active'")
        .await;
    world.accept().await.expect("the receiver has a plan now");
    world.remove().await;
}

/// T4, T5: an acceptance makes the receiver the Owner and the old owner an
/// Admin, and both bills follow once Stripe answers: the old owner's seats are
/// taken off, the team's own subscription ends, and the seats of the
/// receiver's teams are set on the receiver's subscription.
#[tokio::test]
async fn an_acceptance_moves_the_role_and_both_bills_though_stripe_fails_at_first() {
    let Some(world) = World::new().await else {
        return;
    };
    heir_has(&world, "business", "active").await;
    let team = world.team.tenant_id.to_string();
    subscription(&world.pool, &team, "business", "active").await;
    let mut events = world.bus.subscribe();
    world.offer().await;
    world.accept().await.expect("accepted");

    let after = roles([(ADMIN, "admin"), (HEIR, "owner"), (OWNER, "admin")]);
    assert_eq!(world.standing().await, (HEIR.to_string(), after));
    assert_eq!(world.owed().await, 1);
    let (mut offered, mut moved) = (0, 0);
    while let Ok(event) = events.try_recv() {
        match event {
            DomainEvent::Team(TeamEvent::OwnershipOffered { .. }) => offered += 1,
            DomainEvent::Team(TeamEvent::OwnershipTransferred {
                from_user_id,
                to_user_id,
                ..
            }) => {
                assert_eq!((from_user_id.as_str(), to_user_id.as_str()), (OWNER, HEIR));
                moved += 1;
            }
            _ => {}
        }
    }
    assert_eq!((offered, moved), (1, 1));

    world.stripe.down.store(true, Ordering::SeqCst);
    let start = Utc::now() + Duration::seconds(5);
    let drain = world.drain();
    assert_eq!(drain.drain_once(start).await.unwrap().retried, 1);
    assert!(world.stripe.was_told_nothing());
    assert_eq!(world.standing().await.0, HEIR, "the transfer stands");

    world.stripe.down.store(false, Ordering::SeqCst);
    let due = start + Duration::from_std(FIRST_BACKOFF).unwrap();
    assert_eq!(drain.drain_once(due).await.unwrap().completed, 1);
    assert_eq!(
        *world.stripe.cancelled.lock().unwrap(),
        std::slice::from_ref(&team)
    );
    assert_eq!(
        *world.stripe.lowered.lock().unwrap(),
        [("u-ownersub".to_string(), 0)]
    );
    assert_eq!(
        *world.stripe.billed.lock().unwrap(),
        [("u-heirsub".to_string(), vec![(team, 3)])]
    );
    assert_eq!(world.owed().await, 0);

    let again = world.accept().await;
    assert!(matches!(again, Err(OwnershipError::NoOffer)), "{again:?}");
    world.remove().await;
}

/// Two handovers before Stripe answered: both people the team left are
/// settled, and the one it came to.
#[tokio::test]
async fn two_handovers_that_wait_together_settle_everybody() {
    let Some(world) = World::new().await else {
        return;
    };
    heir_has(&world, "business", "active").await;
    tenant(&world.pool, "u-adminsub").await;
    subscription(&world.pool, "u-adminsub", "enterprise", "active").await;
    world.offer().await;
    world.accept().await.expect("the first");
    let team = &world.team.id;
    world.service.offer(team, HEIR, ADMIN).await.unwrap();
    world.service.accept(team, ADMIN).await.expect("the second");
    assert_eq!(world.owed().await, 1);

    let due = Utc::now() + Duration::seconds(5);
    assert_eq!(world.drain().drain_once(due).await.unwrap().completed, 1);
    let lowered = world.stripe.lowered.lock().unwrap().clone();
    assert_eq!(
        lowered,
        [("u-ownersub".to_string(), 0), ("u-heirsub".to_string(), 0)]
    );
    let billed = world.stripe.billed.lock().unwrap().clone();
    assert_eq!(billed.len(), 1);
    assert_eq!(billed[0].0, "u-adminsub");
    world.remove().await;
}

/// What an acceptance owes cannot be stored: nothing is handed over, and the
/// offer still waits.
#[tokio::test]
async fn an_acceptance_whose_bill_is_not_stored_hands_nothing_over() {
    let Some(world) = World::new().await else {
        return;
    };
    heir_has(&world, "business", "active").await;
    world.offer().await;
    world
        .run("ALTER TABLE pending_team_bills ADD CONSTRAINT fault CHECK (attempts < 0)")
        .await;
    let failed = world.accept().await;
    assert!(
        matches!(failed, Err(OwnershipError::Repository(_))),
        "{failed:?}"
    );
    world.assert_as_it_was("a fault").await;
    assert_eq!(world.last_offer().await, OfferStatus::Pending);
    world.remove().await;
}

/// T6: an offer that was withdrawn, was declined, lapsed or lost its receiver
/// leaves the team as it was, accepts nothing, and the Owner sees how it
/// ended.
#[tokio::test]
async fn an_offer_that_ended_leaves_the_team_as_it_was() {
    for ended in [
        OfferStatus::Withdrawn,
        OfferStatus::Declined,
        OfferStatus::Lapsed,
    ] {
        let Some(world) = World::new().await else {
            return;
        };
        heir_has(&world, "business", "active").await;
        world.offer().await;
        let mut events = world.bus.subscribe();
        let team = &world.team.id;
        match ended {
            OfferStatus::Withdrawn => world.service.withdraw(team, OWNER).await.unwrap(),
            OfferStatus::Declined => world.service.decline(team, HEIR).await.unwrap(),
            _ => {
                let in_time = world.service.lapse(Utc::now() + Duration::days(6)).await;
                assert_eq!(in_time.unwrap(), 0);
                let late = world.service.lapse(Utc::now() + Duration::days(8)).await;
                assert_eq!(late.unwrap(), 1);
            }
        }
        assert_eq!(world.last_offer().await, ended);
        let refused = world.accept().await;
        assert!(
            matches!(refused, Err(OwnershipError::NoOffer)),
            "{ended:?}: {refused:?}"
        );
        world.assert_as_it_was(ended.as_str()).await;
        let told = std::iter::from_fn(|| events.try_recv().ok())
            .filter(|event| {
                matches!(event, DomainEvent::Team(TeamEvent::OwnershipOfferClosed { outcome, .. })
                    if *outcome == ended)
            })
            .count();
        assert_eq!(told, 1, "{ended:?}");
        world.remove().await;
    }
}

/// T6: an offer past its seven days is not accepted, also before anything
/// has marked it as lapsed.
#[tokio::test]
async fn an_offer_past_its_time_is_not_accepted() {
    let Some(world) = World::new().await else {
        return;
    };
    heir_has(&world, "business", "active").await;
    world.offer().await;
    world
        .run("UPDATE team_ownership_offers SET expires_at = now() - interval '1 second'")
        .await;
    assert!(matches!(world.accept().await, Err(OwnershipError::NoOffer)));
    assert_eq!(world.last_offer().await, OfferStatus::Lapsed);
    world.assert_as_it_was("lapsed").await;
    world.remove().await;
}

/// T6: the offer ends with its receiver's membership, and coming back does
/// not bring it back.
#[tokio::test]
async fn an_offer_ends_when_its_receiver_leaves_the_team() {
    let Some(world) = World::new().await else {
        return;
    };
    heir_has(&world, "business", "active").await;
    world.offer().await;
    let members = PgMembershipRepository::new(world.pool.clone());
    members.revoke(&world.team.id, HEIR).await.unwrap();
    assert_eq!(world.last_offer().await, OfferStatus::MemberLeft);

    let back = Membership::new_active(world.team.id, HEIR.into(), MembershipRole::Member);
    members.save(&back).await.unwrap();
    assert!(matches!(world.accept().await, Err(OwnershipError::NoOffer)));
    world.remove().await;
}

/// T7: a suspended team is neither offered nor accepted.
#[tokio::test]
async fn a_suspended_team_is_not_handed_over() {
    let Some(world) = World::new().await else {
        return;
    };
    heir_has(&world, "business", "active").await;
    world.offer().await;
    world.run("UPDATE teams SET status = 'suspended'").await;
    let accepted = world.accept().await;
    assert!(
        matches!(accepted, Err(OwnershipError::Suspended)),
        "{accepted:?}"
    );
    let offered = world.service.offer(&world.team.id, OWNER, ADMIN).await;
    assert!(
        matches!(offered, Err(OwnershipError::Suspended)),
        "{offered:?}"
    );
    world.assert_as_it_was("suspended").await;
    world.remove().await;
}

/// T2: what the receiver takes on is said before they accept: the tier, the
/// seats beyond the included ones, and all the seats they then pay for. A
/// team with a running subscription of its own is not among them.
#[tokio::test]
async fn the_receiver_is_told_what_they_take_on() {
    let Some(world) = World::new().await else {
        return;
    };
    world.offer().await;
    let team = &world.team.id;
    let seen = world.service.view(team, HEIR).await.unwrap().unwrap();
    let terms = seen.terms.expect("the receiver's terms");
    assert_eq!(terms.team_tier, None, "no plan yet");
    assert_eq!(terms.extra_seats, None);

    heir_has(&world, "business", "active").await;
    let other = new_team(&world.pool, HEIR).await;
    let paying = new_team(&world.pool, HEIR).await;
    subscription(&world.pool, paying.tenant_id.as_str(), "business", "active").await;
    // 3 and 4 more make seven; 1 and 7 more make eight.
    for (id, more) in [(team.0, 4), (other.id.0, 7), (paying.id.0, 20)] {
        world
            .run(&format!(
                "INSERT INTO team_memberships (team_id, user_id, role, status, joined_at) \
                 SELECT '{id}', 'member-' || n, 'member', 'active', now() \
                 FROM generate_series(1, {more}) n"
            ))
            .await;
    }
    let seen = world.service.view(team, HEIR).await.unwrap().unwrap();
    let terms = seen.terms.expect("the receiver's terms");
    assert_eq!(terms.team_tier, Some(TenantTier::Business));
    assert_eq!(terms.members, 7);
    assert_eq!(terms.extra_seats, Some(2));
    assert_eq!(terms.seats_billed, Some(5));
    let owner = world.service.view(team, OWNER).await.unwrap().unwrap();
    assert!(owner.terms.is_none(), "the terms are the receiver's");
    world.remove().await;
}

/// A change of role or a removal decided before a handover and stored after
/// it does not take the team from its new owner.
#[tokio::test]
async fn a_late_change_of_members_leaves_the_new_owner_in_place() {
    let Some(world) = World::new().await else {
        return;
    };
    heir_has(&world, "business", "active").await;
    world.offer().await;
    world.accept().await.unwrap();
    let members = PgMembershipRepository::new(world.pool.clone());
    let stale = Membership::new_active(world.team.id, HEIR.into(), MembershipRole::Admin);
    assert!(members.save(&stale).await.is_err());
    assert!(members.revoke(&world.team.id, HEIR).await.is_err());
    let stored = members.find_by_team(&world.team.id).await.unwrap();
    let heir = stored.iter().find(|m| m.user_id == HEIR).unwrap();
    assert_eq!(heir.role, MembershipRole::Owner);
    assert_eq!(heir.status, MembershipStatus::Active);
    world.remove().await;
}

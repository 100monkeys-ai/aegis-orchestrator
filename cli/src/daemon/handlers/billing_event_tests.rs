// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What an event of Stripe leaves stored, against the stand-in for Stripe:
//! when a step fails, when the event comes twice, and when it comes late.

use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Mutex;

use aegis_orchestrator_core::application::team_bill_outbox::PendingTeamBill;
use aegis_orchestrator_core::domain::team::{Membership, MembershipRole, Team};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::event_bus::{DomainEvent, EventBus};
use serde_json::Value;

use super::tests::webhook_self_healing::InMemoryBillingRepo;
use super::*;
use crate::daemon::handlers::payment_notice::{PaymentNotice, PaymentNoticeKind};
use crate::daemon::handlers::stripe_stand_in::{
    line, list, price, subscription, with, Answer, StripeStandIn, PERIOD_END,
};
use crate::daemon::handlers::test_support::{Memberships, Teams};

const PERSON: &str = "d1e2f3a4-b5c6-4d7e-8f90-a1b2c3d4e5f6";
const TENANT: &str = "u-d1e2f3a4b5c64d7e8f90a1b2c3d4e5f6";
const READ: &str = "GET /v1/subscriptions/sub_1";
const LIST: &str = "GET /v1/subscriptions";
const CHECKOUT: &str = "checkout.session.completed";
const CREATED: &str = "customer.subscription.created";
const UPDATED: &str = "customer.subscription.updated";
const DELETED: &str = "customer.subscription.deleted";
const PAYMENT_FAILED: &str = "invoice.payment_failed";

/// `sub_1`, a Pro plan of the person, in the state Stripe calls `status`.
fn pro(status: &str) -> Value {
    let lines = vec![line("si_base", price("base", "pro", "month", 2_900), 1)];
    let marks = json!({"tenant_id": TENANT, "user_sub": PERSON});
    with(
        subscription(lines),
        json!({"status": status, "metadata": marks}),
    )
}

/// `sub_2`, a Business plan of the same customer that is paid.
fn business() -> Value {
    let base = price("base", "business", "month", 9_900);
    let lines = vec![line("si_other", base, 1)];
    with(subscription(lines), json!({"id": "sub_2"}))
}

/// What a plan reaches beyond its row. It fails as long as it is told to.
#[derive(Default)]
struct Reached {
    fails: AtomicBool,
    by: Mutex<Vec<(String, TenantTier)>>,
    notices_fail: AtomicBool,
    notices: Mutex<Vec<PaymentNotice>>,
}

#[async_trait::async_trait]
impl PlanFollows for Reached {
    async fn follow(&self, tenant_id: &TenantId, tier: &TenantTier) -> Result<(), Unfinished> {
        if self.fails.load(SeqCst) {
            return Err(Unfinished::at("telling the sign-in")("no connection"));
        }
        let told = (tenant_id.as_str().to_string(), *tier);
        self.by.lock().unwrap().push(told);
        Ok(())
    }

    async fn tell_of_payment(&self, notice: &PaymentNotice) -> Result<(), Unfinished> {
        if self.notices_fail.load(SeqCst) {
            return Err(Unfinished::at("telling a person")("no connection"));
        }
        self.notices.lock().unwrap().push(notice.clone());
        Ok(())
    }
}

struct Core {
    stripe: StripeStandIn,
    rows: InMemoryBillingRepo,
    reached: Reached,
    bus: Arc<EventBus>,
}

impl Core {
    /// Keeps the person's `stored` subscription, with its plan and state.
    async fn keeping(stored: &str, tier: TenantTier, status: SubscriptionStatus) -> Self {
        let now = chrono::Utc::now();
        let rows = InMemoryBillingRepo::default();
        rows.insert(TenantSubscription {
            tenant_id: TenantId::from_string(TENANT).unwrap(),
            stripe_customer_id: "cus_1".to_string(),
            stripe_subscription_id: Some(stored.to_string()),
            tier,
            status,
            current_period_end: None,
            cancel_at_period_end: false,
            created_at: now,
            updated_at: now,
            seat_count: 1,
            user_sub: Some(PERSON.to_string()),
        });
        Self {
            stripe: StripeStandIn::start().await,
            rows,
            reached: Reached::default(),
            bus: Arc::new(EventBus::new(16)),
        }
    }

    /// An event of `sub_1` arrives.
    async fn receives(&self, event_type: &str) -> Result<(), Unfinished> {
        let events = StripeEvents {
            stripe: &self.stripe.client,
            rows: &self.rows,
            teams: None,
            memberships: None,
            bills: None,
            event_bus: &self.bus,
            follows: &self.reached,
        };
        events.settle(event_type, "sub_1").await
    }

    async fn row(&self) -> Option<TenantSubscription> {
        let tenant = TenantId::from_string(TENANT).unwrap();
        self.rows.get_subscription(&tenant).await.unwrap()
    }

    async fn terms(&self) -> Option<SubscriptionTerms> {
        let tenant = TenantId::from_string(TENANT).unwrap();
        self.rows.subscription_terms(&tenant).await.unwrap()
    }

    async fn plan(&self) -> (String, TenantTier, SubscriptionStatus) {
        let row = self.row().await.expect("the row");
        let id = row.stripe_subscription_id.expect("a subscription");
        (id, row.tier, row.status)
    }

    fn reached(&self) -> Vec<(String, TenantTier)> {
        self.reached.by.lock().unwrap().clone()
    }

    fn notices(&self) -> Vec<PaymentNotice> {
        self.reached.notices.lock().unwrap().clone()
    }
}

/// What the person of `sub_1`, a Pro plan, is told.
fn notice(kind: PaymentNoticeKind) -> PaymentNotice {
    PaymentNotice {
        user_id: PERSON.to_string(),
        kind,
        plan: "pro",
        subscription_id: "sub_1".to_string(),
        period_end: Some(PERIOD_END),
    }
}

fn plan(
    id: &str,
    tier: TenantTier,
    status: SubscriptionStatus,
) -> (String, TenantTier, SubscriptionStatus) {
    (id.to_string(), tier, status)
}

/// The database fails while an event is handled. The event is not finished,
/// nothing else is told of a plan that is not stored, and the same event once
/// more stores it.
#[tokio::test]
async fn an_event_that_could_not_be_stored_is_stored_when_it_comes_again() {
    use SubscriptionStatus::{Active, Canceled, PastDue};
    use TenantTier::{Business, Free, Pro};
    for (event, at_stripe, before, after) in [
        (CHECKOUT, "active", (Free, Canceled), (Pro, Active)),
        (CREATED, "active", (Free, Canceled), (Pro, Active)),
        (UPDATED, "active", (Business, Active), (Pro, Active)),
        (DELETED, "canceled", (Pro, Active), (Free, Canceled)),
        (PAYMENT_FAILED, "past_due", (Pro, Active), (Pro, PastDue)),
    ] {
        let core = Core::keeping("sub_1", before.0, before.1.clone()).await;
        for _ in 0..3 {
            core.stripe
                .answers(READ, Answer::ok(pro(at_stripe)))
                .answers(LIST, Answer::ok(list(vec![])));
        }

        core.rows.writes_fail.store(true, SeqCst);
        assert!(core.receives(event).await.is_err(), "{event}");
        core.rows.writes_fail.store(false, SeqCst);
        core.rows.reads_fail.store(true, SeqCst);
        assert!(core.receives(event).await.is_err(), "{event}");
        core.rows.reads_fail.store(false, SeqCst);
        assert_eq!(core.plan().await, plan("sub_1", before.0, before.1));
        assert!(core.reached().is_empty(), "{event}");

        core.receives(event).await.expect("finished");
        assert_eq!(core.plan().await, plan("sub_1", after.0, after.1));
        assert_eq!(core.reached(), [(TENANT.to_string(), after.0)], "{event}");
    }
}

/// The plan is stored and the sign-in cannot be told. The event is not
/// finished, and the same event once more tells it: also when what is stored
/// by then is the other subscription the person still pays for.
#[tokio::test]
async fn a_second_try_finishes_what_the_first_left() {
    use SubscriptionStatus::Active;
    use TenantTier::{Business, Pro};
    for (event, at_stripe, held, left) in [
        (UPDATED, "active", vec![], ("sub_1", Pro)),
        (DELETED, "canceled", vec![business()], ("sub_2", Business)),
    ] {
        let core = Core::keeping("sub_1", Pro, Active).await;
        core.stripe
            .answers(READ, Answer::ok(pro(at_stripe)))
            .answers(READ, Answer::ok(pro(at_stripe)))
            .answers(LIST, Answer::ok(list(held)));

        core.reached.fails.store(true, SeqCst);
        assert!(core.receives(event).await.is_err(), "{event}");
        assert_eq!(core.plan().await, plan(left.0, left.1, Active));

        core.reached.fails.store(false, SeqCst);
        core.receives(event).await.expect("finished");
        assert_eq!(core.plan().await, plan(left.0, left.1, Active));
        assert_eq!(core.reached(), [(TENANT.to_string(), left.1)], "{event}");
    }
}

/// Stripe keeps no order and may send an event twice. Whatever comes after
/// the end of a subscription, the plan stays ended.
#[tokio::test]
async fn a_late_event_does_not_bring_an_ended_plan_back() {
    use SubscriptionStatus::{Active, Canceled};
    let core = Core::keeping("sub_1", TenantTier::Pro, Active).await;
    for event in [DELETED, UPDATED, CREATED, CHECKOUT, PAYMENT_FAILED, DELETED] {
        core.stripe
            .answers(READ, Answer::ok(pro("canceled")))
            .answers(LIST, Answer::ok(list(vec![])));
        core.receives(event).await.expect("finished");
        let ended = plan("sub_1", TenantTier::Free, Canceled);
        assert_eq!(core.plan().await, ended, "{event}");
    }
}

/// The same event twice leaves what it left once, with the end of the period
/// that is paid.
#[tokio::test]
async fn an_event_that_comes_twice_changes_nothing_more() {
    let core = Core::keeping("sub_1", TenantTier::Free, SubscriptionStatus::Canceled).await;
    for event in [CREATED, CREATED, UPDATED, UPDATED, CREATED] {
        core.stripe.answers(READ, Answer::ok(pro("active")));
        core.receives(event).await.expect("finished");
        let active = plan("sub_1", TenantTier::Pro, SubscriptionStatus::Active);
        assert_eq!(core.plan().await, active, "{event}");
        let end = core.row().await.expect("the row").current_period_end;
        assert_eq!(end, unix_to_utc(PERIOD_END), "{event}");
    }
}

/// A plan cancelled in either of Stripe's two ways is kept as cancelled, with
/// the day it ends; one whose cancellation was taken back is not, and neither
/// is one that has ended (aa ITEM-375).
#[tokio::test]
async fn a_cancellation_is_kept_with_the_day_the_plan_ends() {
    let chosen = PERIOD_END - 86_400;
    let core = Core::keeping("sub_1", TenantTier::Pro, SubscriptionStatus::Active).await;
    for (change, ends_at) in [
        (json!({"cancel_at_period_end": true}), Some(PERIOD_END)),
        (json!({"cancel_at": chosen}), Some(chosen)),
        (json!({}), None),
        (json!({"cancel_at_period_end": true}), Some(PERIOD_END)),
    ] {
        let case = change.to_string();
        let at_stripe = with(pro("active"), change);
        core.stripe.answers(READ, Answer::ok(at_stripe));
        core.receives(UPDATED).await.expect("finished");
        let expected = SubscriptionTerms {
            billing_interval: Some("month".to_string()),
            current_period_end: unix_to_utc(PERIOD_END),
            cancelled: ends_at.is_some(),
            ends_at: ends_at.and_then(unix_to_utc),
        };
        assert_eq!(core.terms().await, Some(expected), "{case}");
        let row = core.row().await.expect("the row");
        assert_eq!(row.cancel_at_period_end, ends_at.is_some(), "{case}");
    }

    core.stripe
        .answers(READ, Answer::ok(pro("canceled")))
        .answers(LIST, Answer::ok(list(vec![])));
    core.receives(DELETED).await.expect("finished");
    let ended = core.terms().await.expect("kept");
    assert_eq!((ended.cancelled, ended.ends_at), (false, None));
}

/// The terms of a subscription stored before they were kept are read from
/// Stripe once, when its person's page asks. While Stripe does not answer,
/// the page is told what the row says (aa ITEM-375).
#[tokio::test]
async fn terms_that_are_not_known_are_read_from_stripe_once() {
    let core = Core::keeping("sub_1", TenantTier::Pro, SubscriptionStatus::Active).await;
    let row = core.row().await.expect("the row");
    assert_eq!(terms_of(None, &core.rows, &row).await, row_terms(&row));

    core.stripe.answers(READ, Answer::fault());
    let told = terms_of(Some(&core.stripe.client), &core.rows, &row).await;
    assert_eq!(told, row_terms(&row));

    let cancelled = with(pro("active"), json!({"cancel_at_period_end": true}));
    core.stripe.answers(READ, Answer::ok(cancelled));
    let before = core.stripe.received().len();
    for _ in 0..2 {
        let told = terms_of(Some(&core.stripe.client), &core.rows, &row).await;
        assert_eq!(told.billing_interval.as_deref(), Some("month"));
        assert_eq!(told.ends_at, unix_to_utc(PERIOD_END));
        assert!(told.cancelled);
    }
    assert_eq!(core.stripe.received().len(), before + 1);
}

/// A subscription Stripe has stopped asking payment for is not what is left
/// to a person whose other one ended (aa ITEM-375).
#[tokio::test]
async fn an_unpaid_subscription_does_not_take_the_place_of_an_ended_one() {
    let core = Core::keeping("sub_1", TenantTier::Pro, SubscriptionStatus::Active).await;
    let unpaid = with(business(), json!({"status": "unpaid"}));
    core.stripe
        .answers(READ, Answer::ok(pro("canceled")))
        .answers(LIST, Answer::ok(list(vec![unpaid])));
    core.receives(DELETED).await.expect("finished");
    let ended = plan("sub_1", TenantTier::Free, SubscriptionStatus::Canceled);
    assert_eq!(core.plan().await, ended);
}

/// A failed payment that was made good before its event arrived does not put
/// the person behind, and one of a surplus subscription never does (aa
/// ITEM-353).
#[tokio::test]
async fn a_failed_payment_counts_only_while_the_stored_subscription_is_behind() {
    use SubscriptionStatus::{Active, PastDue};
    for (stored, at_stripe, expected) in [
        ("sub_1", "past_due", PastDue),
        ("sub_1", "active", Active),
        ("sub_2", "past_due", Active),
    ] {
        let core = Core::keeping(stored, TenantTier::Pro, Active).await;
        core.stripe.answers(READ, Answer::ok(pro(at_stripe)));
        core.receives(PAYMENT_FAILED).await.expect("finished");
        let case = format!("{stored} {at_stripe}");
        assert_eq!(
            core.plan().await,
            plan(stored, TenantTier::Pro, expected),
            "{case}"
        );
    }
}

/// A person whose payment is due is told, and so is one whose plan ends while
/// it still is. A payment that was made, a plan its person ended, and a plan
/// followed by another one are nothing to tell (zaru ITEM-2016).
#[tokio::test]
async fn a_person_is_told_of_a_payment_that_is_due_and_of_the_end_it_brings() {
    use PaymentNoticeKind::{Due, Ended};
    use SubscriptionStatus::{Active, PastDue};
    for (event, at_stripe, stored, held, told) in [
        (PAYMENT_FAILED, "past_due", Active, vec![], Some(Due)),
        (UPDATED, "past_due", Active, vec![], Some(Due)),
        (PAYMENT_FAILED, "active", Active, vec![], None),
        (DELETED, "canceled", PastDue, vec![], Some(Ended)),
        (DELETED, "canceled", Active, vec![], None),
        (DELETED, "canceled", PastDue, vec![business()], None),
    ] {
        let case = format!("{event} {at_stripe} {stored:?} {}", held.len());
        let core = Core::keeping("sub_1", TenantTier::Pro, stored).await;
        core.stripe
            .answers(READ, Answer::ok(pro(at_stripe)))
            .answers(LIST, Answer::ok(list(held)));
        core.receives(event).await.expect("finished");
        let told: Vec<_> = told.map(notice).into_iter().collect();
        assert_eq!(core.notices(), told, "{case}");
    }
}

/// A person who could not be told is told when the event comes again; the plan
/// is what it would be without the notice.
#[tokio::test]
async fn a_person_who_could_not_be_told_is_told_when_the_event_comes_again() {
    use PaymentNoticeKind::{Due, Ended};
    use SubscriptionStatus::{Active, Canceled, PastDue};
    use TenantTier::{Free, Pro};
    for (event, at_stripe, stored, kind, left) in [
        (PAYMENT_FAILED, "past_due", Active, Due, (Pro, PastDue)),
        (DELETED, "canceled", PastDue, Ended, (Free, Canceled)),
    ] {
        let core = Core::keeping("sub_1", Pro, stored).await;
        for _ in 0..2 {
            core.stripe
                .answers(READ, Answer::ok(pro(at_stripe)))
                .answers(LIST, Answer::ok(list(vec![])));
        }
        core.reached.notices_fail.store(true, SeqCst);
        assert!(core.receives(event).await.is_err(), "{event}");
        core.reached.notices_fail.store(false, SeqCst);
        core.receives(event).await.expect("finished");
        assert_eq!(core.notices(), [notice(kind)], "{event}");
        assert_eq!(core.plan().await, plan("sub_1", left.0, left.1), "{event}");
    }
}

/// While Stripe does not say what holds now, nothing is changed and the event
/// is not finished.
#[tokio::test]
async fn nothing_is_changed_while_stripe_does_not_answer() {
    use SubscriptionStatus::Active;
    let ended = || Answer::ok(pro("canceled"));
    for (read, listed) in [
        (Answer::fault(), Answer::ok(list(vec![]))),
        (ended().lost(), Answer::ok(list(vec![]))),
        (ended(), Answer::fault()),
        (
            ended(),
            Answer::refused(400, "invalid_request_error", "parameter_unknown"),
        ),
        (
            ended(),
            Answer::refused(401, "invalid_request_error", "api_key_expired"),
        ),
        (
            ended(),
            Answer::refused(429, "invalid_request_error", "rate_limit"),
        ),
    ] {
        let case = format!("{read:?} {listed:?}");
        let core = Core::keeping("sub_1", TenantTier::Pro, Active).await;
        core.stripe.answers(READ, read).answers(LIST, listed);
        assert!(core.receives(DELETED).await.is_err(), "{case}");
        let kept = plan("sub_1", TenantTier::Pro, Active);
        assert_eq!(core.plan().await, kept, "{case}");
        assert!(core.reached().is_empty(), "{case}");
    }
}

/// A customer Stripe no longer has holds nothing else, so the end of their
/// subscription is stored.
#[tokio::test]
async fn an_end_is_stored_when_stripe_no_longer_has_the_customer() {
    use SubscriptionStatus::{Active, Canceled};
    for status in [400, 404] {
        let core = Core::keeping("sub_1", TenantTier::Pro, Active).await;
        let gone = Answer::refused(status, "invalid_request_error", "resource_missing");
        core.stripe
            .answers(READ, Answer::ok(pro("canceled")))
            .answers(LIST, gone);

        core.receives(DELETED).await.expect("finished");

        let ended = plan("sub_1", TenantTier::Free, Canceled);
        assert_eq!(core.plan().await, ended, "{status}");
        let told = [(TENANT.to_string(), TenantTier::Free)];
        assert_eq!(core.reached(), told, "{status}");
    }
}

/// The stored customer is out of date, and the one the event names still holds
/// another subscription. The person keeps that plan, and the row names the
/// customer who holds it (aa ITEM-483).
#[tokio::test]
async fn what_is_left_is_asked_of_the_customer_the_event_names() {
    use SubscriptionStatus::Active;
    let core = Core::keeping("sub_1", TenantTier::Pro, Active).await;
    let named = json!({"customer": "cus_2"});
    core.stripe
        .answers(READ, Answer::ok(with(pro("canceled"), named.clone())))
        .answers(LIST, Answer::ok(list(vec![with(business(), named)])));

    core.receives(DELETED).await.expect("finished");

    let calls = core.stripe.received();
    let asked: Vec<_> = calls
        .iter()
        .filter(|call| call.call == LIST)
        .map(|call| call.sent["customer"].as_str())
        .collect();
    assert_eq!(asked, ["cus_2"]);
    let kept = plan("sub_2", TenantTier::Business, Active);
    assert_eq!(core.plan().await, kept);
    let row = core.row().await.expect("the row");
    assert_eq!(row.stripe_customer_id, "cus_2");
}

/// Stripe does not know the subscription of its own event: a key of another
/// account does that too. The plan is kept, operators are told, and the event
/// is not asked for again.
#[tokio::test]
async fn a_subscription_stripe_does_not_find_is_reported_and_the_plan_kept() {
    let active = SubscriptionStatus::Active;
    let core = Core::keeping("sub_1", TenantTier::Pro, active.clone()).await;
    let mut told = core.bus.subscribe();

    core.receives(DELETED).await.expect("finished");

    assert_eq!(core.plan().await, plan("sub_1", TenantTier::Pro, active));
    let event = tokio::time::timeout(std::time::Duration::from_millis(100), told.recv())
        .await
        .expect("operators are told")
        .expect("the bus is open");
    assert!(matches!(
        event,
        DomainEvent::Drift(DriftEvent::StripeSubscriptionMissing { .. })
    ));
}

/// An event that can never be stored is finished, or Stripe would send it for
/// days and then stop sending any.
#[tokio::test]
async fn an_event_that_can_never_be_stored_is_not_asked_for_again() {
    let untagged = vec![line("si_1", price("base", "none", "month", 2_900), 1)];
    for (event, at_stripe) in [
        (CREATED, subscription(vec![])),
        (CREATED, with(pro("active"), json!({"metadata": {}}))),
        (
            CHECKOUT,
            with(pro("active"), json!({"items": list(untagged)})),
        ),
        (CREATED, pro("incomplete")),
        (UPDATED, pro("active")),
    ] {
        let mut core = Core::keeping("sub_1", TenantTier::Free, SubscriptionStatus::None).await;
        core.rows = InMemoryBillingRepo::default();
        core.stripe.answers(READ, Answer::ok(at_stripe));
        core.receives(event).await.expect("finished");
        assert!(core.row().await.is_none(), "{event}");
        assert!(core.reached().is_empty(), "{event}");
    }
}

/// The bills events owe, in place of the queue.
#[derive(Default)]
struct Owed(Mutex<Vec<TeamId>>);

#[async_trait::async_trait]
impl TeamBillQueue for Owed {
    async fn claim(
        &self,
        _: &str,
        _: i64,
        _: std::time::Duration,
        _: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<Vec<PendingTeamBill>> {
        Ok(Vec::new())
    }
    async fn complete(&self, _: uuid::Uuid) -> anyhow::Result<()> {
        Ok(())
    }
    async fn retry_later(
        &self,
        _: uuid::Uuid,
        _: &str,
        _: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn owe(&self, team: &TeamId) -> anyhow::Result<()> {
        self.0.lock().unwrap().push(*team);
        Ok(())
    }
}

/// A team of seven has a Business plan of its own, which includes five seats.
/// A seat line that Stripe holds otherwise than the members make it, edited
/// in the dashboard or taken away, owes the bill that puts it back: by the
/// event itself, not only at the next join. A line that is as the members
/// make it owes nothing, and neither does a person's, who pays for the seats
/// they chose (aa ITEM-32).
#[tokio::test]
async fn a_seat_line_edited_at_stripe_owes_the_bill_that_puts_it_back() {
    use SubscriptionStatus::Active;
    let team = Team::provision("Acme".into(), "owner-1".into(), TenantTier::Business).unwrap();
    let members: Vec<_> = (1..=7)
        .map(|n| Membership::new_active(team.id, format!("kc-{n}"), MembershipRole::Member))
        .collect();
    let seats = |extra: Option<u64>| {
        let base = price("base", "business", "month", 9_900);
        let mut lines = vec![line("si_base", base, 1)];
        if let Some(quantity) = extra {
            let seat = price("seat", "business", "month", 1_500);
            lines.push(line("si_seat", seat, quantity));
        }
        subscription(lines)
    };
    let of_team = team.tenant_id.as_str();
    for (payer, extra, owes) in [
        (of_team, Some(2), false),
        (of_team, Some(4), true),
        (of_team, None, true),
        (TENANT, Some(4), false),
    ] {
        let case = format!("{payer} {extra:?}");
        let mut core = Core::keeping("sub_1", TenantTier::Business, Active).await;
        let mut row = core.row().await.expect("the row");
        row.tenant_id = TenantId::from_string(payer).unwrap();
        row.user_sub = None;
        core.rows = InMemoryBillingRepo::default();
        core.rows.insert(row);
        core.stripe.answers(READ, Answer::ok(seats(extra)));
        let teams = Teams(vec![team.clone()]);
        let memberships = Memberships(members.clone());
        let owed = Owed::default();
        let events = StripeEvents {
            stripe: &core.stripe.client,
            rows: &core.rows,
            teams: Some(&teams),
            memberships: Some(&memberships),
            bills: Some(&owed),
            event_bus: &core.bus,
            follows: &core.reached,
        };

        events.settle(UPDATED, "sub_1").await.expect("finished");

        let expected: Vec<TeamId> = owes.then_some(team.id).into_iter().collect();
        assert_eq!(*owed.0.lock().unwrap(), expected, "{case}");
    }
}

/// Whoever reads the log finds the subscription by its id.
#[test]
fn what_was_not_finished_names_the_subscription() {
    let unfinished = Unfinished::at("storing the tier")("no connection").of("sub_1");
    assert_eq!(
        unfinished.to_string(),
        "subscription sub_1: storing the tier: no connection"
    );
}

#[test]
fn an_event_says_which_subscription_to_read() {
    let subscription = json!({"id": "sub_1"});
    let invoice = json!({"parent": {"subscription_details": {"subscription": "sub_1"}}});
    for (event, payload, expected) in [
        (CHECKOUT, json!({"subscription": "sub_1"}), Some("sub_1")),
        (CHECKOUT, json!({"subscription": null}), None),
        (CREATED, subscription.clone(), Some("sub_1")),
        (UPDATED, subscription.clone(), Some("sub_1")),
        (DELETED, subscription.clone(), Some("sub_1")),
        (UPDATED, json!({"id": ""}), None),
        (PAYMENT_FAILED, invoice, Some("sub_1")),
        (
            PAYMENT_FAILED,
            json!({"subscription": "sub_1"}),
            Some("sub_1"),
        ),
        (PAYMENT_FAILED, json!({"customer": "cus_1"}), None),
        ("customer.created", json!({"id": "cus_1"}), None),
    ] {
        let named = subscription_of_event(event, &payload);
        assert_eq!(named, expected, "{event} {payload}");
    }
}

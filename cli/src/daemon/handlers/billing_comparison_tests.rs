// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! When a difference between core and Stripe counts, and what is said of it
//! (aegis-architecture ITEM-665).

use super::*;

use std::collections::VecDeque;
use std::sync::Mutex;

use aegis_orchestrator_core::domain::cluster_membership::{ClusterDutyName, DutyEpoch, DutyFence};
use metrics_exporter_prometheus::PrometheusBuilder;

use super::billing_comparison::{BillingComparison, INTERVAL};

const COMPARED_AT: &str = "aegis_billing_comparison_last_success_timestamp_seconds";
const REFUSED: &str = "aegis_billing_refused_payments_open";

/// One customer with seven seats of Business, and what Stripe says of them at
/// each reading, in order.
struct Told(Mutex<VecDeque<Result<AtStripe, String>>>);

impl Told {
    fn each(answers: Vec<Result<AtStripe, String>>) -> Arc<Self> {
        Arc::new(Self(Mutex::new(answers.into())))
    }

    fn left(&self) -> usize {
        self.0.lock().unwrap().len()
    }
}

#[async_trait]
impl PaymentBooks for Told {
    async fn kept(&self) -> Result<Vec<TenantSubscription>, String> {
        Ok(vec![row("u-12345678", "cus_1", Some("sub_1"))])
    }
    async fn at_stripe(&self) -> Result<AtStripe, String> {
        self.0.lock().unwrap().pop_front().expect("a reading")
    }
}

fn same() -> AtStripe {
    stripe(vec![("cus_1", held("sub_1"))])
}

fn other_seats() -> AtStripe {
    let side = Side {
        seats: 9,
        ..held("sub_1")
    };
    stripe(vec![("cus_1", side)])
}

fn other_plan() -> AtStripe {
    let side = Side {
        plan: "pro".to_string(),
        ..held("sub_1")
    };
    stripe(vec![("cus_1", side)])
}

fn tenure(epoch: i64) -> DutyFence {
    DutyFence::Leased {
        duty: ClusterDutyName::BILLING_COMPARISON,
        epoch: DutyEpoch(epoch),
    }
}

/// The value of `series` in a scrape.
fn figure(scrape: &str, series: &str) -> Option<f64> {
    scrape
        .lines()
        .find_map(|line| line.strip_prefix(series)?.trim().parse().ok())
}

fn differences_of(scrape: &str, kind: &str) -> Option<f64> {
    figure(
        scrape,
        &format!("aegis_billing_differences{{kind=\"{kind}\"}}"),
    )
}

/// An event may be on its way while the first reading is made, so a
/// difference is told once the next reading shows it too, and is gone with
/// the first that does not. Every kind has its figure, the ones at 0 too.
#[tokio::test(start_paused = true)]
async fn a_difference_counts_when_two_readings_running_show_it() {
    let recorder = PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let _recorder = metrics::set_default_local_recorder(&recorder);
    let mut second = other_seats();
    second.refusals.insert("cus_1".to_string(), refusal());
    let told = Told::each(vec![Ok(other_seats()), Ok(second), Ok(same())]);
    let comparison = BillingComparison::new(told);

    comparison.tick(DutyFence::Solo).await;
    let first = handle.render();
    assert_eq!(differences_of(&first, "seats"), None, "{first}");
    assert_eq!(figure(&first, COMPARED_AT), Some(0.0), "{first}");

    tokio::time::advance(INTERVAL).await;
    comparison.tick(DutyFence::Solo).await;
    let second = handle.render();
    assert_eq!(differences_of(&second, "seats"), Some(1.0), "{second}");
    for kind in [
        "not_kept",
        "second_subscription",
        "not_at_stripe",
        "plan",
        "state",
        "period_end",
        "cancelled",
    ] {
        assert_eq!(differences_of(&second, kind), Some(0.0), "{kind}: {second}");
    }
    assert_eq!(figure(&second, REFUSED), Some(1.0), "{second}");
    assert!(figure(&second, COMPARED_AT) > Some(0.0), "{second}");
    // Whom it concerns is on the operators' page, never in a metric.
    for name in ["cus_1", "sub_1", "u-12345678"] {
        assert!(!second.contains(name), "{name}: {second}");
    }

    tokio::time::advance(INTERVAL).await;
    comparison.tick(DutyFence::Solo).await;
    let third = handle.render();
    assert_eq!(differences_of(&third, "seats"), Some(0.0), "{third}");
    assert_eq!(figure(&third, REFUSED), Some(0.0), "{third}");
}

/// Another difference of the same customer is not the same one again.
#[tokio::test(start_paused = true)]
async fn two_readings_with_different_differences_tell_neither() {
    let recorder = PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let _recorder = metrics::set_default_local_recorder(&recorder);
    let comparison = BillingComparison::new(Told::each(vec![Ok(other_seats()), Ok(other_plan())]));

    comparison.tick(DutyFence::Solo).await;
    tokio::time::advance(INTERVAL).await;
    comparison.tick(DutyFence::Solo).await;

    let scrape = handle.render();
    assert_eq!(differences_of(&scrape, "seats"), Some(0.0), "{scrape}");
    assert_eq!(differences_of(&scrape, "plan"), Some(0.0), "{scrape}");
    assert!(figure(&scrape, COMPARED_AT) > Some(0.0), "{scrape}");
}

/// Stripe silent, or with more than is read, is no comparison: no figure
/// moves, the time of the last comparison included, so that its age tells.
#[tokio::test(start_paused = true)]
async fn a_reading_that_is_not_whole_changes_no_figure() {
    let recorder = PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let _recorder = metrics::set_default_local_recorder(&recorder);
    let more = AtStripe {
        cut_short: true,
        ..same()
    };
    let told = Told::each(vec![
        Err("no answer".to_string()),
        Ok(other_seats()),
        Ok(other_seats()),
        Err("no answer".to_string()),
        Ok(more),
    ]);
    let comparison = BillingComparison::new(told.clone());

    comparison.tick(DutyFence::Solo).await;
    let silent = handle.render();
    assert_eq!(differences_of(&silent, "not_at_stripe"), None, "{silent}");
    assert_eq!(figure(&silent, COMPARED_AT), Some(0.0), "{silent}");

    for _ in 0..2 {
        tokio::time::advance(INTERVAL).await;
        comparison.tick(DutyFence::Solo).await;
    }
    // A time of its own, which a comparison would replace.
    metrics::gauge!(COMPARED_AT).set(5.0);
    for _ in 0..2 {
        tokio::time::advance(INTERVAL).await;
        comparison.tick(DutyFence::Solo).await;
    }
    assert_eq!(told.left(), 0);
    let scrape = handle.render();
    assert_eq!(differences_of(&scrape, "seats"), Some(1.0), "{scrape}");
    assert_eq!(figure(&scrape, COMPARED_AT), Some(5.0), "{scrape}");
}

/// Where the two agree, Stripe is asked again after a day.
#[tokio::test(start_paused = true)]
async fn after_a_comparison_without_a_difference_it_rests_for_a_day() {
    let told = Told::each(vec![Ok(same()), Ok(same())]);
    let comparison = BillingComparison::new(told.clone());

    comparison.tick(DutyFence::Solo).await;
    for _ in 1..24 {
        tokio::time::advance(INTERVAL).await;
        comparison.tick(DutyFence::Solo).await;
    }
    assert_eq!(told.left(), 1, "asked again within the day");

    tokio::time::advance(INTERVAL).await;
    comparison.tick(DutyFence::Solo).await;
    assert_eq!(told.left(), 0, "not asked again after a day");
}

/// Between two tenures another member compared, so neither the rest nor what
/// was seen in the one before holds in the next.
#[tokio::test(start_paused = true)]
async fn a_member_that_gains_the_duty_again_starts_anew() {
    let recorder = PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let _recorder = metrics::set_default_local_recorder(&recorder);
    let told = Told::each(vec![Ok(same()), Ok(other_seats()), Ok(other_seats())]);
    let comparison = BillingComparison::new(told.clone());

    comparison.tick(tenure(1)).await;
    comparison.tick(tenure(3)).await;
    assert_eq!(told.left(), 1, "it rested in a new tenure");
    comparison.tick(tenure(5)).await;
    assert_eq!(told.left(), 0);

    let scrape = handle.render();
    assert_eq!(differences_of(&scrape, "seats"), Some(0.0), "{scrape}");
}

/// An installation without Stripe or without a database has nothing to
/// compare, and serves no figure whose age would tell of a fault.
#[test]
fn without_a_stripe_key_there_is_no_comparison() {
    let books = Books {
        kept: None,
        stripe: None,
    };
    assert!(comparison_over(books).is_none());
}

/// Read from the daemon's own source: the duty is a cluster duty, which one
/// member runs at a time (proved in core's duty runner).
#[test]
fn the_daemon_registers_the_comparison_as_a_cluster_duty() {
    let source = include_str!("../server.rs");
    let start = source
        .find("pub async fn start_daemon(")
        .expect("server.rs defines start_daemon");
    let body = &source[start..];
    let body = &body[..body.find("\n#[cfg(test)]").unwrap_or(body.len())];
    for wiring in [
        "customer_payments::comparison(",
        "ClusterDutyName::BILLING_COMPARISON",
    ] {
        assert_eq!(body.matches(wiring).count(), 1, "{wiring}");
    }
}

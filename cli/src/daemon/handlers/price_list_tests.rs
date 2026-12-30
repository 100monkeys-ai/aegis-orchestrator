// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! When the price list is read, and who gets which one.

use std::convert::Infallible;
use std::future::{pending, ready, Ready};
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::json;

use super::*;

const LONG: Duration = Duration::from_secs(3600);

/// A list that is new, kept and paused for an hour. A test names the time it
/// is about, mostly as zero: over at once.
const HOURS: Times = Times {
    fresh: LONG,
    kept: LONG,
    pause: LONG,
    reading: LONG,
    patience: LONG,
};

/// Counts how often the list is read.
#[derive(Default)]
struct Reads(Arc<AtomicUsize>);

impl Reads {
    fn count(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }

    fn give(&self, list: &str) -> impl FnOnce() -> Ready<Result<Value, String>> {
        self.answer(Ok(json!(list)))
    }

    fn fail(&self) -> impl FnOnce() -> Ready<Result<Value, String>> {
        self.answer(Err("refused".to_string()))
    }

    fn answer(
        &self,
        answer: Result<Value, String>,
    ) -> impl FnOnce() -> Ready<Result<Value, String>> {
        let reads = self.0.clone();
        move || {
            reads.fetch_add(1, Ordering::SeqCst);
            ready(answer)
        }
    }
}

async fn read_late(list: &str) -> Result<Value, String> {
    tokio::time::sleep(Duration::from_millis(200)).await;
    Ok(json!(list))
}

async fn never_read() -> Result<Value, String> {
    let answer: Infallible = pending().await;
    match answer {}
}

async fn broken() -> Result<Value, String> {
    panic!("the reading broke")
}

#[tokio::test]
async fn a_new_list_is_not_read_again() {
    let list = Arc::new(PriceList::new(HOURS));
    let reads = Reads::default();
    assert_eq!(list.get(reads.give("first")).await, Some(json!("first")));
    assert_eq!(list.get(reads.give("second")).await, Some(json!("first")));
    assert_eq!(reads.count(), 1);
}

#[tokio::test]
async fn an_older_list_is_read_again() {
    let list = Arc::new(PriceList::new(Times {
        fresh: Duration::ZERO,
        ..HOURS
    }));
    let reads = Reads::default();
    assert_eq!(list.get(reads.give("first")).await, Some(json!("first")));
    assert_eq!(list.get(reads.give("second")).await, Some(json!("second")));
}

#[tokio::test]
async fn all_who_come_at_once_wait_for_one_reading() {
    let list = Arc::new(PriceList::new(HOURS));
    let reads = Arc::new(AtomicUsize::new(0));
    let asked = (0..50).map(|_| {
        let reads = reads.clone();
        list.get(move || {
            reads.fetch_add(1, Ordering::SeqCst);
            read_late("first")
        })
    });
    let given = futures::future::join_all(asked).await;
    assert!(given.iter().all(|list| *list == Some(json!("first"))));
    assert_eq!(reads.load(Ordering::SeqCst), 1);
}

/// Neither the one who asked nor those who come after are kept waiting when
/// there is a list to give.
#[tokio::test]
async fn while_a_reading_takes_long_the_last_list_is_given() {
    let list = Arc::new(PriceList::new(Times {
        fresh: Duration::ZERO,
        patience: Duration::from_millis(20),
        ..HOURS
    }));
    let reads = Reads::default();
    list.get(reads.give("first")).await;
    assert_eq!(list.get(never_read).await, Some(json!("first")));
    assert_eq!(list.get(reads.give("second")).await, Some(json!("first")));
    assert_eq!(reads.count(), 1);
}

#[tokio::test]
async fn after_a_failure_the_last_list_is_given_and_the_next_reading_waits() {
    let list = Arc::new(PriceList::new(Times {
        fresh: Duration::ZERO,
        ..HOURS
    }));
    let reads = Reads::default();
    list.get(reads.give("first")).await;
    assert_eq!(list.get(reads.fail()).await, Some(json!("first")));
    assert_eq!(list.get(reads.give("second")).await, Some(json!("first")));
    assert_eq!(reads.count(), 2);
}

#[tokio::test]
async fn without_a_list_the_next_reading_waits_too() {
    let list = Arc::new(PriceList::new(HOURS));
    let reads = Reads::default();
    assert_eq!(list.get(reads.fail()).await, None);
    assert_eq!(list.get(reads.give("first")).await, None);
    assert_eq!(reads.count(), 1);
}

#[tokio::test]
async fn after_the_pause_the_list_is_read_again() {
    let list = Arc::new(PriceList::new(Times {
        pause: Duration::ZERO,
        ..HOURS
    }));
    let reads = Reads::default();
    assert_eq!(list.get(reads.fail()).await, None);
    assert_eq!(list.get(reads.give("first")).await, Some(json!("first")));
}

#[tokio::test]
async fn a_list_that_is_too_old_is_not_given() {
    let list = Arc::new(PriceList::new(Times {
        fresh: Duration::ZERO,
        kept: Duration::from_millis(500),
        ..HOURS
    }));
    let reads = Reads::default();
    assert_eq!(list.get(reads.give("first")).await, Some(json!("first")));
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(list.get(reads.fail()).await, None);
}

#[tokio::test]
async fn a_reading_has_an_end() {
    let list = Arc::new(PriceList::new(Times {
        pause: Duration::ZERO,
        reading: Duration::from_millis(20),
        ..HOURS
    }));
    let reads = Reads::default();
    assert_eq!(list.get(never_read).await, None);
    assert_eq!(list.get(reads.give("first")).await, Some(json!("first")));
}

#[tokio::test]
async fn a_reading_goes_on_when_the_one_who_asked_is_gone() {
    let list = Arc::new(PriceList::new(HOURS));
    let gone = list.get(|| read_late("first"));
    let gone = tokio::time::timeout(Duration::from_millis(20), gone).await;
    assert!(gone.is_err(), "the caller left before the answer");
    let reads = Reads::default();
    assert_eq!(list.get(reads.give("second")).await, Some(json!("first")));
    assert_eq!(reads.count(), 0);
}

#[tokio::test]
async fn a_reading_that_breaks_is_a_failure() {
    let list = Arc::new(PriceList::new(Times {
        pause: Duration::ZERO,
        ..HOURS
    }));
    let reads = Reads::default();
    assert_eq!(list.get(broken).await, None);
    assert_eq!(list.get(reads.give("first")).await, Some(json!("first")));
}

/// Stripe gives an account at least 10,000 reads a month. Four servers read
/// the list, with six requests each time.
#[test]
fn a_month_of_readings_stays_within_what_stripe_gives() {
    let month = Duration::from_secs(30 * 24 * 3600);
    let readings = month.as_secs() / Times::default().fresh.as_secs();
    assert!(readings * 6 * 4 < 10_000, "{readings} readings a month");
}

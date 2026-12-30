// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
use std::sync::{mpsc, Arc};
use std::time::Duration;

use super::{NotDone, Places};

const SOON: Duration = Duration::from_millis(50);
const LATER: Duration = Duration::from_secs(20);

/// Work of `tenant` that has begun and ends when the sender sends or is dropped.
async fn begun(places: &Arc<Places>, tenant: &'static str) -> mpsc::Sender<()> {
    let (end, ended) = mpsc::channel::<()>();
    let (begin, begins) = tokio::sync::oneshot::channel();
    let places = places.clone();
    let caller = tokio::spawn(async move {
        let work = move || {
            let _ = begin.send(());
            let _ = ended.recv();
        };
        places.run(tenant, LATER, work).await
    });
    begins.await.expect("the work begins");
    // Its caller goes away; the work stays.
    caller.abort();
    end
}

#[tokio::test]
async fn a_tenant_has_one_place_until_its_work_ends_and_others_are_served() {
    let places = Arc::new(Places::new(2));
    let end = begun(&places, "t-a").await;
    assert_eq!(places.run("t-a", SOON, || 1).await, Err(NotDone::Busy));
    assert_eq!(places.run("t-b", LATER, || 2).await, Ok(2));
    end.send(()).unwrap();
    assert_eq!(places.run("t-a", LATER, || 3).await, Ok(3));
}

#[tokio::test]
async fn only_so_many_run_at_once_on_a_server() {
    let places = Arc::new(Places::new(2));
    let _a = begun(&places, "t-a").await;
    let end = begun(&places, "t-b").await;
    assert_eq!(places.run("t-c", SOON, || 1).await, Err(NotDone::Busy));
    end.send(()).unwrap();
    assert_eq!(places.run("t-c", LATER, || 2).await, Ok(2));
}

/// The serving thread goes on while the work holds its own.
#[tokio::test]
async fn the_work_does_not_run_on_the_callers_thread() {
    let here = std::thread::current().id();
    let places = Places::new(1);
    let there = places
        .run("t-a", LATER, || std::thread::current().id())
        .await;
    assert_ne!(there, Ok(here));
}

#[tokio::test]
async fn work_that_breaks_off_gives_its_place_back() {
    let places = Places::new(1);
    let broken = places.run::<(), _>("t-a", LATER, || panic!("broken")).await;
    assert_eq!(broken, Err(NotDone::BrokeOff));
    assert_eq!(places.run("t-a", LATER, || 1).await, Ok(1));
}

#[tokio::test]
async fn a_tenant_that_has_nothing_running_is_not_kept() {
    let places = Places::new(1);
    for tenant in ["t-a", "t-b", "t-c"] {
        places.run(tenant, LATER, || ()).await.unwrap();
    }
    assert_eq!(places.of_tenant.lock().len(), 1);
}

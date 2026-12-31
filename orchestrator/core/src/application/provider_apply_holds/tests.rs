// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! One apply at a time on a provider's server (ADR-157 E3).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use uuid::Uuid;

use super::{
    one_at_a_time, ApplyName, InMemoryProviderApplyHolds, ProviderApplyHolds, Taken, Timing,
};
use crate::domain::shared_kernel::TenantId;

const QUICK: Timing = Timing {
    wait: Duration::from_millis(60),
    again: Duration::from_millis(10),
    lease: Duration::from_millis(400),
    renew: Duration::from_millis(20),
};

fn tenant() -> TenantId {
    TenantId::new("t-465fa94f-36a6-464b-b82d-88f2bc07b03e").unwrap()
}

fn named(state: &str, version: i32) -> ApplyName {
    ApplyName {
        id: Uuid::new_v4(),
        state: state.into(),
        version,
    }
}

async fn applies(ran: Arc<AtomicBool>) -> Value {
    ran.store(true, Ordering::SeqCst);
    json!({ "changed": 1, "failed": 0 })
}

#[tokio::test]
async fn a_second_apply_on_a_server_changes_nothing_and_names_the_first() {
    let holds = InMemoryProviderApplyHolds::default();
    let first = named("edge-lb", 4);
    let lease = Duration::from_secs(30);
    assert_eq!(
        holds
            .take(&tenant(), "cloudflare", &first, lease)
            .await
            .unwrap(),
        Taken::Yes
    );
    let ran = Arc::new(AtomicBool::new(false));

    let report = one_at_a_time(
        &holds,
        &tenant(),
        "cloudflare",
        &named("dns", 2),
        QUICK,
        applies(ran.clone()),
    )
    .await;

    assert!(!ran.load(Ordering::SeqCst), "nothing was sent: {report}");
    assert_eq!(report["changed"], 0, "{report}");
    assert_eq!(report["failed"], 1, "{report}");
    assert_eq!(report["name"], "dns", "{report}");
    assert_eq!(
        report["busy"],
        json!({ "id": first.id, "state": "edge-lb", "version": 4 })
    );
    let words = report["resources"][0]["diff"].as_str().unwrap();
    assert!(words.contains("edge-lb version 4"), "{words}");
    assert!(words.contains("nothing was changed"), "{words}");
}

#[tokio::test]
async fn another_server_and_another_workspace_are_not_held() {
    let holds = InMemoryProviderApplyHolds::default();
    let lease = Duration::from_secs(30);
    let first = named("edge-lb", 4);
    holds
        .take(&tenant(), "cloudflare", &first, lease)
        .await
        .unwrap();
    let other = TenantId::new("t-0b9b7c3e-5a53-4b57-8f0f-6f1f3e6f2a11").unwrap();
    for (tenant, server) in [(tenant(), "github"), (other, "cloudflare")] {
        let ran = Arc::new(AtomicBool::new(false));
        let name = named("dns", 2);
        let work = applies(ran.clone());
        let report = one_at_a_time(&holds, &tenant, server, &name, QUICK, work).await;
        assert!(ran.load(Ordering::SeqCst), "{report}");
        assert_eq!(report["failed"], 0, "{report}");
    }
}

#[tokio::test]
async fn an_apply_lets_go_when_it_is_done() {
    let holds = InMemoryProviderApplyHolds::default();
    for version in [1, 2] {
        let ran = Arc::new(AtomicBool::new(false));
        let name = named("dns", version);
        let work = applies(ran.clone());
        one_at_a_time(&holds, &tenant(), "cloudflare", &name, QUICK, work).await;
        assert!(ran.load(Ordering::SeqCst), "version {version} ran");
    }
}

/// A member that is gone renews nothing, so its hold ends by itself.
#[tokio::test]
async fn the_hold_of_a_member_that_is_gone_ends_by_itself() {
    let holds = InMemoryProviderApplyHolds::default();
    let gone = named("edge-lb", 4);
    holds
        .take(&tenant(), "cloudflare", &gone, Duration::from_millis(20))
        .await
        .unwrap();
    let ran = Arc::new(AtomicBool::new(false));

    let name = named("dns", 2);
    let work = applies(ran.clone());
    let report = one_at_a_time(&holds, &tenant(), "cloudflare", &name, QUICK, work).await;

    assert!(ran.load(Ordering::SeqCst), "{report}");
}

/// An apply that takes longer than the lease keeps its hold.
#[tokio::test]
async fn a_long_apply_keeps_its_hold() {
    let holds = Arc::new(InMemoryProviderApplyHolds::default());
    let long = {
        let holds = holds.clone();
        tokio::spawn(async move {
            let work = async {
                tokio::time::sleep(Duration::from_millis(900)).await;
                json!({ "changed": 1, "failed": 0 })
            };
            let name = named("edge-lb", 4);
            one_at_a_time(&*holds, &tenant(), "cloudflare", &name, QUICK, work).await
        })
    };
    tokio::time::sleep(Duration::from_millis(600)).await;
    let ran = Arc::new(AtomicBool::new(false));

    let name = named("dns", 2);
    let work = applies(ran.clone());
    let second = one_at_a_time(&*holds, &tenant(), "cloudflare", &name, QUICK, work).await;

    assert!(!ran.load(Ordering::SeqCst), "{second}");
    assert_eq!(second["busy"]["state"], "edge-lb", "{second}");
    assert_eq!(long.await.unwrap()["changed"], 1);
}

/// An apply that lost its hold sends nothing more: another may have begun.
#[tokio::test]
async fn an_apply_that_lost_its_hold_stops_and_says_so() {
    let holds = InMemoryProviderApplyHolds::default();
    let name = named("dns", 2);
    let sent_after = Arc::new(AtomicBool::new(false));
    let work = {
        let sent_after = sent_after.clone();
        let (holds, id) = (&holds, name.id);
        async move {
            holds.release(&tenant(), "cloudflare", id).await.unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
            sent_after.store(true, Ordering::SeqCst);
            json!({ "changed": 1, "failed": 0 })
        }
    };

    let report = one_at_a_time(&holds, &tenant(), "cloudflare", &name, QUICK, work).await;

    assert!(!sent_after.load(Ordering::SeqCst), "{report}");
    assert_eq!(report["failed"], 1, "{report}");
    let words = report["resources"][0]["diff"].as_str().unwrap();
    assert!(words.contains("plan again"), "{words}");
}

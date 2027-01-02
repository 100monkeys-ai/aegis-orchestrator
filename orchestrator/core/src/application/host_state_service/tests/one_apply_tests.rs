// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! One apply at a time on a host (ADR-157 E3): an apply gives the host its
//! name, and an apply that a host was too busy for says which one it was.

use super::*;

const TENANT: &str = "t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d";
const FIRST: &str = "3f0c1a52-6f5e-4c39-9d0e-0b8f5a3f7f11";

fn motd(target: &str) -> String {
    state_with(
        target,
        "\n    - { id: motd, kind: file, path: /etc/motd, content: hi }",
    )
}

fn busy_with(name: Value) -> Value {
    serde_json::json!({
        "check": false, "changed": 0, "failed": 1, "busy": name,
        "resources": [{ "id": "host", "kind": "host", "status": "failed", "diff": "words" }],
    })
}

#[tokio::test]
async fn an_apply_gives_the_host_its_name_and_a_plan_gives_none() {
    let tenant = TenantId::new(TENANT).unwrap();
    let w = world();
    let host = hub_edge(&tenant, &[]);
    w.edges.upsert(&host).await.unwrap();
    let (guard, sent) = fake_hub(&w, host.node_id, all_in_place);
    let target = format!("{{ Node: {} }}", host.node_id);
    w.service
        .register(&tenant, &motd(&target), "user-1")
        .await
        .unwrap();
    let store = Arc::new(InMemoryHostApplyStore::default());
    let me = member(&w, node(9), node(900), &store);

    me.run(&tenant, "motd", true, &principal()).await.unwrap();
    let run = me.run(&tenant, "motd", false, &principal()).await.unwrap();

    drop(guard);
    let sent = sent.await.unwrap();
    assert!(
        sent[0].1["state"].get("apply").is_none(),
        "a plan holds nothing"
    );
    assert_eq!(
        sent[1].1["state"]["apply"],
        serde_json::json!({ "id": run.apply_id, "state": "motd", "version": 1 })
    );
}

#[tokio::test]
async fn an_apply_a_host_was_too_busy_for_names_the_one_it_waited_for() {
    let tenant = TenantId::new(TENANT).unwrap();
    let w = world();
    let host = hub_edge(&tenant, &[]);
    w.edges.upsert(&host).await.unwrap();
    let (guard, sent) = fake_hub(&w, host.node_id, |_, _| {
        busy_with(serde_json::json!({ "id": FIRST, "state": "web", "version": 7 }))
    });
    let target = format!("{{ Node: {} }}", host.node_id);
    w.service
        .register(&tenant, &motd(&target), "user-1")
        .await
        .unwrap();
    let store = Arc::new(InMemoryHostApplyStore::default());

    let run = member(&w, node(9), node(900), &store)
        .run(&tenant, "motd", false, &principal())
        .await
        .unwrap();

    drop(guard);
    sent.await.unwrap();
    assert_eq!(run.failed_hosts, 1, "{run:?}");
    assert_eq!(
        run.hosts[0].error.as_deref(),
        Some(
            "this host is still working on another apply, web version 7 \
             (3f0c1a52-6f5e-4c39-9d0e-0b8f5a3f7f11); nothing was changed"
        )
    );
    assert_eq!(run.hosts[0].applied_version, None);
}

#[test]
fn only_a_well_formed_name_is_told() {
    let run = HostRun {
        error: Some("a resource failed".into()),
        report: Some(busy_with(serde_json::json!({
            "id": "no id", "state": "web; more words", "version": "seven",
        }))),
        ..HostRun::default()
    };
    assert_eq!(
        one_apply::told(run).error.as_deref(),
        Some("this host is still working on another apply; nothing was changed")
    );
}

#[test]
fn an_answer_that_names_no_other_apply_is_left_as_it_is() {
    let run = HostRun {
        error: Some("a resource failed".into()),
        report: Some(serde_json::json!({ "changed": 0, "failed": 1 })),
        ..HostRun::default()
    };
    assert_eq!(
        one_apply::told(run).error.as_deref(),
        Some("a resource failed")
    );
}

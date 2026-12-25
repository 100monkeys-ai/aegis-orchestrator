// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The hosts an apply's card names, and an apply that keeps to them on a node
//! that splits its applies by host.

use super::*;
use crate::domain::tool_approval::SUMMARY_ARGUMENT_CHARS;

const TENANT: &str = "t-465fa94f-36a6-464b-b82d-88f2bc07b03e";

fn tenant() -> TenantId {
    TenantId::new(TENANT).unwrap()
}

async fn card_of(w: &World) -> ApplyCard {
    let state = w.service.get(&tenant(), "motd").await.unwrap();
    let spec = &state.manifest.spec;
    w.service.apply_card(&tenant(), spec).await.unwrap()
}

/// The edge `id` is enrolled again, later than anything done so far.
fn enroll_again(w: &World, id: NodeId) {
    for edge in w.edges.0.lock().iter_mut().filter(|e| e.node_id == id) {
        edge.enrolled_at = chrono::Utc::now() + chrono::Duration::seconds(60);
    }
}

/// A spoke on a hub of the tenant, and the state `motd` saved for it.
async fn spoke_and_state(w: &World) -> (NodeId, Spoke) {
    let hub = hub_edge(&tenant(), &[crate::domain::edge_spoke::SSH_HUB_CAPABILITY]);
    w.edges.upsert(&hub).await.unwrap();
    let spoke = register_spoke_named(w, &tenant(), hub.node_id, "named").await;
    let key = [("private_key".to_string(), KEY_MARKER.to_string())].into();
    w.service
        .put_secret(&tenant(), "ssh/appliance-1", key)
        .await
        .unwrap();
    let saved = manifest("{ Selector: { tags: [ { Has: appliance } ] } }");
    w.service
        .register(&tenant(), &saved, "user-1")
        .await
        .unwrap();
    (hub.node_id, spoke)
}

#[tokio::test]
async fn a_split_apply_opens_no_row_for_a_host_the_card_did_not_name() {
    let w = world();
    let first = hub_edge(&tenant(), &[]);
    w.edges.upsert(&first).await.unwrap();
    let (guard_a, sent_a) = fake_hub(&w, first.node_id, all_in_place);
    let saved = manifest("All");
    w.service
        .register(&tenant(), &saved, "user-1")
        .await
        .unwrap();
    let card = card_of(&w).await;

    let second = hub_edge(&tenant(), &[]);
    w.edges.upsert(&second).await.unwrap();
    let (guard_b, sent_b) = fake_hub(&w, second.node_id, all_in_place);
    let store = Arc::new(InMemoryHostApplyStore::default());
    let run = member(&w, node(9), node(900), &store)
        .run_on(
            &tenant(),
            "motd",
            false,
            &principal(),
            None,
            Some(&card.approved),
        )
        .await
        .unwrap();

    drop((guard_a, guard_b));
    assert_eq!(sent_a.await.unwrap().len(), 1);
    assert!(sent_b.await.unwrap().is_empty());
    assert_eq!(run.hosts.len(), 1, "{run:?}");
    assert_eq!(run.skipped[0].0, second.node_id.to_string(), "{run:?}");
    let approved = store
        .approvals(&tenant(), "motd", run.version)
        .await
        .unwrap();
    assert_eq!(approved.len(), 1, "{approved:?}");
    assert_eq!(approved[0].0, first.node_id.to_string());
}

/// A host on the card may be reached through a spoke the card named, when
/// its own edge is away by then; never through one registered since.
#[tokio::test]
async fn a_spoke_counts_when_the_card_named_it() {
    let w = world();
    let hub = hub_edge(&tenant(), &[crate::domain::edge_spoke::SSH_HUB_CAPABILITY]);
    w.edges.upsert(&hub).await.unwrap();
    let (guard, sent) = fake_hub(&w, hub.node_id, all_in_place);
    let named = register_spoke_named(&w, &tenant(), hub.node_id, "named").await;
    let key = [("private_key".to_string(), KEY_MARKER.to_string())].into();
    w.service
        .put_secret(&tenant(), "ssh/appliance-1", key)
        .await
        .unwrap();
    let saved = manifest("{ Selector: { tags: [ { Has: appliance } ] } }");
    w.service
        .register(&tenant(), &saved, "user-1")
        .await
        .unwrap();
    let card = card_of(&w).await;
    assert!(card.hosts.contains(&named.id.to_string()), "{}", card.hosts);
    assert!(!card.hosts.contains(KEY_MARKER));

    let later = register_spoke_named(&w, &tenant(), hub.node_id, "later").await;
    let approved = Some(card.approved.as_slice());
    let run = w
        .service
        .run_on(&tenant(), "motd", false, &principal(), None, approved)
        .await
        .unwrap();

    drop(guard);
    let sent = sent.await.unwrap();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].1["spoke"]["name"], "named");
    assert_eq!(run.skipped[0].0, later.id.to_string(), "{run:?}");
}

/// A host handed to another member waits for it; its edge may be enrolled
/// again meanwhile.
#[tokio::test]
async fn a_handed_host_enrolled_again_since_gets_nothing() {
    let w = world();
    let host = hub_edge(&tenant(), &[]);
    w.edges.upsert(&host).await.unwrap();
    let (guard, sent) = fake_hub(&w, host.node_id, all_in_place);
    let saved = manifest("All");
    w.service
        .register(&tenant(), &saved, "user-1")
        .await
        .unwrap();
    let store = Arc::new(InMemoryHostApplyStore::default());
    let me = member(&w, node(9), node(900), &store);
    let id = host.node_id.to_string();
    let row = HostApply::new(
        apply_id(&tenant(), "motd", 1, None),
        id.clone(),
        tenant(),
        "motd".into(),
        1,
        node(9),
        "user-1".into(),
    );
    store.open(&row, None).await.unwrap();
    enroll_again(&w, host.node_id);

    assert_eq!(me.drain_handoffs().await.unwrap(), 1);

    drop(guard);
    assert!(sent.await.unwrap().is_empty());
    let done = store.get(row.apply_id, &id).await.unwrap().unwrap();
    assert_eq!(done.status, HostApplyStatus::Failed);
    let said = done.error.unwrap();
    assert!(said.contains("enrolled again"), "{said}");
}

/// A spoke's hub is sent the state and the spoke's key: enrolled again, it may
/// be another machine.
#[tokio::test]
async fn a_spoke_whose_hub_was_enrolled_again_gets_nothing() {
    let w = world();
    let (hub, spoke) = spoke_and_state(&w).await;
    let (guard, sent) = fake_hub(&w, hub, all_in_place);
    let card = card_of(&w).await;

    enroll_again(&w, hub);
    let approved = Some(card.approved.as_slice());
    let refused = w
        .service
        .run_on(&tenant(), "motd", false, &principal(), None, approved)
        .await
        .expect_err("the hub is not the one on the card");

    drop(guard);
    assert!(sent.await.unwrap().is_empty());
    assert!(matches!(refused, HostStateError::NotApproved(_)));
    let said = refused.to_string();
    assert!(said.contains(&spoke.id.to_string()), "{said}");
    assert!(said.contains("its hub"), "{said}");
}

#[tokio::test]
async fn a_handed_spoke_whose_hub_was_enrolled_again_gets_nothing() {
    let w = world();
    let (hub, spoke) = spoke_and_state(&w).await;
    let (guard, sent) = fake_hub(&w, hub, all_in_place);
    let store = Arc::new(InMemoryHostApplyStore::default());
    let me = member(&w, node(9), node(900), &store);
    let id = spoke.id.to_string();
    let row = HostApply::new(
        apply_id(&tenant(), "motd", 1, None),
        id.clone(),
        tenant(),
        "motd".into(),
        1,
        node(9),
        "user-1".into(),
    );
    store.open(&row, None).await.unwrap();
    enroll_again(&w, hub);

    assert_eq!(me.drain_handoffs().await.unwrap(), 1);

    drop(guard);
    assert!(sent.await.unwrap().is_empty());
    let done = store.get(row.apply_id, &id).await.unwrap().unwrap();
    assert_eq!(done.status, HostApplyStatus::Failed);
    let said = done.error.unwrap();
    assert!(said.contains("enrolled again"), "{said}");
}

/// The gate cuts a long text without a word, so the card fits it and counts
/// what it leaves out.
#[tokio::test]
async fn a_card_counts_the_hosts_it_does_not_show() {
    let w = world();
    for i in 0..40 {
        let mut host = hub_edge(&tenant(), &[]);
        host.display_name = match i {
            0 => "x".repeat(3_000),
            _ => format!("web-{i}"),
        };
        w.edges.upsert(&host).await.unwrap();
    }
    w.service
        .register(&tenant(), &manifest("All"), "user-1")
        .await
        .unwrap();
    let card = card_of(&w).await;
    assert!(card.hosts.chars().count() <= SUMMARY_ARGUMENT_CHARS);
    let lines: Vec<&str> = card.hosts.lines().collect();
    let shown = lines.len() - 1;
    assert!((5..40).contains(&shown), "{shown}");
    let left = 40 - shown;
    assert_eq!(lines[0], format!("40 hosts, {left} of them not shown here"));
    assert_eq!(card.approved.len(), 40);
}

/// A name is whatever its owner wrote, and cannot add a line to the card.
#[tokio::test]
async fn a_hosts_name_stays_on_its_line() {
    let w = world();
    let mut host = hub_edge(&tenant(), &[]);
    host.display_name = "web\nother (0)".into();
    w.edges.upsert(&host).await.unwrap();
    let saved = manifest("All");
    w.service
        .register(&tenant(), &saved, "user-1")
        .await
        .unwrap();
    let card = card_of(&w).await;
    let lines: Vec<&str> = card.hosts.lines().collect();
    assert_eq!(lines.len(), 2, "{}", card.hosts);
    assert_eq!(lines[0], "1 host");
    assert!(lines[1].starts_with("web other (0) ("), "{}", card.hosts);
}

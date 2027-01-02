// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! An approved apply whose member was replaced, taken up by another: each
//! host is told from its row, and none is sent the apply twice.

use super::*;
use crate::application::host_apply_handoff::{approved_apply_id, LOST};

const APPROVAL: uuid::Uuid = uuid::Uuid::from_u128(373);

fn tenant() -> TenantId {
    TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap()
}

/// What the approved apply of a member now gone recorded for `host`: a row
/// for `executor`, its hosts B, C and A in target order.
async fn recorded(p: &Platform, host: NodeId, executor: NodeId) {
    let [a, b, c] = p.hosts;
    let mut row = HostApply::new(
        approved_apply_id(APPROVAL),
        host.to_string(),
        tenant(),
        "motd".into(),
        1,
        executor,
        "user-1".into(),
    );
    row.planned = [b, c, a].iter().map(|h| h.to_string()).collect();
    p.store.open_once(&row).await.unwrap();
}

/// `host`'s row taken by `executor`, for `lease` from now.
async fn under_way(p: &Platform, host: NodeId, executor: NodeId, lease: chrono::Duration) {
    recorded(p, host, executor).await;
    let until = chrono::Utc::now() + lease;
    let id = approved_apply_id(APPROVAL);
    let taken = p.store.claim(id, &host.to_string(), executor, until).await;
    assert!(taken.unwrap());
}

/// `host` applied by `executor`.
async fn applied(p: &Platform, host: NodeId, executor: NodeId) {
    under_way(p, host, executor, chrono::Duration::seconds(60)).await;
    let report = Some(serde_json::json!({ "changed": 1 }));
    let id = approved_apply_id(APPROVAL);
    p.store
        .finish(id, &host.to_string(), true, report, None)
        .await
        .unwrap();
}

/// `member` takes the apply up; the run it tells, and why it did not go on.
async fn taken_up(
    member: &HostStateService,
    card: Option<&[ApprovedHost]>,
) -> (HostStateRun, Option<String>) {
    let taken = member
        .take_up(&tenant(), &principal(), APPROVAL, card, None)
        .await;
    the_run(taken.unwrap())
}

fn the_run(taken: TakenUp) -> (HostStateRun, Option<String>) {
    match taken {
        TakenUp::Run { run, stopped } => (*run, stopped),
        other => panic!("the apply was recorded: {other:?}"),
    }
}

type Edge = (
    crate::infrastructure::edge::EdgeConnectionGuard,
    tokio::task::JoinHandle<usize>,
);

fn answering(p: &Platform, hosts: &[NodeId]) -> Vec<Edge> {
    let edge = |h: &NodeId| edge_answering(&p.w.registry, *h, 0);
    hosts.iter().map(edge).collect()
}

/// How many applies each edge was sent.
async fn sent(edges: Vec<Edge>) -> Vec<usize> {
    let mut out = Vec::new();
    for (guard, task) in edges {
        drop(guard);
        out.push(task.await.unwrap());
    }
    out
}

#[tokio::test]
async fn a_member_that_died_between_the_send_and_the_outcome_has_its_host_reported_unknown() {
    let p = platform(&tenant()).await;
    let [a, b, c] = p.hosts;
    let [gone, _, on_c] = p.members;
    let edges = answering(&p, &[a, b, c]);
    under_way(&p, b, gone, chrono::Duration::seconds(-1)).await;

    let (run, _) = taken_up(&member(&p.w, on_c, c, &p.store), None).await;

    assert_eq!(run.failed_hosts, 1, "{run:?}");
    assert_eq!(run.hosts[0].node_id, b.to_string());
    assert_eq!(run.hosts[0].error.as_deref(), Some(LOST));
    assert_eq!(run.skipped.len(), 2, "C and A are named: {run:?}");
    assert_eq!(sent(edges).await, vec![0, 0, 0], "nothing is sent again");
}

#[tokio::test]
async fn a_host_a_peer_is_applying_is_waited_for_and_the_rest_is_not_sent_again() {
    let p = platform(&tenant()).await;
    let [a, b, c] = p.hosts;
    let [gone, on_b, on_c] = p.members;
    let edges = answering(&p, &[a, b, c]);
    applied(&p, b, gone).await;
    applied(&p, c, gone).await;
    // The gone member's own host, handed to the member on C.
    recorded(&p, a, on_c).await;
    let peer = draining(member(&p.w, on_c, c, &p.store));

    let (run, stopped) = taken_up(&member(&p.w, on_b, b, &p.store), None).await;

    peer.abort();
    assert_eq!((run.failed_hosts, run.hosts.len()), (0, 3), "{run:?}");
    assert_eq!(stopped, None);
    assert!(run.hosts.iter().all(|h| h.applied_version == Some(1)));
    assert_eq!(sent(edges).await, vec![1, 0, 0], "A once, by the peer");
}

#[tokio::test]
async fn two_members_that_take_one_apply_up_at_once_send_each_host_once() {
    let p = platform(&tenant()).await;
    let [a, b, c] = p.hosts;
    let [gone, on_b, on_c] = p.members;
    let edges = answering(&p, &[a, b, c]);
    applied(&p, b, gone).await;
    let one = member(&p.w, on_b, b, &p.store);
    let two = member(&p.w, on_c, c, &p.store);
    let duties = [draining(one.clone()), draining(two.clone())];

    let told = tokio::join!(taken_up(&one, None), taken_up(&two, None));

    for duty in duties {
        duty.abort();
    }
    for (run, stopped) in [told.0, told.1] {
        assert_eq!((run.failed_hosts, run.hosts.len()), (0, 3), "{run:?}");
        assert_eq!(stopped, None);
    }
    assert_eq!(sent(edges).await, vec![1, 0, 1], "A and C once, B never");
}

#[tokio::test]
async fn a_host_said_to_be_under_way_that_never_ends_ends_as_unknown() {
    let p = platform(&tenant()).await;
    let [_, b, c] = p.hosts;
    let [gone, _, on_c] = p.members;
    under_way(&p, b, gone, chrono::Duration::milliseconds(200)).await;
    let taker = member(&p.w, on_c, c, &p.store);
    let duty = draining(taker.clone());

    let told = tokio::time::timeout(Duration::from_secs(10), taken_up(&taker, None)).await;

    duty.abort();
    let (run, _) = told.expect("the wait ends");
    assert_eq!(run.failed_hosts, 1, "{run:?}");
    assert_eq!(run.hosts[0].error.as_deref(), Some(LOST));
}

#[tokio::test]
async fn an_apply_that_every_host_recorded_needs_no_host_to_answer() {
    let p = platform(&tenant()).await;
    let [a, b, c] = p.hosts;
    let [gone, _, on_c] = p.members;
    for host in [b, c, a] {
        applied(&p, host, gone).await;
    }

    // No edge is connected: the relays were replaced too.
    let (run, stopped) = taken_up(&member(&p.w, on_c, c, &p.store), None).await;

    assert_eq!((run.failed_hosts, run.hosts.len()), (0, 3), "{run:?}");
    assert!(run.skipped.is_empty(), "{run:?}");
    assert_eq!(stopped, None);
}

#[tokio::test]
async fn a_host_with_no_record_that_stays_away_is_named_as_not_applied() {
    let p = platform(&tenant()).await;
    let [a, b, c] = p.hosts;
    let [gone, on_b, _] = p.members;
    applied(&p, b, gone).await;
    // Neither B, which applied it, nor C is reached now.
    let edges = answering(&p, &[a]);

    let (run, _) = taken_up(&member(&p.w, on_b, b, &p.store), None).await;

    assert_eq!((run.failed_hosts, run.hosts.len()), (1, 3), "{run:?}");
    let away = run.hosts.iter().find(|h| !h.ok).unwrap();
    assert_eq!(away.node_id, c.to_string());
    assert!(run.skipped.is_empty(), "B is not named twice: {run:?}");
    assert_eq!(sent(edges).await, vec![1]);
}

#[tokio::test]
async fn once_another_version_is_active_no_further_host_is_sent_anything() {
    let p = platform(&tenant()).await;
    let [a, b, c] = p.hosts;
    let [gone, on_b, _] = p.members;
    applied(&p, b, gone).await;
    p.w.service
        .register(&tenant(), &manifest("All"), "user-1")
        .await
        .unwrap();
    let edges = answering(&p, &[a, c]);

    let (run, stopped) = taken_up(&member(&p.w, on_b, b, &p.store), None).await;

    assert!(stopped.is_some(), "{run:?}");
    assert_eq!(run.skipped.len(), 2, "C and A are named: {run:?}");
    assert_eq!(sent(edges).await, vec![0, 0]);
}

/// A step that may no longer run is told as far as it came, and goes no
/// further.
#[tokio::test]
async fn an_apply_refused_since_is_told_and_sends_nothing_more() {
    let p = platform(&tenant()).await;
    let [a, b, c] = p.hosts;
    let [gone, on_b, _] = p.members;
    applied(&p, b, gone).await;
    let edges = answering(&p, &[a, c]);
    let refused = Some("no longer an admin".to_string());

    let taken = member(&p.w, on_b, b, &p.store)
        .take_up(&tenant(), &principal(), APPROVAL, None, refused.clone())
        .await;

    let (run, stopped) = the_run(taken.unwrap());
    assert_eq!(stopped, refused);
    assert!(run.hosts[0].ok, "{run:?}");
    assert_eq!(run.skipped.len(), 2, "C and A are named: {run:?}");
    assert_eq!(sent(edges).await, vec![0, 0]);
}

/// The rest of an apply keeps to the hosts of its card, as its beginning did.
#[tokio::test]
async fn the_rest_of_an_apply_keeps_to_the_hosts_of_its_card() {
    let p = platform(&tenant()).await;
    let [a, b, c] = p.hosts;
    let [gone, on_b, _] = p.members;
    applied(&p, b, gone).await;
    let state = p.w.service.get(&tenant(), "motd").await.unwrap();
    let spec = &state.manifest.spec;
    let card = p.w.service.apply_card(&tenant(), spec).await.unwrap();
    // C is enrolled again, so it may be another machine.
    for edge in p.w.edges.0.lock().iter_mut().filter(|e| e.node_id == c) {
        edge.enrolled_at += chrono::Duration::seconds(60);
    }
    let edges = answering(&p, &[a, b, c]);
    // A is this member's to apply: it stands on B.
    let taker = member(&p.w, on_b, b, &p.store);

    let (run, stopped) = taken_up(&taker, Some(&card.approved)).await;

    assert_eq!(stopped, None);
    let refused = run.hosts.iter().find(|h| !h.ok).unwrap();
    assert_eq!(refused.node_id, c.to_string(), "{run:?}");
    let why = refused.error.as_deref().unwrap();
    assert!(why.contains("enrolled again"), "{why}");
    assert_eq!(sent(edges).await, vec![1, 0, 0]);
}

/// A host of the card that the apply did not begin with is named.
#[tokio::test]
async fn a_host_of_the_card_the_apply_left_out_is_named() {
    let p = platform(&tenant()).await;
    let [a, b, c] = p.hosts;
    let [gone, _, on_c] = p.members;
    for host in [b, c, a] {
        applied(&p, host, gone).await;
    }
    let card = [a, b, c, node(77)].map(|id| ApprovedHost {
        id,
        enrolled_at: None,
        spokes: Vec::new(),
    });

    let (run, _) = taken_up(&member(&p.w, on_c, c, &p.store), Some(&card)).await;

    let named: Vec<&str> = run.skipped.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(named, [node(77).to_string()], "{run:?}");
}

#[tokio::test]
async fn with_no_record_the_apply_never_began_and_without_records_nobody_knows() {
    let p = platform(&tenant()).await;
    let taker = member(&p.w, p.members[2], p.hosts[2], &p.store);
    let (who, t) = (principal(), tenant());
    assert!(matches!(
        taker.take_up(&t, &who, APPROVAL, None, None).await,
        Ok(TakenUp::NotStarted)
    ));
    assert!(matches!(
        p.w.service.take_up(&t, &who, APPROVAL, None, None).await,
        Ok(TakenUp::NotKnown)
    ));
}

/// The rows of an approved apply are found by its approval, and each names
/// every host the apply began with.
#[tokio::test]
async fn an_approved_apply_names_its_hosts_on_every_row() {
    let p = platform(&tenant()).await;
    let [a, b, c] = p.hosts;
    let [serving, _, on_c] = p.members;
    let edges = answering(&p, &[a, b, c]);
    let peer = draining(member(&p.w, on_c, c, &p.store));

    let run = member(&p.w, serving, a, &p.store)
        .run_approved(&tenant(), "motd", &principal(), None, None, APPROVAL)
        .await
        .unwrap();

    peer.abort();
    assert_eq!(run.failed_hosts, 0, "{run:?}");
    let rows = p.store.rows_of(approved_apply_id(APPROVAL)).await.unwrap();
    assert_eq!(rows.len(), 3);
    let planned = [b, c, a].map(|h| h.to_string());
    assert!(rows.iter().all(|row| row.planned == planned), "{rows:?}");
    assert_eq!(sent(edges).await, vec![1, 1, 1]);
}

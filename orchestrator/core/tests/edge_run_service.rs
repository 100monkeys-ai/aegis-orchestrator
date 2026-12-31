// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The orchestrator's end of a run on an edge host, over a real gRPC
//! connection and the host's own command stream (ADR-117, Update of
//! 2026-12-23; DEC-117 clauses 10 and 11; zaru ITEM-907).

mod edge_run_support;

use aegis_orchestrator_core::domain::edge_run::{RunFiles, RunOrder};
use aegis_orchestrator_core::domain::network_layer::Subnet;
use aegis_orchestrator_core::domain::run_tree::CheckoutFile;
use aegis_orchestrator_core::domain::shared_kernel::TenantId;
use aegis_orchestrator_core::infrastructure::aegis_cluster_proto::{
    edge_command::Command, EdgeResult,
};
use aegis_orchestrator_core::infrastructure::edge::edge_runs::EdgeHostOrders;
use aegis_orchestrator_core::infrastructure::edge::runs_orders::EdgeRunOrder;
use aegis_orchestrator_core::infrastructure::edge::service_tickets::Ticket;
use aegis_orchestrator_core::infrastructure::network_layer::forwarder::Listen;
use aegis_orchestrator_core::infrastructure::network_layer::run::SidecarRuntime;
use ed25519_dalek::{Signer, SigningKey};
use edge_run_support::{accepted, core, dial, dial_signed, ended, refusal, told_to_listen, within};
use edge_run_support::{ask_for_many_ports, dial_narrow, one_stream_is_left};
use tokio::io::AsyncWriteExt;
use tonic::Code;
use uuid::Uuid;

/// The whole way: the order goes to the host under both signatures, the host
/// opens the stream with the ticket in it, and the network layer's ports come
/// to the host. When the run ends, so does its stream.
#[tokio::test]
async fn a_run_is_opened_on_its_host_and_carried_back() {
    let core = core(Uuid::new_v4()).await;
    let open = core.open_run().await;
    let dialled = dial(&core.url, &open.ticket, &core.host_key).await;
    let (_out, mut stream) = dialled.unwrap();
    assert!(accepted(&mut stream).await);
    let sidecar = within(open.starting).await.unwrap().unwrap();
    let (mut control, _) = within(open.control.accept()).await.unwrap();
    control.write_all(b"udp 53\n").await.unwrap();
    told_to_listen(&mut stream, &[Listen::Udp(53)]).await;

    let runs = core.runs.clone();
    let ending = tokio::spawn(async move { runs.remove(&sidecar).await });
    let order = core.next_order().await;
    assert_eq!(order, EdgeRunOrder::Close { run: open.run });
    ending.await.unwrap().unwrap();
    ended(&mut stream).await;
}

/// A part of a run's files goes to the host as every order does. It is some
/// megabytes, and the first one waits for its volume, so the host has longer
/// for it than for an order it only has to take.
#[tokio::test]
async fn a_part_of_a_runs_files_has_a_longer_time() {
    let core = core(Uuid::new_v4()).await;
    let file = CheckoutFile {
        path: "Makefile".to_string(),
        mode: "100644".to_string(),
        sha256: "a".repeat(64),
        content_base64: "YWxsOgo=".to_string(),
    };
    let (_, mut parts) = RunFiles::in_parts(Uuid::new_v4(), vec![file]).unwrap();
    let part = parts.remove(0);
    let (orders, edge, sent) = (core.orders.clone(), core.enrolled.clone(), part.clone());
    let sending = tokio::spawn(async move { orders.files(&edge, &sent).await });
    let (order, for_files) = core.next_order_and_deadline().await;
    assert_eq!(order, EdgeRunOrder::Files { part });
    within(sending).await.unwrap().unwrap();

    let (orders, edge) = (core.orders.clone(), core.enrolled.clone());
    let stopping = tokio::spawn(async move { orders.stop(&edge, Uuid::new_v4()).await });
    let (_, for_a_stop) = core.next_order_and_deadline().await;
    within(stopping).await.unwrap().unwrap();
    assert!(
        for_files >= 3 * for_a_stop,
        "{for_files}s for files, {for_a_stop}s for a stop"
    );
}

/// A host may reach another member than the one that holds its run. The
/// stream is passed on, and each of the two members refuses and cuts it for
/// a host that it finds revoked, whatever the other one knows.
#[tokio::test]
async fn a_stream_passed_between_members_is_cut_when_its_host_is_revoked() {
    let edge = Uuid::new_v4();
    let (holder, door) = (core(edge).await, core(edge).await);
    door.members.0.lock().insert(holder.me, holder.url.clone());
    let open = holder.open_run().await;
    let ticket = &open.ticket;
    let key = &holder.host_key;
    let (_out, mut stream) = dial(&door.url, ticket, key).await.unwrap();
    assert!(accepted(&mut stream).await);
    within(open.starting).await.unwrap().unwrap();

    // Revoked, as far as the member it reached knows.
    door.edges.revoke();
    ended(&mut stream).await;
    let refused = dial(&door.url, ticket, key).await;
    assert_eq!(refusal(refused), Code::PermissionDenied);

    // The run is still there. Now revoked where it is held.
    let (_out, mut stream) = dial(&holder.url, ticket, key).await.unwrap();
    assert!(accepted(&mut stream).await);
    holder.edges.revoke();
    ended(&mut stream).await;
    let other_door = core(edge).await;
    let known = (holder.me, holder.url.clone());
    other_door.members.0.lock().extend([known]);
    let refused = dial(&other_door.url, ticket, key).await;
    assert_eq!(refusal(refused), Code::PermissionDenied);
}

/// A run belongs to the enrolment it was placed on. Once its machine is
/// enrolled anew, in another tenant or in the same one, the run's stream is
/// cut, its ticket opens no other, and no further order of it is sent.
#[tokio::test]
async fn a_run_stays_with_the_enrolment_it_was_placed_on() {
    for tenant in [TenantId::new("t-other").unwrap(), TenantId::consumer()] {
        let core = core(Uuid::new_v4()).await;
        let open = core.open_run().await;
        let key = &core.host_key;
        let (_out, mut stream) = dial(&core.url, &open.ticket, key).await.unwrap();
        assert!(accepted(&mut stream).await);
        within(open.starting).await.unwrap().unwrap();

        core.edges.enrol_anew(tenant);
        ended(&mut stream).await;
        let refused = dial(&core.url, &open.ticket, key).await;
        assert_eq!(refusal(refused), Code::PermissionDenied);
        let order = within(core.orders.close(&core.enrolled, open.run)).await;
        let refused = order.expect_err("the order is not sent");
        assert!(refused.contains("enrolled anew"), "{refused}");
        assert!(core.commands.lock().await.try_recv().is_err());
    }
}

/// A run has one stream. A newer one ends the one before it, and the run goes
/// on over the newer.
#[tokio::test]
async fn a_newer_stream_of_a_run_ends_the_one_before_it() {
    let core = core(Uuid::new_v4()).await;
    let open = core.open_run().await;
    let key = &core.host_key;
    let (_first_out, mut first) = dial(&core.url, &open.ticket, key).await.unwrap();
    assert!(accepted(&mut first).await);
    within(open.starting).await.unwrap().unwrap();
    let (_out, mut second) = dial(&core.url, &open.ticket, key).await.unwrap();
    assert!(accepted(&mut second).await);
    ended(&mut first).await;

    let (mut control, _) = within(open.control.accept()).await.unwrap();
    control.write_all(b"udp 53\n").await.unwrap();
    told_to_listen(&mut second, &[Listen::Udp(53)]).await;
}

/// A member that passes a run's streams on keeps the newest alone, also for a
/// host that reads none of them.
#[tokio::test]
async fn a_member_lets_go_of_the_passed_on_streams_a_newer_one_replaced() {
    let edge = Uuid::new_v4();
    let (holder, door) = (core(edge).await, core(edge).await);
    door.members.0.lock().insert(holder.me, holder.url.clone());
    let open = holder.open_run().await;
    let (ticket, key) = (&open.ticket, &holder.host_key);
    let (_out, mut stream) = dial(&door.url, ticket, key).await.unwrap();
    assert!(accepted(&mut stream).await);
    within(open.starting).await.unwrap().unwrap();
    let _control = ask_for_many_ports(&open.control, &mut stream).await;

    let mut unread = Vec::new();
    for _ in 0..6 {
        let (out, mut stream) = dial_narrow(&door.url, ticket, key).await.unwrap();
        assert!(accepted(&mut stream).await);
        unread.push((out, stream));
    }
    one_stream_is_left(&door.edges).await;
}

/// Clause 11: a run's stream is its own host's alone.
#[tokio::test]
async fn a_stream_is_refused_to_all_but_the_runs_own_host() {
    let core = core(Uuid::new_v4()).await;
    let run = Uuid::new_v4();
    let ticket = |member| {
        let edge = core.enrolled.clone();
        // The key is held here, so it signs at once.
        futures::executor::block_on(core.tickets.issue(Ticket { edge, run, member })).unwrap()
    };
    let refused = |ticket: String, key: SigningKey| {
        let core = core.clone();
        async move { refusal(dial(&core.url, &ticket, &key).await) }
    };
    let own = core.host_key.clone();
    let stranger = SigningKey::from_bytes(&[6; 32]);
    let stranger = refused(ticket(core.me), stranger).await;
    assert_eq!(stranger, Code::PermissionDenied);
    let unsigned = refused("a.b.c".to_string(), own.clone()).await;
    assert_eq!(unsigned, Code::PermissionDenied);
    // Its own ticket, for a run this member does not have.
    assert_eq!(refused(ticket(core.me), own.clone()).await, Code::NotFound);
    // Its own ticket, for a member that does not answer.
    let elsewhere = ticket(Uuid::new_v4());
    assert_eq!(refused(elsewhere, own.clone()).await, Code::Unavailable);
    // Revoked since the ticket was given.
    core.edges.revoke();
    assert_eq!(refused(ticket(core.me), own).await, Code::PermissionDenied);
}

/// ADR-117, Update of 2026-12-24: what opens a stream is the host's signature
/// over the label, a zero byte and the ticket. One over the ticket alone opens
/// nothing.
#[tokio::test]
async fn a_signature_over_the_ticket_alone_opens_nothing() {
    let core = core(Uuid::new_v4()).await;
    let (edge, run, member) = (core.enrolled.clone(), Uuid::new_v4(), core.me);
    let ticket = Ticket { edge, run, member };
    let ticket = core.tickets.issue(ticket).await.unwrap();
    let bare = core.host_key.sign(ticket.as_bytes()).to_bytes().to_vec();
    let refused = dial_signed(&core.url, &ticket, bare).await;
    assert_eq!(refusal(refused), Code::PermissionDenied);
    // Signed as a host signs it, the same ticket gets as far as its run, which
    // this member does not have.
    let labelled = dial(&core.url, &ticket, &core.host_key).await;
    assert_eq!(refusal(labelled), Code::NotFound);
}

/// A host that says no, and one that is no longer enrolled, are each told in
/// their own words.
#[tokio::test]
async fn a_refused_order_says_why() {
    let core = core(Uuid::new_v4()).await;
    let orders = core.orders.clone();
    let edge = core.enrolled.clone();
    let asking = tokio::spawn(async move {
        let order = RunOrder {
            run: Uuid::new_v4(),
            steps: Subnet::parse("10.90.0.0/28").unwrap(),
            services: Subnet::parse("10.90.0.16/28").unwrap(),
        };
        orders.open(&edge, &order).await
    });
    let command = within(async { core.commands.lock().await.recv().await }).await;
    let command = command.unwrap().command;
    let Some(Command::InvokeTool(command)) = command else {
        panic!("the host was sent something else");
    };
    let refused = EdgeResult {
        error_kind: "edge_run_refused".to_string(),
        error_message: "this host is not a runner".to_string(),
        ..Default::default()
    };
    let id = Uuid::parse_str(&command.command_id).unwrap();
    core.registry.pending().complete(&id, refused);
    let answered = within(asking).await.unwrap();
    assert_eq!(answered, Err("this host is not a runner".to_string()));

    core.edges.revoke();
    let gone = core.orders.close(&core.enrolled, Uuid::new_v4()).await;
    assert_eq!(gone, Err("it is not enrolled".to_string()));
}

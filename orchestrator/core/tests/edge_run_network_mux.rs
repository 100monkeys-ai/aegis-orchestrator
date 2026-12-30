// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The connections of a run on an edge host, carried over one stream
//! (ADR-117, Update of 2026-12-23, item 4; DEC-117 clause 11; zaru ITEM-907).

use std::sync::Arc;
use std::time::Duration;

use aegis_orchestrator_core::infrastructure::edge::run_network_mux::{
    Act, End, Frame, Mux, Opened, Socket, Violation, MAX_CONNECTIONS, WINDOW,
};
use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::sync::mpsc;

/// Give every frame `from` brings to `to`, and what it opens to `opened`.
fn wire(mut from: mpsc::Receiver<Frame>, to: Arc<Mux>, opened: mpsc::UnboundedSender<Opened>) {
    tokio::spawn(async move {
        while let Some(frame) = from.recv().await {
            if let Some(connection) = to.receive(frame).expect("neither end breaks the protocol") {
                let _ = opened.send(connection);
            }
        }
    });
}

struct Pair {
    edge: Arc<Mux>,
    orchestrator: Arc<Mux>,
    /// What the edge opened, as the orchestrator is told of it.
    at_orchestrator: mpsc::UnboundedReceiver<Opened>,
    /// What the orchestrator opened, as the edge is told of it.
    at_edge: mpsc::UnboundedReceiver<Opened>,
}

/// Two ends joined by a stream that holds four frames each way.
fn pair() -> Pair {
    let (edge_out, from_edge) = mpsc::channel(4);
    let (orchestrator_out, from_orchestrator) = mpsc::channel(4);
    let edge = Arc::new(Mux::new(End::Edge, edge_out));
    let orchestrator = Arc::new(Mux::new(End::Orchestrator, orchestrator_out));
    let (tell_orchestrator, at_orchestrator) = mpsc::unbounded_channel();
    let (tell_edge, at_edge) = mpsc::unbounded_channel();
    wire(from_edge, orchestrator.clone(), tell_orchestrator);
    wire(from_orchestrator, edge.clone(), tell_edge);
    Pair {
        edge,
        orchestrator,
        at_orchestrator,
        at_edge,
    }
}

/// A container's connection, joined to the network layer's side of it.
async fn connected(pair: &mut Pair) -> (DuplexStream, DuplexStream) {
    let (container, carried) = duplex(1024);
    pair.edge.open(Socket::Conn, carried).await.unwrap();
    let opened = pair.at_orchestrator.recv().await.unwrap();
    assert_eq!(opened.socket, Socket::Conn);
    let (layer, carried) = duplex(1024);
    pair.orchestrator.accept(opened, carried);
    (container, layer)
}

#[tokio::test]
async fn each_direction_is_carried_whole_and_ends_on_its_own() {
    let mut pair = pair();
    let (mut container, mut layer) = connected(&mut pair).await;
    // Four windows of bytes, so the credit is given and used again.
    let question: Vec<u8> = (0..4 * WINDOW).map(|i| (i % 251) as u8).collect();
    let mut asked = Vec::new();
    let (sent, read) = tokio::join!(
        async {
            container.write_all(&question).await?;
            container.shutdown().await
        },
        layer.read_to_end(&mut asked),
    );
    sent.unwrap();
    read.unwrap();
    assert!(asked == question, "{} bytes arrived", asked.len());

    // The container has finished sending and still reads its answer.
    layer.write_all(b"answer").await.unwrap();
    layer.shutdown().await.unwrap();
    let mut answer = Vec::new();
    container.read_to_end(&mut answer).await.unwrap();
    assert_eq!(answer, b"answer");
}

#[tokio::test]
async fn the_network_layer_opens_a_connection_to_a_service_of_the_run() {
    let mut pair = pair();
    let (mut layer, carried) = duplex(1024);
    pair.orchestrator.open(Socket::Dial, carried).await.unwrap();
    let opened = pair.at_edge.recv().await.unwrap();
    assert_eq!(opened.socket, Socket::Dial);
    let (mut service, carried) = duplex(1024);
    pair.edge.accept(opened, carried);
    layer.write_all(b"ping").await.unwrap();
    let mut got = [0u8; 4];
    service.read_exact(&mut got).await.unwrap();
    assert_eq!(&got, b"ping");
}

#[tokio::test]
async fn a_connection_nobody_reads_holds_up_no_other() {
    let mut pair = pair();
    let (mut stuck, _unread) = connected(&mut pair).await;
    let flood = vec![0u8; 4 * WINDOW];
    let writing = tokio::time::timeout(Duration::from_millis(500), stuck.write_all(&flood)).await;
    assert!(writing.is_err(), "it was all taken with nobody reading it");

    let (mut container, mut layer) = connected(&mut pair).await;
    container.write_all(b"still here").await.unwrap();
    let mut got = [0u8; 10];
    tokio::time::timeout(Duration::from_secs(10), layer.read_exact(&mut got))
        .await
        .expect("the other connection is carried")
        .unwrap();
    assert_eq!(&got, b"still here");
}

#[tokio::test]
async fn a_connection_that_is_refused_ends_at_the_end_that_opened_it() {
    let mut pair = pair();
    let (mut container, carried) = duplex(1024);
    pair.edge.open(Socket::Conn, carried).await.unwrap();
    let opened = pair.at_orchestrator.recv().await.unwrap();
    pair.orchestrator.refuse(opened).await;
    assert_eq!(container.read(&mut [0u8; 8]).await.unwrap(), 0);
}

/// Nothing gets out once the stream is gone, and nothing waits for it.
#[tokio::test]
async fn closing_an_end_ends_its_connections_and_opens_no_more() {
    let mut pair = pair();
    let (mut container, _layer) = connected(&mut pair).await;
    pair.edge.close();
    let mut rest = [0u8; 8];
    let ended = tokio::time::timeout(Duration::from_secs(10), container.read(&mut rest));
    assert_eq!(ended.await.expect("it ends").unwrap(), 0);
    let (_container, carried) = duplex(1024);
    assert!(pair.edge.open(Socket::Conn, carried).await.is_err());
}

/// An end that is closed keeps nothing of a connection whose reader takes
/// nothing: what was not written on by then is dropped.
#[tokio::test]
async fn closing_an_end_lets_go_of_a_connection_nobody_reads() {
    let mut pair = pair();
    let (mut container, mut layer) = connected(&mut pair).await;
    let half = vec![0u8; WINDOW / 2];
    let sent = tokio::time::timeout(Duration::from_secs(10), container.write_all(&half));
    sent.await.expect("half a window is taken").unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    pair.orchestrator.close();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut rest = Vec::new();
    let ended = tokio::time::timeout(Duration::from_secs(10), layer.read_to_end(&mut rest));
    ended.await.expect("it ends").unwrap();
    // What the reader's own pipe held.
    assert!(rest.len() <= 1024, "{} bytes were still held", rest.len());
}

/// A connection that was refused counts as open until the other end is told,
/// so what waits to be told is bounded as the connections are.
#[tokio::test]
async fn a_refused_connection_counts_until_the_other_end_is_told() {
    let (out, _unread) = mpsc::channel(1);
    let orchestrator = Arc::new(Mux::new(End::Orchestrator, out));
    let mut taken = 0;
    let refused = loop {
        let open = Frame {
            connection: 2 * taken + 1,
            act: Act::Open(Socket::Dial),
        };
        match orchestrator.receive(open) {
            Ok(opened) => {
                let (mux, opened) = (orchestrator.clone(), opened.expect("a connection"));
                tokio::spawn(async move { mux.refuse(opened).await });
                tokio::task::yield_now().await;
            }
            Err(violation) => break violation,
        }
        taken += 1;
        assert!(taken < 3 * MAX_CONNECTIONS as u32, "nothing bounds them");
    };
    assert_eq!(refused, Violation::TooManyConnections);
}

/// A connection's frames are bounded in number as in bytes while nothing is
/// written on: one with no byte is refused, a small one counts for more than
/// its bytes, and nothing follows the last one. An end that has finished may
/// still give the connection up.
#[tokio::test]
async fn the_frames_of_a_connection_are_bounded_however_small() {
    let taken = |acts: &dyn Fn(usize) -> Act| {
        let (out, _unread) = mpsc::channel(1);
        let orchestrator = Mux::new(End::Orchestrator, out);
        let frame = |act| Frame { connection: 1, act };
        let open = frame(Act::Open(Socket::Conn));
        let _waiting = orchestrator.receive(open).unwrap().expect("it is opened");
        (0..100_000)
            .take_while(|i| orchestrator.receive(frame(acts(*i))).is_ok())
            .count()
    };
    assert_eq!(taken(&|_| Act::Data(Vec::new())), 0);
    assert_eq!(taken(&|_| Act::Finish), 1);
    assert_eq!(taken(&|_| Act::Abort), 1);
    let finish_then_abort = |i: usize| if i == 0 { Act::Finish } else { Act::Abort };
    assert_eq!(taken(&finish_then_abort), 2);
    let of_one_byte = taken(&|_| Act::Data(vec![0]));
    assert!((100..=WINDOW / 64).contains(&of_one_byte), "{of_one_byte}");
}

#[tokio::test]
async fn an_end_that_breaks_the_protocol_is_caught() {
    let frame = |connection, act| Frame { connection, act };
    let (out, _frames) = mpsc::channel(4);
    let orchestrator = Mux::new(End::Orchestrator, out);

    // Even numbers are the orchestrator's own, and each is used once.
    let refused = |act| orchestrator.receive(act).err();
    assert_eq!(
        refused(frame(2, Act::Open(Socket::Conn))),
        Some(Violation::NotItsToOpen(2))
    );
    let held = orchestrator
        .receive(frame(1, Act::Open(Socket::Conn)))
        .unwrap();
    assert!(held.is_some());
    assert_eq!(
        refused(frame(1, Act::Open(Socket::Conn))),
        Some(Violation::NotItsToOpen(1))
    );

    // Nothing was sent, so no credit is owed.
    assert_eq!(
        refused(frame(1, Act::Credit(1))),
        Some(Violation::CreditNotOwed(1))
    );
    // Nothing is written on yet. Half a window fits, and not another: a frame
    // counts for more than its bytes.
    assert_eq!(refused(frame(1, Act::Data(vec![0; WINDOW / 2]))), None);
    assert_eq!(
        refused(frame(1, Act::Data(vec![0; WINDOW / 2]))),
        Some(Violation::PastItsWindow(1))
    );

    // A connection that has ended may still have frames on their way.
    assert_eq!(refused(frame(7, Act::Data(vec![0]))), None);
}

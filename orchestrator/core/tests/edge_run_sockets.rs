// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The sockets of a run on an edge host, over streams that come and go
//! (ADR-117, Update of 2026-12-23, item 4; DEC-117 clause 11; zaru ITEM-907).

use std::sync::Arc;
use std::time::Duration;

use aegis_orchestrator_core::infrastructure::edge::run_network_mux::{
    End, Frame, Mux, Opened, Socket,
};
use aegis_orchestrator_core::infrastructure::edge::run_sockets::RunSockets;
use aegis_orchestrator_core::infrastructure::network_layer::forwarder::Listen;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;

/// A run directory: the daemon's end, and the sidecar played by the test.
struct Run {
    dir: tempfile::TempDir,
    sockets: Arc<RunSockets>,
    control: UnixStream,
    dial: UnixListener,
}

fn run() -> Run {
    let dir = tempfile::tempdir().unwrap();
    let conn = UnixListener::bind(dir.path().join("conn")).unwrap();
    let dial = UnixListener::bind(dir.path().join("dial")).unwrap();
    let (daemon, control) = UnixStream::pair().unwrap();
    let sockets = RunSockets::new(daemon, conn, dir.path().join("dial"));
    let sockets = Arc::new(sockets);
    let serving = sockets.clone();
    tokio::spawn(async move { serving.serve().await });
    Run {
        dir,
        sockets,
        control,
        dial,
    }
}

/// A stream between the run and an orchestrator played by the test.
struct Stream {
    edge: Arc<Mux>,
    orchestrator: Arc<Mux>,
    opened: mpsc::UnboundedReceiver<Opened>,
}

fn stream(run: &Run) -> Stream {
    let (edge_out, mut from_edge) = mpsc::channel::<Frame>(4);
    let (orchestrator_out, mut from_orchestrator) = mpsc::channel::<Frame>(4);
    let edge = Arc::new(Mux::new(End::Edge, edge_out));
    let orchestrator = Arc::new(Mux::new(End::Orchestrator, orchestrator_out));
    let (tell, opened) = mpsc::unbounded_channel();
    let to = orchestrator.clone();
    tokio::spawn(async move {
        while let Some(frame) = from_edge.recv().await {
            if let Some(connection) = to.receive(frame).unwrap() {
                let _ = tell.send(connection);
            }
        }
    });
    let (to, sockets) = (edge.clone(), run.sockets.clone());
    tokio::spawn(async move {
        while let Some(frame) = from_orchestrator.recv().await {
            if let Some(connection) = to.receive(frame).unwrap() {
                sockets.connect(&to, connection).await;
            }
        }
    });
    run.sockets.attach(edge.clone());
    Stream {
        edge,
        orchestrator,
        opened,
    }
}

/// A connection of the sidecar's, carried to the orchestrator and answered.
async fn is_carried(run: &Run, stream: &mut Stream) {
    let mut sidecar = UnixStream::connect(run.dir.path().join("conn"))
        .await
        .unwrap();
    sidecar.write_all(b"ask").await.unwrap();
    let opened = within(stream.opened.recv()).await.expect("it is opened");
    assert_eq!(opened.socket, Socket::Conn);
    let (mut layer, carried) = tokio::io::duplex(64);
    stream.orchestrator.accept(opened, carried);
    let mut asked = [0u8; 3];
    within(layer.read_exact(&mut asked)).await.unwrap();
    layer.write_all(b"yes").await.unwrap();
    let mut answer = [0u8; 3];
    within(sidecar.read_exact(&mut answer)).await.unwrap();
    assert_eq!((&asked, &answer), (b"ask", b"yes"));
}

async fn within<F: std::future::Future>(what: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(10), what)
        .await
        .expect("in time")
}

/// Clause 11: with its stream down a run reaches nothing, and what was open
/// is closed. The same run is carried again by the next stream.
#[tokio::test]
async fn a_run_reaches_nothing_while_its_stream_is_down() {
    let run = run();
    let conn = run.dir.path().join("conn");
    let mut early = UnixStream::connect(&conn).await.unwrap();
    assert_eq!(within(early.read(&mut [0u8; 8])).await.unwrap(), 0);

    let mut first = stream(&run);
    is_carried(&run, &mut first).await;
    let mut open = UnixStream::connect(&conn).await.unwrap();
    let _held = within(first.opened.recv()).await.unwrap();
    run.sockets.detach(&first.edge);
    assert_eq!(within(open.read(&mut [0u8; 8])).await.unwrap(), 0);
    let mut late = UnixStream::connect(&conn).await.unwrap();
    assert_eq!(within(late.read(&mut [0u8; 8])).await.unwrap(), 0);

    let mut second = stream(&run);
    // The end of the first is noticed late; the second is not the first.
    run.sockets.detach(&first.edge);
    is_carried(&run, &mut second).await;
}

/// The orchestrator reaches services of the run through the sidecar, and
/// cannot open the socket that is the containers' own.
#[tokio::test]
async fn the_orchestrator_dials_through_the_sidecar_alone() {
    let run = run();
    let stream = stream(&run);
    let (mut layer, carried) = tokio::io::duplex(64);
    stream
        .orchestrator
        .open(Socket::Dial, carried)
        .await
        .unwrap();
    let (mut sidecar, _) = within(run.dial.accept()).await.unwrap();
    layer.write_all(b"ping").await.unwrap();
    let mut got = [0u8; 4];
    within(sidecar.read_exact(&mut got)).await.unwrap();
    assert_eq!(&got, b"ping");

    let (mut layer, carried) = tokio::io::duplex(64);
    stream
        .orchestrator
        .open(Socket::Conn, carried)
        .await
        .unwrap();
    assert_eq!(within(layer.read(&mut [0u8; 8])).await.unwrap(), 0);
}

/// Each stream that comes back brings the whole list of ports. The sidecar
/// is asked for each port once: it ends when it cannot bind one.
#[tokio::test]
async fn the_sidecar_is_asked_for_each_port_once() {
    let run = run();
    let first = [Listen::Udp(53), Listen::Tcp(3128)];
    run.sockets.listen(first).await.unwrap();
    let again = [Listen::Udp(53), Listen::Tcp(3128), Listen::Tcp(5432)];
    run.sockets.listen(again).await.unwrap();

    let mut lines = BufReader::new(run.control).lines();
    let mut asked = Vec::new();
    for _ in 0..3 {
        asked.push(within(lines.next_line()).await.unwrap().unwrap());
    }
    assert_eq!(asked, ["udp 53", "tcp 3128", "tcp 5432"]);
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The runs an edge daemon keeps on its host (ADR-117, Update of 2026-12-23,
//! items 4 and 7; DEC-117 clause 11; zaru ITEM-907), with the engine and the
//! orchestrator played by the test.

use std::sync::Arc;
use std::time::Duration;

use aegis_orchestrator_core::domain::edge_run::{ContainerEnd, ContainerOrder, RunOrder};
use aegis_orchestrator_core::domain::network_layer::Subnet;
use aegis_orchestrator_core::infrastructure::edge::edge_runs::{FromEdge, ToEdge};
use aegis_orchestrator_core::infrastructure::edge::run_host::OpenRun;
use aegis_orchestrator_core::infrastructure::edge::run_network_mux::{Act, Socket};
use aegis_orchestrator_core::infrastructure::edge::runs_on_host::{
    HostEngine, RunKeeper, RunStream, RunStreamDialer,
};
use futures::future::BoxFuture;
use futures::StreamExt;
use parking_lot::Mutex;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use uuid::Uuid;

/// How long a run waits for its stream here.
const RECONNECT: Duration = Duration::from_millis(600);

/// An engine whose containers end at once, and that says what it was asked.
struct Engine {
    dir: tempfile::TempDir,
    asked: Mutex<Vec<String>>,
    /// The sidecar's end of each run's control socket.
    sidecars: Mutex<Vec<UnixStream>>,
}

impl Engine {
    fn heard(&self, what: &str) -> usize {
        self.asked
            .lock()
            .iter()
            .filter(|asked| *asked == what)
            .count()
    }
}

#[async_trait::async_trait]
impl HostEngine for Engine {
    async fn open(&self, _: &RunOrder) -> Result<OpenRun, String> {
        let (control, sidecar) = UnixStream::pair().unwrap();
        self.sidecars.lock().push(sidecar);
        Ok(OpenRun {
            control,
            conn: UnixListener::bind(self.dir.path().join("conn")).unwrap(),
            dial: self.dir.path().join("dial"),
        })
    }

    fn accept(&self, order: ContainerOrder) -> Result<BoxFuture<'static, ContainerEnd>, String> {
        let end = ContainerEnd {
            step: order.step,
            exit_code: 3,
            stdout: String::new(),
            stderr: String::new(),
            duration_ms: 1,
            error: None,
        };
        Ok(Box::pin(async move { end }))
    }

    fn stop(&self, step: Uuid) {
        self.asked.lock().push(format!("stop {step}"));
    }

    async fn close(&self, run: Uuid) -> Result<(), String> {
        self.asked.lock().push(format!("close {run}"));
        Ok(())
    }
}

/// The orchestrator's end of one stream.
struct AtCore {
    from_edge: mpsc::Receiver<FromEdge>,
    to_edge: mpsc::Sender<Result<ToEdge, String>>,
}

/// An orchestrator that takes a stream whenever the test waits for one.
struct Orchestrator(mpsc::Sender<AtCore>);

#[async_trait::async_trait]
impl RunStreamDialer for Orchestrator {
    async fn dial(&self, ticket: &str) -> Result<RunStream, String> {
        assert_eq!(ticket, "the ticket");
        let (out, from_edge) = mpsc::channel(16);
        let (to_edge, inbound) = mpsc::channel(16);
        let at_core = AtCore { from_edge, to_edge };
        self.0
            .try_send(at_core)
            .map_err(|_| "unreachable".to_string())?;
        Ok(RunStream {
            out,
            inbound: ReceiverStream::new(inbound).boxed(),
        })
    }
}

struct Kept {
    keeper: Arc<RunKeeper>,
    engine: Arc<Engine>,
    streams: mpsc::Receiver<AtCore>,
    run: Uuid,
}

async fn kept() -> Kept {
    let engine = Arc::new(Engine {
        dir: tempfile::tempdir().unwrap(),
        asked: Mutex::default(),
        sidecars: Mutex::default(),
    });
    let (taken, streams) = mpsc::channel(1);
    let dialer = Arc::new(Orchestrator(taken));
    let keeper = Arc::new(RunKeeper::new(engine.clone(), dialer, RECONNECT));
    let order = RunOrder {
        run: Uuid::new_v4(),
        steps: Subnet::parse("10.90.0.0/28").unwrap(),
        services: Subnet::parse("10.90.0.16/28").unwrap(),
    };
    keeper.open(&order, "the ticket".to_string()).await.unwrap();
    Kept {
        keeper,
        engine,
        streams,
        run: order.run,
    }
}

fn container(run: Uuid) -> ContainerOrder {
    let order = serde_json::json!({
        "run": run,
        "step": Uuid::new_v4(),
        "image": format!("ghcr.io/example/agent@sha256:{}", "a".repeat(64)),
        "address": "10.90.0.3",
        "nal_address": "10.90.0.2",
        "output": {"first": 1024, "last": 1024},
    });
    serde_json::from_value(order).expect("the least an order says")
}

async fn within<F: std::future::Future>(what: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(10), what)
        .await
        .expect("in time")
}

/// The next container's end on `stream`.
async fn next_end(stream: &mut AtCore) -> Uuid {
    loop {
        match within(stream.from_edge.recv())
            .await
            .expect("the stream is open")
        {
            FromEdge::ContainerEnded(end) => return end.step,
            FromEdge::Socket(_) => {}
        }
    }
}

/// An end is not lost with the stream it was sent on: it is sent on the next
/// one, and no more once the orchestrator has it.
#[tokio::test]
async fn an_end_is_sent_until_the_orchestrator_has_it() {
    let mut kept = kept().await;
    let mut first = within(kept.streams.recv()).await.unwrap();
    let order = container(kept.run);
    let step = order.step;
    kept.keeper.run(order).unwrap();
    assert_eq!(next_end(&mut first).await, step);
    drop(first);

    let mut second = within(kept.streams.recv()).await.unwrap();
    assert_eq!(next_end(&mut second).await, step);
    let has_it = ToEdge::ContainerEndedReceived(step);
    second.to_edge.send(Ok(has_it)).await.unwrap();
    let later = container(kept.run);
    let next = later.step;
    // Sent with whatever is unanswered, and nothing else is by then.
    until(|| second.to_edge.capacity() == second.to_edge.max_capacity()).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    kept.keeper.run(later).unwrap();
    assert_eq!(next_end(&mut second).await, next);
}

async fn until(what: impl Fn() -> bool) {
    within(async {
        while !what() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
}

/// Clause 11: a run whose stream stays down past its setting is removed from
/// the host. One whose stream is back in time stays.
#[tokio::test]
async fn a_run_nobody_can_reach_is_removed() {
    let mut kept = kept().await;
    let closed = format!("close {}", kept.run);
    drop(within(kept.streams.recv()).await.unwrap());
    let second = within(kept.streams.recv()).await.unwrap();
    tokio::time::sleep(RECONNECT * 2).await;
    assert_eq!(
        kept.engine.heard(&closed),
        0,
        "a run with its stream back was removed"
    );

    drop(kept.streams);
    drop(second);
    let engine = kept.engine.clone();
    until(|| engine.heard(&closed) == 1).await;
    let late = kept.keeper.run(container(kept.run)).unwrap_err();
    assert!(late.contains("has no run"), "{late}");
}

/// The orchestrator ends a run, and one this host does not have: a start that
/// failed may have left a part of it.
#[tokio::test]
async fn a_run_is_removed_when_the_orchestrator_ends_it() {
    let mut kept = kept().await;
    let mut stream = within(kept.streams.recv()).await.unwrap();
    kept.keeper.close(kept.run);
    let engine = kept.engine.clone();
    until(|| engine.heard(&format!("close {}", kept.run)) == 1).await;
    let ended = async { while stream.from_edge.recv().await.is_some() {} };
    within(ended).await;

    let unknown = Uuid::new_v4();
    kept.keeper.close(unknown);
    until(|| engine.heard(&format!("close {unknown}")) == 1).await;
    let step = Uuid::new_v4();
    kept.keeper.stop(step);
    assert_eq!(engine.heard(&format!("stop {step}")), 1);
}

/// A container's connection goes out on the run's stream, and a message that
/// cannot be read ends the stream, not the run.
#[tokio::test]
async fn a_containers_connection_goes_on_the_runs_stream() {
    let mut kept = kept().await;
    let first = within(kept.streams.recv()).await.unwrap();
    first
        .to_edge
        .send(Err("not a message".to_string()))
        .await
        .unwrap();
    let mut second = within(kept.streams.recv()).await.unwrap();
    assert_eq!(kept.engine.heard(&format!("close {}", kept.run)), 0);

    // The stream is joined a moment after it is accepted.
    let conn = kept.engine.dir.path().join("conn");
    let opened = within(async {
        loop {
            let _container = UnixStream::connect(&conn).await.unwrap();
            let waited = Duration::from_millis(100);
            let next = tokio::time::timeout(waited, second.from_edge.recv()).await;
            if let Ok(Some(FromEdge::Socket(frame))) = next {
                return frame.act;
            }
        }
    })
    .await;
    assert_eq!(opened, Act::Open(Socket::Conn));
}

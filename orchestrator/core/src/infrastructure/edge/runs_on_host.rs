// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The isolated runs an edge daemon has on its host, each kept for as long as
//! the orchestrator can reach it (ADR-117, Update of 2026-12-23, items 4 and
//! 7; DEC-117 clause 11; zaru ITEM-907).
//!
//! An order is answered once it is taken. What comes of it later goes on the
//! run's own stream, which the daemon opens and opens again when it drops:
//! the connections of the run's containers, and each container's end, sent
//! until the orchestrator says it has it. When no stream is there for the
//! run's reconnect time, the run is lost and is removed from the host. The
//! orchestrator counts the same time and fails it.

use super::edge_runs::{FromEdge, ToEdge};
use super::run_host::{OpenRun, RunHost};
use super::run_network_mux::{End, Frame, Mux};
use super::run_sockets::RunSockets;
use crate::domain::edge_run::{
    ContainerEnd, ContainerOrder, RunFiles, RunOrder, ServiceNetworkOrder,
};
use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use futures::StreamExt;
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, Notify};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use uuid::Uuid;

/// How often a container's end is sent again.
const SEND_AGAIN_EVERY: Duration = Duration::from_secs(10);
/// The pause before a stream is opened again, doubled after each failure.
const FIRST_PAUSE: Duration = Duration::from_millis(250);
const LONGEST_PAUSE: Duration = Duration::from_secs(10);
/// The frames of a run that wait for its stream.
const FRAMES: usize = 64;

/// What a run's keeper needs of its host's engine: [`RunHost`].
#[async_trait]
pub trait HostEngine: Send + Sync {
    async fn open(&self, order: &RunOrder) -> Result<OpenRun, String>;
    /// Take the files of a run, or a part of them, for its containers.
    async fn take_files(&self, part: RunFiles) -> Result<(), String>;
    /// Take a container, or refuse it in a sentence. The answer runs it to
    /// its end.
    fn accept(&self, order: ContainerOrder) -> Result<BoxFuture<'static, ContainerEnd>, String>;
    fn stop(&self, step: Uuid);
    async fn close(&self, run: Uuid) -> Result<(), String>;
    /// Make a further service network of a run, its sidecar on it.
    async fn join(&self, order: &ServiceNetworkOrder) -> Result<(), String>;
    /// Remove a further service network, whether or not it is here.
    async fn leave(&self, run: Uuid, service: u32) -> Result<(), String>;
}

#[async_trait]
impl HostEngine for Arc<RunHost> {
    async fn open(&self, order: &RunOrder) -> Result<OpenRun, String> {
        RunHost::open(self, order).await.map_err(|e| e.to_string())
    }

    async fn take_files(&self, part: RunFiles) -> Result<(), String> {
        RunHost::take_files(self, part).await
    }

    fn accept(&self, order: ContainerOrder) -> Result<BoxFuture<'static, ContainerEnd>, String> {
        let accepted = RunHost::accept(self, order)?;
        Ok(Box::pin(accepted.run()))
    }

    fn stop(&self, step: Uuid) {
        RunHost::stop(self, step);
    }

    async fn close(&self, run: Uuid) -> Result<(), String> {
        RunHost::close(self, run).await
    }

    async fn join(&self, order: &ServiceNetworkOrder) -> Result<(), String> {
        RunHost::join(self, order).await
    }

    async fn leave(&self, run: Uuid, service: u32) -> Result<(), String> {
        RunHost::leave(self, run, service).await
    }
}

/// A run's stream, open and accepted by the orchestrator.
pub struct RunStream {
    pub out: mpsc::Sender<FromEdge>,
    /// Ends when the stream does. An error says why it could not be read on.
    pub inbound: BoxStream<'static, Result<ToEdge, String>>,
}

/// Opens a run's stream to the orchestrator.
#[async_trait]
pub trait RunStreamDialer: Send + Sync {
    /// Open the stream `ticket` is for, and answer once it is accepted.
    async fn dial(&self, ticket: &str) -> Result<RunStream, String>;
}

/// The runs on this host.
pub struct RunKeeper {
    host: Arc<dyn HostEngine>,
    dialer: Arc<dyn RunStreamDialer>,
    reconnect_within: Duration,
    runs: Mutex<HashMap<Uuid, Arc<Kept>>>,
    /// The runs being made, which may take as long as an image's pull. One
    /// that is ended meanwhile is taken out. Locked after `runs`.
    opening: Mutex<HashSet<Uuid>>,
}

struct Kept {
    run: Uuid,
    ticket: String,
    sockets: Arc<RunSockets>,
    /// The ends the orchestrator has not said it has.
    ends: Mutex<BTreeMap<Uuid, ContainerEnd>>,
    new_end: Notify,
    /// Cancelled when the orchestrator ends the run.
    over: CancellationToken,
}

impl RunKeeper {
    pub fn new(
        host: Arc<dyn HostEngine>,
        dialer: Arc<dyn RunStreamDialer>,
        reconnect_within: Duration,
    ) -> Self {
        Self {
            host,
            dialer,
            reconnect_within,
            runs: Mutex::new(HashMap::new()),
            opening: Mutex::new(HashSet::new()),
        }
    }

    /// Make a run on this host and keep it. `ticket` opens its stream. A run
    /// that is ended while it is made is removed once it is made, and not
    /// kept: a request to the engine that is dropped half-way may still make
    /// something.
    pub async fn open(self: &Arc<Self>, order: &RunOrder, ticket: String) -> Result<(), String> {
        if !self.opening.lock().insert(order.run) {
            return Err(format!("run {} is being made here already", order.run));
        }
        let opened = self.host.open(order).await;
        let open = match opened {
            Ok(open) => open,
            Err(e) => {
                self.opening.lock().remove(&order.run);
                return Err(e);
            }
        };
        let sockets = RunSockets::new(open.control, open.conn, open.dial);
        let kept = Arc::new(Kept {
            run: order.run,
            ticket,
            sockets: Arc::new(sockets),
            ends: Mutex::new(BTreeMap::new()),
            new_end: Notify::new(),
            over: CancellationToken::new(),
        });
        let wanted = {
            let mut runs = self.runs.lock();
            let wanted = self.opening.lock().remove(&order.run);
            if wanted {
                runs.insert(order.run, kept.clone());
            }
            wanted
        };
        if !wanted {
            drop(kept);
            self.remove_from_host(order.run).await;
            return Err(format!("run {} was ended while it was made", order.run));
        }
        let keeper = self.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = kept.over.cancelled() => {}
                _ = kept.sockets.serve() => {}
                _ = keeper.keep_stream(&kept) => {
                    let secs = keeper.reconnect_within.as_secs();
                    warn!(run = %kept.run, secs, "an isolated run is lost: the orchestrator could not be reached for it");
                }
            }
            keeper.runs.lock().remove(&kept.run);
            keeper.remove_from_host(kept.run).await;
        });
        Ok(())
    }

    /// Take the files, or a part of them, of a run that is here. Answers once
    /// the host has them.
    pub async fn take_files(&self, part: RunFiles) -> Result<(), String> {
        if !self.runs.lock().contains_key(&part.run) {
            return Err(format!("this host has no run {}", part.run));
        }
        self.host.take_files(part).await
    }

    /// Make a further service network of a run that is here.
    pub async fn join(&self, order: &ServiceNetworkOrder) -> Result<(), String> {
        if !self.runs.lock().contains_key(&order.run) {
            return Err(format!("this host has no run {}", order.run));
        }
        self.host.join(order).await
    }

    /// Remove a further service network, whether or not its run is here. The
    /// run goes on.
    pub async fn leave(&self, run: Uuid, service: u32) -> Result<(), String> {
        self.host.leave(run, service).await
    }

    /// Take a container of a run that is here.
    pub fn run(&self, order: ContainerOrder) -> Result<(), String> {
        let kept = self.runs.lock().get(&order.run).cloned();
        let kept = kept.ok_or_else(|| format!("this host has no run {}", order.run))?;
        let ending = self.host.accept(order)?;
        tokio::spawn(async move {
            let end = ending.await;
            kept.ends.lock().insert(end.step, end);
            kept.new_end.notify_one();
        });
        Ok(())
    }

    /// Stop a container, whether or not it is here.
    pub fn stop(&self, step: Uuid) {
        self.host.stop(step);
    }

    /// End a run, whether or not it is here. Its removal goes on after this
    /// answers: the daemon takes its next command meanwhile.
    pub fn close(self: &Arc<Self>, run: Uuid) {
        let runs = self.runs.lock();
        if let Some(kept) = runs.get(&run) {
            kept.over.cancel();
            return;
        }
        if self.opening.lock().remove(&run) {
            // `open` removes what it makes.
            return;
        }
        // It may have been left by a start that failed.
        let keeper = self.clone();
        tokio::spawn(async move { keeper.remove_from_host(run).await });
    }

    async fn remove_from_host(&self, run: Uuid) {
        match self.host.close(run).await {
            Ok(()) => info!(%run, "an isolated run is removed from this host"),
            Err(e) => {
                warn!(%run, error = %e, "an isolated run was not all removed; the daemon tries again when it starts")
            }
        }
    }

    /// Keep `kept`'s stream open. Answers when it could not be for the run's
    /// reconnect time.
    async fn keep_stream(&self, kept: &Arc<Kept>) {
        let mut down_since = Instant::now();
        let mut pause = FIRST_PAUSE;
        loop {
            let Some(left) = self.reconnect_within.checked_sub(down_since.elapsed()) else {
                return;
            };
            match tokio::time::timeout(left, self.dialer.dial(&kept.ticket)).await {
                Ok(Ok(stream)) => {
                    kept.carry(stream).await;
                    info!(run = %kept.run, "an isolated run's stream dropped");
                    down_since = Instant::now();
                    pause = FIRST_PAUSE;
                }
                Ok(Err(e)) => {
                    warn!(run = %kept.run, error = %e, "an isolated run's stream could not be opened");
                }
                Err(_) => return,
            }
            tokio::time::sleep(pause.min(self.reconnect_within)).await;
            pause = (pause * 2).min(LONGEST_PAUSE);
        }
    }
}

impl Kept {
    /// Carry the run over `stream` until it ends.
    async fn carry(&self, stream: RunStream) {
        let (frames, waiting) = mpsc::channel(FRAMES);
        let mux = Arc::new(Mux::new(End::Edge, frames));
        self.sockets.attach(mux.clone());
        // Beside each other: a stream that takes no more is still read.
        tokio::select! {
            _ = self.send_out(waiting, stream.out) => {}
            _ = self.take_in(&mux, stream.inbound) => {}
        }
        self.sockets.detach(&mux);
    }

    async fn send_out(&self, mut frames: mpsc::Receiver<Frame>, out: mpsc::Sender<FromEdge>) {
        // Its first tick is at once: a new stream begins with every end the
        // last one left unanswered.
        let mut again = tokio::time::interval(SEND_AGAIN_EVERY);
        loop {
            tokio::select! {
                frame = frames.recv() => {
                    let Some(frame) = frame else { return };
                    if out.send(FromEdge::Socket(frame)).await.is_err() {
                        return;
                    }
                    continue;
                }
                _ = self.new_end.notified() => {}
                _ = again.tick() => {}
            }
            let ends: Vec<ContainerEnd> = self.ends.lock().values().cloned().collect();
            for end in ends {
                if out.send(FromEdge::ContainerEnded(end)).await.is_err() {
                    return;
                }
            }
        }
    }

    async fn take_in(
        &self,
        mux: &Arc<Mux>,
        mut inbound: BoxStream<'static, Result<ToEdge, String>>,
    ) {
        while let Some(message) = inbound.next().await {
            let taken = match message {
                Ok(ToEdge::Socket(frame)) => match mux.receive(frame) {
                    Ok(None) => Ok(()),
                    Ok(Some(opened)) => {
                        let (sockets, mux) = (self.sockets.clone(), mux.clone());
                        tokio::spawn(async move { sockets.connect(&mux, opened).await });
                        Ok(())
                    }
                    Err(e) => Err(e.to_string()),
                },
                Ok(ToEdge::Listens(ports)) => {
                    let asked = self.sockets.listen(ports).await;
                    asked.map_err(|e| format!("the run's sidecar is gone: {e}"))
                }
                Ok(ToEdge::ContainerEndedReceived(step)) => {
                    self.ends.lock().remove(&step);
                    Ok(())
                }
                Err(e) => Err(e),
            };
            if let Err(e) = taken {
                warn!(run = %self.run, error = %e, "an isolated run's stream is given up");
                return;
            }
        }
    }
}

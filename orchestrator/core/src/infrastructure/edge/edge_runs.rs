// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The orchestrator's half of the isolated runs on edge hosts (ADR-117,
//! Update of 2026-12-23; DEC-117 clauses 10 and 11; zaru ITEM-907).
//!
//! [`EdgeRuns`] stands where a node's container engine stands for a hosted
//! run: it makes a run's networks ([`RunNetworkProvider`]), starts its
//! sidecar ([`SidecarRuntime`]) and runs its containers
//! ([`ContainerStepRunner`]), each by an order to the run's host. What the
//! host answers later, and every connection of its containers, comes on the
//! run's stream, which the host opens ([`EdgeRuns::attach`]).
//!
//! **A run outlives its stream for a while.** With the stream down its
//! containers reach nothing. If it is not back in time the run is lost: each
//! of its containers' steps fails, and the host, which counts the same time,
//! removes them.
//!
//! A run layer waits for a run's sidecar before it makes another run's
//! networks, so each host has a layer of its own: a slow host holds up no
//! other's runs, and hosts do not share a pool of subnets.
//!
//! A state's services are containers of the run too
//! ([`crate::application::state_services::ServiceContainers`]), each on a
//! service network of its own. The host makes the first with the run, and a
//! further one when the network layer joins it.

mod services;

pub use self::services::ServicesByRun;

use self::services::{how_it_ended, Service};
use super::run_network_mux::{End, Frame, Mux, Violation};
use super::run_stand_in::StandIn;
use crate::domain::edge::Enrolment;
use crate::domain::edge_run::{
    Bytes, ContainerEnd, ContainerOrder, OrderedFile, OrderedOutput, OrderedShared, OrderedTree,
    RunFiles, RunOrder, ServiceNetworkOrder,
};
use crate::domain::edge_secrets::{record_before_sending, EdgeSecretLog};
use crate::domain::events::{ContainerRunEvent, ContainerRunFailureReason};
use crate::domain::execution::ExecutionId;
use crate::domain::network_layer::{
    RunNetwork, RunNetworkError, RunNetworkKind, RunNetworkProvider, Subnet,
};
use crate::domain::run_tree::{RunTreeFiles, NO_TREE_SERVICE, RUN_HOLDS_NO_TREE, RUN_TREE_VOLUME};
use crate::domain::runtime::{
    limit_from_now, ContainerStepConfig, ContainerStepError, ContainerStepResult,
    ContainerStepRunner, ContainerVolumeMount, StepCall,
};
use crate::domain::step_log::LogStream;
use crate::domain::step_output::{KeptOutput, StreamCapture};
use crate::domain::workspace_secrets::{scrub_lines, SecretRef};
use crate::infrastructure::container_step_runner::parse_memory_string;
use crate::infrastructure::event_bus::EventBus;
use crate::infrastructure::network_layer::forwarder::Listen;
use crate::infrastructure::network_layer::run::SidecarRuntime;
use async_trait::async_trait;
use chrono::Utc;
use parking_lot::Mutex;
use std::collections::{BTreeSet, HashMap};
use std::net::Ipv4Addr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch, Semaphore};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use uuid::Uuid;

/// How long a run waits for its host's stream to come back.
pub const RECONNECT_WITHIN: Duration = Duration::from_secs(60);
/// How long a host that took a run has to open the run's stream.
const OPENS_WITHIN: Duration = Duration::from_secs(30);
/// How long a host has to say it took a stop.
const STOPS_WITHIN: Duration = Duration::from_secs(10);
/// What a container may take beyond its own timeout: the host counts that
/// from its start, after the image is pulled.
const BEFORE_IT_STARTS: Duration = Duration::from_secs(20 * 60);
/// The frames of a run that wait for its stream.
const FRAMES: usize = 64;
/// The answers to containers' ends that wait for a run's stream. A host sends
/// an end again only every some seconds.
const ENDS: usize = 256;
/// How many runs read and send their files at once: a run's files are in
/// memory while they are sent.
const SENDING_AT_ONCE: usize = 2;
/// More than the line a host leaves in an output for what it left out.
const LEFT_OUT_LINE: usize = 1024;
/// The most bytes told of what a host says of a failure.
const TOLD: usize = 4 * 1024;

/// The orders a host is given, each a command under the orchestrator's seal.
/// `Ok` is the host's word that it took the order; an error is a sentence. An
/// order is for the host as it was enrolled when the run was placed on it, and
/// is refused once it is enrolled otherwise.
#[async_trait]
pub trait EdgeHostOrders: Send + Sync {
    /// Make the run's networks and sidecar, then open the run's stream.
    async fn open(&self, edge: &Enrolment, order: &RunOrder) -> Result<(), String>;
    /// Take the files of a run, or a part of them, for its containers.
    async fn files(&self, edge: &Enrolment, part: &RunFiles) -> Result<(), String>;
    /// Run a container. Its end comes on the run's stream.
    async fn run(&self, edge: &Enrolment, order: &ContainerOrder) -> Result<(), String>;
    /// Stop a container, whether or not the host has it.
    async fn stop(&self, edge: &Enrolment, step: Uuid) -> Result<(), String>;
    /// Remove everything of a run, whether or not the host has it.
    async fn close(&self, edge: &Enrolment, run: Uuid) -> Result<(), String>;
    /// Make a further service network of a run and join its sidecar to it.
    async fn join(&self, edge: &Enrolment, order: &ServiceNetworkOrder) -> Result<(), String>;
    /// Remove a further service network, whether or not the host has it.
    async fn leave(&self, edge: &Enrolment, run: Uuid, service: u32) -> Result<(), String>;
}

/// What a run's stream brings from its host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FromEdge {
    Socket(Frame),
    /// Sent again until it is answered [`ToEdge::ContainerEndedReceived`].
    ContainerEnded(ContainerEnd),
}

/// What a run's stream takes to its host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToEdge {
    Socket(Frame),
    /// Every port the sidecar is to listen on, the whole list each time.
    Listens(BTreeSet<Listen>),
    ContainerEndedReceived(Uuid),
}

/// The runs on edge hosts that this orchestrator holds.
pub struct EdgeRuns {
    /// Where the files of a run's tree are read; set once at the start.
    tree_files: std::sync::OnceLock<Arc<dyn RunTreeFiles>>,
    orders: Arc<dyn EdgeHostOrders>,
    events: Arc<EventBus>,
    reconnect_within: Duration,
    runs: Mutex<HashMap<Uuid, Arc<Run>>>,
    /// A permit for each run that may send its files now.
    sending: Semaphore,
    /// Which secrets each host is sent.
    secret_log: Option<Arc<dyn EdgeSecretLog>>,
}

struct Run {
    id: Uuid,
    /// The enrolment it was placed on.
    edge: Enrolment,
    orders: Arc<dyn EdgeHostOrders>,
    reconnect_within: Duration,
    /// The digest of the run's files once its host has them, held while they
    /// are sent: the run's steps wait for one sending.
    files: tokio::sync::Mutex<Option<String>>,
    /// Whether the run has a stream now.
    up: watch::Sender<bool>,
    /// Cancelled when the run is over.
    over: CancellationToken,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    stand_in: Option<Arc<StandIn>>,
    link: Option<Arc<Mux>>,
    /// How many streams the run has had, so that a wait begun for one that
    /// dropped is not ended by the drop of a later one.
    streams: u64,
    /// Its stream did not come back, or the run ended.
    over: bool,
    steps: HashMap<Uuid, Step>,
    /// Stops the host could not be told of.
    owed_stops: BTreeSet<Uuid>,
    /// The secrets the run's steps were given, by what names them.
    secrets: HashMap<SecretRef, String>,
    /// The run's services that were not removed yet. Those of a run that is
    /// over stay, each with why it ended.
    services: HashMap<Uuid, Service>,
}

struct Step {
    /// The id the step's caller knows it by.
    execution: Uuid,
    stopping: bool,
    end: oneshot::Sender<Result<ContainerEnd, String>>,
}

impl EdgeRuns {
    pub fn new(
        orders: Arc<dyn EdgeHostOrders>,
        events: Arc<EventBus>,
        reconnect_within: Duration,
    ) -> Self {
        Self {
            tree_files: std::sync::OnceLock::new(),
            orders,
            events,
            reconnect_within,
            runs: Mutex::new(HashMap::new()),
            sending: Semaphore::new(SENDING_AT_ONCE),
            secret_log: None,
        }
    }

    /// Record in `log` which secrets each host is sent. Without it a step
    /// that is given a secret is not sent.
    pub fn recording(mut self, log: Arc<dyn EdgeSecretLog>) -> Self {
        self.secret_log = Some(log);
        self
    }

    /// Read the files of a run's tree from `files`. Without it a step that is
    /// to see them is refused.
    pub fn set_tree_files(&self, files: Arc<dyn RunTreeFiles>) {
        let _ = self.tree_files.set(files);
    }

    /// `run` is to run on `edge`, as it is enrolled now
    /// ([`EdgeDaemon::enrolment`](crate::domain::edge::EdgeDaemon::enrolment)).
    /// Once it is revoked, the run reaches it no more, also when the machine
    /// is enrolled anew. Said before the run's first container is placed; the
    /// end of its networks ends it.
    pub fn place(&self, run: Uuid, edge: Enrolment) {
        self.runs.lock().entry(run).or_insert_with(|| {
            Arc::new(Run {
                id: run,
                edge,
                orders: self.orders.clone(),
                reconnect_within: self.reconnect_within,
                files: tokio::sync::Mutex::new(None),
                up: watch::Sender::new(false),
                over: CancellationToken::new(),
                state: Mutex::default(),
            })
        });
    }

    /// Join `run` to the stream its host opened, for as long as the answer
    /// is held. `edge` is the host that proved itself on the stream; what is
    /// to be sent goes to `out`. An earlier stream of the run is over.
    pub fn attach(
        &self,
        run: Uuid,
        edge: &Enrolment,
        out: mpsc::Sender<ToEdge>,
    ) -> Result<Attached, String> {
        // One sentence for a run that is not here and for another host's.
        let refused = || format!("edge host {} has no run {run} here", edge.node_id);
        let run = self.run(run).filter(|run| run.edge == *edge);
        let run = run.ok_or_else(refused)?;
        let (frames, waiting) = mpsc::channel(FRAMES);
        let (ends, ended) = mpsc::channel(ENDS);
        let mux = Arc::new(Mux::new(End::Orchestrator, frames));
        let (stand_in, owed) = {
            let mut state = run.state.lock();
            if state.over {
                return Err(refused());
            }
            let stand_in = state.stand_in.clone().ok_or_else(refused)?;
            state.streams += 1;
            state.link = Some(mux.clone());
            // Closes the earlier stream's. In here, so that of two streams
            // opened at once the run and its stand-in keep the same one.
            stand_in.attach(mux.clone());
            // With the link, as in `Run::dropped`: said later, the drop of
            // the earlier stream could be told after it.
            run.up.send_replace(true);
            (stand_in, std::mem::take(&mut state.owed_stops))
        };
        for step in owed {
            let run = run.clone();
            tokio::spawn(async move { run.stop(step).await });
        }
        info!(run = %run.id, edge = %edge.node_id, "an edge run's stream is open");
        Ok(Attached {
            sending: tokio::spawn(send_on(waiting, ended, stand_in.listens(), out)),
            run,
            stand_in,
            mux,
            ends,
        })
    }

    /// The edge host `run` is on, while it is held here.
    pub fn edge_of(&self, run: Uuid) -> Option<Uuid> {
        Some(self.run(run)?.edge.node_id.0)
    }

    /// The runs held here, those with no network yet included.
    pub fn held(&self) -> Vec<Uuid> {
        self.runs.lock().keys().copied().collect()
    }

    /// Whether a run held here is on `edge`.
    pub fn any_on(&self, edge: Uuid) -> bool {
        let runs = self.runs.lock();
        runs.values().any(|run| run.edge.node_id.0 == edge)
    }

    /// Whether `config`'s container is on the network of a run held here.
    pub fn holds(&self, config: &ContainerStepConfig) -> bool {
        self.run_of_step(config).is_some()
    }

    /// `run` is over and no longer held here, also when it never had a
    /// network.
    pub fn end(&self, run: Uuid) {
        self.forget(run);
    }

    fn run(&self, run: Uuid) -> Option<Arc<Run>> {
        self.runs.lock().get(&run).cloned()
    }

    /// The run whose step network `config`'s container is on.
    fn run_of_step(&self, config: &ContainerStepConfig) -> Option<Arc<Run>> {
        let endpoint = config.run_endpoint.as_ref()?;
        self.run(run_of_network(&endpoint.network)?)
    }

    fn placed(&self, run: Uuid) -> Result<Arc<Run>, RunNetworkError> {
        self.run(run)
            .ok_or_else(|| RunNetworkError::Runtime(format!("run {run} has no edge host")))
    }

    /// `run` is no longer here. What waits for one of its steps is told.
    fn forget(&self, run: Uuid) {
        let forgotten = self.runs.lock().remove(&run);
        if let Some(run) = forgotten {
            run.end("its run ended");
        }
    }

    /// Have the host of `run` hold the files `config`'s container is to see,
    /// and answer their digest. They are sent once, for the run's first
    /// container that sees them.
    async fn files_on_host(
        &self,
        run: &Run,
        config: &ContainerStepConfig,
    ) -> Result<String, String> {
        let mut on_host = run.files.lock().await;
        if let Some(tree) = on_host.as_ref() {
            return Ok(tree.clone());
        }
        let source = self.tree_files.get().ok_or(NO_TREE_SERVICE)?;
        let tenant = config.tenant_id.as_ref();
        let tenant = tenant.ok_or("the step names no tenant to read its run's files as")?;
        let turn = self.sending.acquire().await;
        let _turn = turn.map_err(|_| "this server sends no files any more")?;
        if run.over.is_cancelled() {
            return Err("its run ended".to_string());
        }
        let files = source.verified_files_of(tenant, run.id).await?;
        let (tree, parts) = RunFiles::in_parts(run.id, files)?;
        for part in &parts {
            if run.over.is_cancelled() {
                return Err("its run ended".to_string());
            }
            run.orders.files(&run.edge, part).await?;
        }
        *on_host = Some(tree.clone());
        Ok(tree)
    }

    /// Run `config`'s container on its run's host, within the step's own time
    /// where that has an end, `ends_at`. The host is not told of the end: it
    /// is given what is left as the container's limit, which it counts from
    /// the container's start, and is told to stop it at the end, also while it
    /// still pulls the image. Nothing of the container is read after its end;
    /// if something is one day, that has to have its time beside this one.
    async fn run_on_host(
        &self,
        config: &ContainerStepConfig,
        ends_at: Option<tokio::time::Instant>,
    ) -> Result<ContainerEnd, ContainerStepError> {
        let failed = ContainerStepError::DockerError;
        let run = self
            .run_of_step(config)
            .ok_or_else(|| failed("the step is on no edge run's network".to_string()))?;
        let step = Uuid::new_v4();
        let order = order_of(run.id, step, config).map_err(failed)?;
        let secrets = order.output.secrets.keys().cloned().collect();
        let (log, of_run) = (self.secret_log.as_ref(), run.id.to_string());
        record_before_sending(log, &run.edge, Some(&of_run), &secrets)
            .await
            .map_err(|e| failed(e.to_string()))?;
        let (end, ended) = oneshot::channel();
        {
            let mut state = run.state.lock();
            if state.over {
                let edge = run.edge.node_id;
                return Err(failed(format!("the run on edge host {edge} is over")));
            }
            state.secrets.extend(config.output.secrets.clone());
            // Known before the host is asked: the end of a short step may
            // come before the host's word that it took it.
            state.steps.insert(
                step,
                Step {
                    execution: config.execution_id.0,
                    stopping: false,
                    end,
                },
            );
        }
        // However this ends but by the container's own end, the host is told
        // to stop it: it may have taken an order whose answer was lost.
        let mut unfinished = Unfinished(Some((run.clone(), step)));
        // What the host says is not taken to be free of the step's secrets.
        let on_host = |why: String| {
            // Cut after that, so that no half of a secret is left.
            let why = told(&scrub_lines(&why, &config.output.secrets));
            failed(format!("on edge host {}: {why}", run.edge.node_id))
        };
        let mut order = order;
        if let Some(tree) = &mut order.tree {
            tree.sha256 = self.files_on_host(&run, config).await.map_err(on_host)?;
            // Sending them takes a while, and a stop meanwhile found no
            // container on the host.
            if !run.still_wants(step) {
                return Err(on_host("it was stopped before it started".to_string()));
            }
        }
        let limit = order.timeout_secs.map(Duration::from_secs);
        let limit = limit_from_now(limit, ends_at)?;
        order.timeout_secs = limit.map(|limit| limit.as_secs().max(1));
        run.orders.run(&run.edge, &order).await.map_err(on_host)?;
        let ended = match order.timeout_secs {
            None => ended.await,
            Some(timeout_secs) => {
                let within = Duration::from_secs(timeout_secs) + BEFORE_IT_STARTS;
                let within = match ends_at {
                    Some(at) => {
                        within.min(at.saturating_duration_since(tokio::time::Instant::now()))
                    }
                    None => within,
                };
                tokio::time::timeout(within, ended)
                    .await
                    .map_err(|_| ContainerStepError::TimeoutExpired { timeout_secs })?
            }
        };
        let ended = ended.map_err(|_| on_host("its run ended".to_string()))?;
        let ended = ended.map_err(on_host)?;
        unfinished.0 = None;
        match ended.error {
            Some(why) => Err(on_host(why)),
            None => Ok(kept_here(ended, &config.output)),
        }
    }
}

impl Run {
    /// End every step and service the run still has, with `why`.
    fn end(&self, why: &str) {
        let (steps, link, stand_in) = {
            let mut state = self.state.lock();
            state.over = true;
            for service in state.services.values() {
                service.end(why.to_string());
            }
            let steps = std::mem::take(&mut state.steps);
            (steps, state.link.take(), state.stand_in.take())
        };
        self.over.cancel();
        if let Some(mux) = link {
            mux.close();
        }
        for step in steps.into_values() {
            let _ = step.end.send(Err(why.to_string()));
        }
        drop(stand_in);
    }

    /// Whether `step`, which its host has not been given yet, is still to
    /// run. One that is not is forgotten.
    fn still_wants(&self, step: Uuid) -> bool {
        let mut state = self.state.lock();
        let wanted = state.steps.get(&step).is_some_and(|step| !step.stopping);
        if !wanted {
            state.steps.remove(&step);
        }
        wanted
    }

    /// `mux`'s stream dropped: unless another is there, wait for one.
    fn dropped(self: &Arc<Self>, mux: &Arc<Mux>) {
        let streams = {
            let mut state = self.state.lock();
            if !state.link.as_ref().is_some_and(|now| Arc::ptr_eq(now, mux)) {
                return;
            }
            state.link = None;
            self.up.send_replace(false);
            state.streams
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let run = self.clone();
        runtime.spawn(async move {
            tokio::time::sleep(run.reconnect_within).await;
            {
                let state = run.state.lock();
                if state.over || state.streams != streams {
                    return;
                }
            }
            let secs = run.reconnect_within.as_secs();
            warn!(run = %run.id, edge = %run.edge.node_id, secs, "an edge run is lost: its host's stream did not come back");
            run.end(&format!("the host's stream was down for {secs}s"));
            // It most likely cannot hear this; it counts the time itself.
            let _ = run.orders.close(&run.edge, run.id).await;
        });
    }

    /// Stop `step`. Answers once the host took the stop, or, for a host that
    /// does not hear it now, once that is noted; the step then ends here.
    async fn stop(&self, step: Uuid) {
        let up = {
            let mut state = self.state.lock();
            match state.steps.get_mut(&step) {
                Some(step) if step.stopping => return,
                Some(step) => step.stopping = true,
                None => {}
            }
            state.link.is_some()
        };
        if up {
            let asked = tokio::time::timeout(STOPS_WITHIN, self.orders.stop(&self.edge, step));
            if matches!(asked.await, Ok(Ok(()))) {
                return;
            }
        }
        let unheard = {
            let mut state = self.state.lock();
            if !state.over {
                state.owed_stops.insert(step);
            }
            state.steps.remove(&step)
        };
        if let Some(step) = unheard {
            let why = "it was stopped while the host was not reachable";
            let _ = step.end.send(Err(why.to_string()));
        }
    }
}

/// A step whose end has not come. Dropped so, it is stopped.
struct Unfinished(Option<(Arc<Run>, Uuid)>);

impl Drop for Unfinished {
    fn drop(&mut self) {
        let (Some((run, step)), Ok(runtime)) =
            (self.0.take(), tokio::runtime::Handle::try_current())
        else {
            return;
        };
        runtime.spawn(async move { run.stop(step).await });
    }
}

/// A run joined to its host's stream. Dropping it says the stream is over.
pub struct Attached {
    run: Arc<Run>,
    stand_in: Arc<StandIn>,
    mux: Arc<Mux>,
    /// The containers whose ends came, for [`send_on`] to answer.
    ends: mpsc::Sender<Uuid>,
    sending: JoinHandle<()>,
}

impl Attached {
    /// Answers when this stream is to be closed: the run is over, or its host
    /// opened a newer one.
    pub async fn over(&self) {
        tokio::select! {
            _ = self.run.over.cancelled() => {}
            _ = self.mux.closed() => {}
        }
    }

    /// Take one message from the host; it never waits. On a violation the
    /// stream is to be closed.
    pub fn receive(&self, message: FromEdge) -> Result<(), Violation> {
        match message {
            FromEdge::Socket(frame) => {
                if let Some(opened) = self.mux.receive(frame)? {
                    let (stand_in, mux) = (self.stand_in.clone(), self.mux.clone());
                    tokio::spawn(async move { stand_in.connect(&mux, opened).await });
                }
            }
            FromEdge::ContainerEnded(end) => {
                let id = end.step;
                let step = {
                    let mut state = self.run.state.lock();
                    state.owed_stops.remove(&id);
                    if let Some(service) = state.services.get(&id) {
                        let edge = self.run.edge.node_id;
                        service.end(how_it_ended(edge, &end, &state.secrets));
                    }
                    state.steps.remove(&id)
                };
                if let Some(step) = step {
                    let _ = step.end.send(Ok(end));
                }
                // Answered also for a step nobody waits for: it is sent again
                // until it is. What does not fit is a host's that sends ends
                // and takes no answer; one that opens a stream again sends
                // them again.
                self.ends.try_send(id).map_err(|_| Violation::TooManyEnds)?;
            }
        }
        Ok(())
    }
}

impl Drop for Attached {
    fn drop(&mut self) {
        self.sending.abort();
        self.stand_in.detach(&self.mux);
        self.run.dropped(&self.mux);
    }
}

/// Send the ports the sidecar is to listen on, then each frame, each answer to
/// a container's end and each new list of ports, until the stream takes no
/// more.
async fn send_on(
    mut frames: mpsc::Receiver<Frame>,
    mut ended: mpsc::Receiver<Uuid>,
    mut listens: watch::Receiver<BTreeSet<Listen>>,
    out: mpsc::Sender<ToEdge>,
) {
    let mut message = ToEdge::Listens(listens.borrow_and_update().clone());
    loop {
        if out.send(message).await.is_err() {
            return;
        }
        message = tokio::select! {
            frame = frames.recv() => match frame {
                Some(frame) => ToEdge::Socket(frame),
                None => return,
            },
            Some(step) = ended.recv() => ToEdge::ContainerEndedReceived(step),
            Ok(()) = listens.changed() => ToEdge::Listens(listens.borrow_and_update().clone()),
        };
    }
}

/// `why`, a host's own words, as much of them as is told.
fn told(why: &str) -> String {
    if why.len() <= TOLD {
        return why.to_string();
    }
    format!("{} [...]", &why[..why.floor_char_boundary(TOLD)])
}

/// `end`, with its output kept as a hosted step's is whatever its host did
/// with it: bounded, and without the step's secrets. What a host kept as it
/// was told fits whole, so it is not cut twice.
fn kept_here(mut end: ContainerEnd, keep: &KeptOutput) -> ContainerEnd {
    let keep = KeptOutput {
        first: keep.first + keep.last + LEFT_OUT_LINE,
        last: 0,
        secrets: keep.secrets.clone(),
        live: keep.live.clone(),
    };
    for (text, stream) in [
        (&mut end.stdout, LogStream::Stdout),
        (&mut end.stderr, LogStream::Stderr),
    ] {
        let mut stream = StreamCapture::of(&keep, stream);
        stream.take(text.as_bytes());
        *text = stream.finish().text;
    }
    end
}

/// The run whose step network is named `network`.
pub(super) fn run_of_network(network: &str) -> Option<Uuid> {
    let (_, run) = network.rsplit_once('-')?;
    let run = Uuid::try_parse(run).ok()?;
    (RunNetwork::name_of(RunNetworkKind::Steps, run) == network).then_some(run)
}

/// The volume of its run that `mount` names, by the id the run's worker made
/// it with.
fn shared_of(mount: &ContainerVolumeMount) -> Result<OrderedShared, String> {
    let volume = Uuid::try_parse(&mount.name)
        .map_err(|_| format!("the volume {} is not carried to an edge host", mount.name))?;
    Ok(OrderedShared {
        volume,
        path: mount.mount_path.clone(),
        read_only: mount.read_only,
    })
}

/// The order for `config`'s container, or what of it an edge host is not
/// given yet. Nothing is left out unsaid.
fn order_of(run: Uuid, step: Uuid, config: &ContainerStepConfig) -> Result<ContainerOrder, String> {
    let not_yet = |what: &str| Err(format!("{what} is not carried to an edge host yet"));
    if config.registry_credentials.is_some() {
        return not_yet("a registry's credential");
    }
    let (trees, mut volumes): (Vec<_>, Vec<_>) = config
        .volumes
        .iter()
        .partition(|volume| volume.name == RUN_TREE_VOLUME);
    let shared: Vec<OrderedShared> = match config.workflow_execution_id {
        Some(of) if of == run => std::mem::take(&mut volumes)
            .into_iter()
            .map(shared_of)
            .collect::<Result<_, _>>()?,
        Some(_) if !volumes.is_empty() => return not_yet("another run's volume"),
        _ => Vec::new(),
    };
    if volumes.len() > 1 || volumes.iter().any(|volume| volume.read_only) {
        return not_yet("a volume other than the container's own");
    }
    let tree = match trees.as_slice() {
        [] => None,
        [_] if config.workflow_execution_id != Some(run) => {
            return Err(RUN_HOLDS_NO_TREE.to_string())
        }
        [tree] if !tree.read_only => {
            return Err(format!(
                "a run's files are read-only on an edge host: mount `{RUN_TREE_VOLUME}` with \
                 read_only: true"
            ))
        }
        [tree] => Some(OrderedTree {
            // Known once the host has them: `EdgeRuns::files_on_host`.
            sha256: String::new(),
            path: tree.mount_path.clone(),
        }),
        _ => return not_yet("more than one mount of a run's files"),
    };
    if !config.restore.is_empty() || !config.collect.is_empty() {
        return not_yet("a cache or an artifact");
    }
    let endpoint = config
        .run_endpoint
        .as_ref()
        .ok_or("the step has no address")?;
    let limits = config.resources.as_ref();
    let memory_bytes = match limits.and_then(|limits| limits.memory.as_deref()) {
        None => None,
        Some(text) => Some(
            parse_memory_string(text)
                .and_then(|bytes| u64::try_from(bytes).ok())
                .ok_or_else(|| format!("memory limit {text:?} is not readable"))?,
        ),
    };
    let order = ContainerOrder {
        run,
        step,
        service: None,
        image: config.image.clone(),
        entrypoint: config.entrypoint.clone(),
        command: config.command.clone(),
        env: config.env.clone().into_iter().collect(),
        workdir: config.workdir.clone(),
        volume: volumes.first().map(|volume| volume.mount_path.clone()),
        tree,
        shared,
        files: config
            .files
            .iter()
            .map(|file| OrderedFile {
                path: file.path.clone(),
                content: Bytes(file.content.clone()),
                mode: file.mode,
            })
            .collect(),
        stdin: config
            .stdin
            .as_ref()
            .map(|bytes| Bytes(bytes.expose().to_vec())),
        run_as_user: config.run_as_user.clone(),
        read_only_root_filesystem: config.read_only_root_filesystem,
        cpu_millis: limits.and_then(|limits| limits.cpu),
        memory_bytes,
        timeout_secs: limits
            .and_then(|limits| limits.timeout)
            .map(|t| t.as_secs().max(1)),
        address: endpoint.address,
        nal_address: endpoint.nal_address,
        output: OrderedOutput::of(&config.output),
    };
    match order.refusal() {
        Some(why) => Err(why),
        None => Ok(order),
    }
}

#[async_trait]
impl RunNetworkProvider for EdgeRuns {
    /// The host makes the first two networks when it is given the run, so that
    /// a host that is not there is found out once, and a further service
    /// network when it is joined ([`Self::connect`]).
    async fn create(
        &self,
        execution_id: Uuid,
        kind: RunNetworkKind,
        subnet: Option<Subnet>,
    ) -> Result<RunNetwork, RunNetworkError> {
        self.placed(execution_id)?;
        Ok(RunNetwork {
            name: RunNetwork::name_of(kind, execution_id),
            execution_id,
            kind,
            subnet,
        })
    }

    /// The end of the run's own two networks ends the run. A further service
    /// network goes by itself, and the run goes on. One whose host does not
    /// hear of it now goes with the run, or when the host makes it anew.
    async fn destroy(&self, network: &RunNetwork) -> Result<(), RunNetworkError> {
        let RunNetworkKind::FurtherServices(service) = network.kind else {
            self.forget(network.execution_id);
            return Ok(());
        };
        // The host removes a run that is over with all of its networks.
        let run = self.run(network.execution_id);
        let Some(run) = run.filter(|run| !run.over.is_cancelled()) else {
            return Ok(());
        };
        if let Err(why) = run.orders.leave(&run.edge, run.id, service).await {
            let why = told(&why);
            warn!(run = %run.id, edge = %run.edge.node_id, service, error = %why, "an edge host did not remove a service network; it goes with its run");
        }
        Ok(())
    }

    /// Have the host make a further service network, the run's sidecar on it.
    /// The sidecar is on the first two from its start.
    async fn connect(
        &self,
        network: &RunNetwork,
        _container: &str,
        _address: Option<Ipv4Addr>,
    ) -> Result<(), RunNetworkError> {
        let (RunNetworkKind::FurtherServices(service), Some(subnet)) =
            (network.kind, network.subnet)
        else {
            return Err(RunNetworkError::NotBuilt);
        };
        let run = self.placed(network.execution_id)?;
        let order = ServiceNetworkOrder {
            run: run.id,
            service,
            subnet,
        };
        let joined = run.orders.join(&run.edge, &order).await;
        joined.map_err(|why| {
            let why = told(&why);
            RunNetworkError::Runtime(format!("edge host {}: {why}", run.edge.node_id))
        })
    }

    /// The sidecar leaves a further service network as the host removes it.
    async fn disconnect(
        &self,
        network: &RunNetwork,
        _container: &str,
    ) -> Result<(), RunNetworkError> {
        match network.kind {
            RunNetworkKind::FurtherServices(_) => Ok(()),
            _ => Err(RunNetworkError::NotBuilt),
        }
    }
}

#[async_trait]
impl SidecarRuntime for EdgeRuns {
    /// The image and the user are the host's own choice and are not sent.
    async fn start(
        &self,
        execution_id: Uuid,
        _image: &str,
        _user: &str,
        run_dir: &Path,
        steps: &RunNetwork,
        services: &RunNetwork,
    ) -> Result<String, RunNetworkError> {
        let failed = |why: String| RunNetworkError::Runtime(why);
        let run = self.placed(execution_id)?;
        let (Some(steps), Some(services)) = (steps.subnet, services.subnet) else {
            return Err(failed("an edge run's networks have no subnet".to_string()));
        };
        let stand_in = StandIn::start(run_dir)
            .await
            .map_err(|e| failed(format!("an edge run's sockets: {e}")))?;
        run.state.lock().stand_in = Some(Arc::new(stand_in));
        let order = RunOrder {
            run: execution_id,
            steps,
            services,
        };
        let opened = async {
            run.orders.open(&run.edge, &order).await?;
            let mut up = run.up.subscribe();
            let waited = tokio::time::timeout(OPENS_WITHIN, up.wait_for(|up| *up));
            let is_up = matches!(waited.await, Ok(Ok(_)));
            is_up.then_some(()).ok_or_else(|| {
                format!(
                    "it took the run and opened no stream within {}s",
                    OPENS_WITHIN.as_secs()
                )
            })
        }
        .await;
        if let Err(why) = opened {
            self.forget(execution_id);
            // It may have made a part of the run before it failed.
            let _ = run.orders.close(&run.edge, execution_id).await;
            let why = told(&why);
            return Err(failed(format!("edge host {}: {why}", run.edge.node_id)));
        }
        Ok(execution_id.to_string())
    }

    async fn remove(&self, id: &str) -> Result<(), RunNetworkError> {
        let Some(run) = Uuid::try_parse(id).ok().and_then(|id| self.run(id)) else {
            return Ok(());
        };
        self.forget(run.id);
        run.orders.close(&run.edge, run.id).await.map_err(|why| {
            let why = told(&why);
            RunNetworkError::Runtime(format!(
                "edge host {} did not take the end of the run; it ends it itself once the run's \
                 stream has been down: {why}",
                run.edge.node_id
            ))
        })
    }
}

impl EdgeRuns {
    /// Run the step of `config`, whose own time ends at `ends_at` if that is
    /// given, and publish its start and its end.
    async fn run_step_until(
        &self,
        config: ContainerStepConfig,
        ends_at: Option<tokio::time::Instant>,
    ) -> Result<ContainerStepResult, ContainerStepError> {
        let (execution_id, step_name) = (config.execution_id, config.name.clone());
        let state_name = config.state_name.to_string();
        // Read before the step starts: at its end the run may be gone.
        let edge_id = self.run_of_step(&config).map(|run| run.edge.node_id.0);
        self.events
            .publish_container_run_event(ContainerRunEvent::ContainerRunStarted {
                execution_id,
                state_name: state_name.clone(),
                step_name: step_name.clone(),
                image: config.image.clone(),
                command: config.command.clone(),
                started_at: Utc::now(),
                edge_id,
            });
        let ended = self.run_on_host(&config, ends_at).await;
        let reason = match &ended {
            Ok(end) if end.exit_code == 0 => None,
            Ok(end) => Some(ContainerRunFailureReason::NonZeroExitCode {
                code: end.exit_code,
            }),
            Err(ContainerStepError::TimeoutExpired { timeout_secs }) => {
                Some(ContainerRunFailureReason::TimeoutExpired {
                    timeout_secs: *timeout_secs,
                })
            }
            Err(e) => Some(ContainerRunFailureReason::ResourceExhausted {
                detail: e.to_string(),
            }),
        };
        let event = match (reason, &ended) {
            (None, Ok(end)) => ContainerRunEvent::ContainerRunCompleted {
                execution_id,
                state_name,
                step_name,
                exit_code: end.exit_code,
                stdout_bytes: end.stdout.len() as u64,
                stderr_bytes: end.stderr.len() as u64,
                duration_ms: end.duration_ms,
                completed_at: Utc::now(),
                edge_id,
            },
            (reason, _) => ContainerRunEvent::ContainerRunFailed {
                execution_id,
                state_name,
                step_name,
                reason: reason.unwrap_or(ContainerRunFailureReason::NonZeroExitCode { code: -1 }),
                failed_at: Utc::now(),
                edge_id,
            },
        };
        self.events.publish_container_run_event(event);
        ended.map(|end| ContainerStepResult {
            exit_code: end.exit_code,
            stdout: end.stdout,
            stderr: end.stderr,
            duration_ms: end.duration_ms,
            collected: Vec::new(),
        })
    }
}

#[async_trait]
impl ContainerStepRunner for EdgeRuns {
    async fn run_step(
        &self,
        config: ContainerStepConfig,
    ) -> Result<ContainerStepResult, ContainerStepError> {
        self.run_step_until(config, None).await
    }

    async fn run_step_called(
        &self,
        config: ContainerStepConfig,
        _mounts: ExecutionId,
        call: Option<StepCall<'_>>,
    ) -> Result<ContainerStepResult, ContainerStepError> {
        self.run_step_until(config, call.and_then(|call| call.ends_at))
            .await
    }

    /// A step of `execution_id` running now, which no one has stopped yet.
    async fn find_step(&self, execution_id: ExecutionId) -> Option<String> {
        let runs: Vec<Arc<Run>> = self.runs.lock().values().cloned().collect();
        runs.iter().find_map(|run| {
            let state = run.state.lock();
            let mut steps = state.steps.iter();
            steps
                .find(|(_, step)| step.execution == execution_id.0 && !step.stopping)
                .map(|(id, _)| id.to_string())
        })
    }

    async fn remove_step(&self, container: &str) {
        let Ok(step) = Uuid::try_parse(container) else {
            return;
        };
        let runs: Vec<Arc<Run>> = self.runs.lock().values().cloned().collect();
        for run in runs {
            let has_it = run.state.lock().steps.contains_key(&step);
            if has_it {
                return run.stop(step).await;
            }
        }
    }
}

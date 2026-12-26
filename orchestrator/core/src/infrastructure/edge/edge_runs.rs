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

use super::run_network_mux::{End, Frame, Mux, Violation};
use super::run_stand_in::StandIn;
use crate::domain::edge_run::{
    Bytes, ContainerEnd, ContainerOrder, OrderedFile, OrderedOutput, RunOrder,
};
use crate::domain::events::{ContainerRunEvent, ContainerRunFailureReason};
use crate::domain::execution::ExecutionId;
use crate::domain::network_layer::{
    RunNetwork, RunNetworkError, RunNetworkKind, RunNetworkProvider, Subnet,
};
use crate::domain::runtime::{
    ContainerStepConfig, ContainerStepError, ContainerStepResult, ContainerStepRunner,
};
use crate::domain::workspace_secrets::scrub_lines;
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
use tokio::sync::{mpsc, oneshot, watch};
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

/// The orders a host is given, each a command under the orchestrator's seal.
/// `Ok` is the host's word that it took the order; an error is a sentence.
#[async_trait]
pub trait EdgeHostOrders: Send + Sync {
    /// Make the run's networks and sidecar, then open the run's stream.
    async fn open(&self, edge: Uuid, order: &RunOrder) -> Result<(), String>;
    /// Run a container. Its end comes on the run's stream.
    async fn run(&self, edge: Uuid, order: &ContainerOrder) -> Result<(), String>;
    /// Stop a container, whether or not the host has it.
    async fn stop(&self, edge: Uuid, step: Uuid) -> Result<(), String>;
    /// Remove everything of a run, whether or not the host has it.
    async fn close(&self, edge: Uuid, run: Uuid) -> Result<(), String>;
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
    orders: Arc<dyn EdgeHostOrders>,
    events: Arc<EventBus>,
    reconnect_within: Duration,
    runs: Mutex<HashMap<Uuid, Arc<Run>>>,
}

struct Run {
    id: Uuid,
    edge: Uuid,
    orders: Arc<dyn EdgeHostOrders>,
    reconnect_within: Duration,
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
            orders,
            events,
            reconnect_within,
            runs: Mutex::new(HashMap::new()),
        }
    }

    /// `run` is to run on `edge`. Said before its first container is placed;
    /// the end of its networks ends it.
    pub fn place(&self, run: Uuid, edge: Uuid) {
        self.runs.lock().entry(run).or_insert_with(|| {
            Arc::new(Run {
                id: run,
                edge,
                orders: self.orders.clone(),
                reconnect_within: self.reconnect_within,
                up: watch::Sender::new(false),
                over: CancellationToken::new(),
                state: Mutex::default(),
            })
        });
    }

    /// Join `run` to the stream its host opened, for as long as the answer
    /// is held. `edge` is the host that proved itself on the stream; what is
    /// to be sent goes to `out`.
    pub fn attach(
        &self,
        run: Uuid,
        edge: Uuid,
        out: mpsc::Sender<ToEdge>,
    ) -> Result<Attached, String> {
        // One sentence for a run that is not here and for another host's.
        let refused = || format!("edge host {edge} has no run {run} here");
        let run = self.run(run).filter(|run| run.edge == edge);
        let run = run.ok_or_else(refused)?;
        let (frames, waiting) = mpsc::channel(FRAMES);
        let mux = Arc::new(Mux::new(End::Orchestrator, frames));
        let (stand_in, owed) = {
            let mut state = run.state.lock();
            if state.over {
                return Err(refused());
            }
            let stand_in = state.stand_in.clone().ok_or_else(refused)?;
            state.streams += 1;
            state.link = Some(mux.clone());
            (stand_in, std::mem::take(&mut state.owed_stops))
        };
        stand_in.attach(mux.clone());
        run.up.send_replace(true);
        for step in owed {
            let run = run.clone();
            tokio::spawn(async move { run.stop(step).await });
        }
        info!(run = %run.id, %edge, "an edge run's stream is open");
        Ok(Attached {
            sending: tokio::spawn(send_on(waiting, stand_in.listens(), out.clone())),
            run,
            stand_in,
            mux,
            out,
        })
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

    async fn run_on_host(
        &self,
        config: &ContainerStepConfig,
    ) -> Result<ContainerEnd, ContainerStepError> {
        let failed = ContainerStepError::DockerError;
        let run = self
            .run_of_step(config)
            .ok_or_else(|| failed("the step is on no edge run's network".to_string()))?;
        let step = Uuid::new_v4();
        let order = order_of(run.id, step, config).map_err(failed)?;
        let (end, ended) = oneshot::channel();
        {
            let mut state = run.state.lock();
            if state.over {
                return Err(failed(format!("the run on edge host {} is over", run.edge)));
            }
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
            let why = scrub_lines(&why, &config.output.secrets);
            failed(format!("on edge host {}: {why}", run.edge))
        };
        run.orders.run(run.edge, &order).await.map_err(on_host)?;
        let ended = match order.timeout_secs {
            None => ended.await,
            Some(timeout_secs) => {
                let within = Duration::from_secs(timeout_secs) + BEFORE_IT_STARTS;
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
            None => Ok(ended),
        }
    }
}

impl Run {
    /// End every step the run still has, with `why`.
    fn end(&self, why: &str) {
        let (steps, link, stand_in) = {
            let mut state = self.state.lock();
            state.over = true;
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

    /// `mux`'s stream dropped: unless another is there, wait for one.
    fn dropped(self: &Arc<Self>, mux: &Arc<Mux>) {
        let streams = {
            let mut state = self.state.lock();
            if !state.link.as_ref().is_some_and(|now| Arc::ptr_eq(now, mux)) {
                return;
            }
            state.link = None;
            state.streams
        };
        self.up.send_replace(false);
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
            warn!(run = %run.id, edge = %run.edge, secs, "an edge run is lost: its host's stream did not come back");
            run.end(&format!("the host's stream was down for {secs}s"));
            // It most likely cannot hear this; it counts the time itself.
            let _ = run.orders.close(run.edge, run.id).await;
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
            let asked = tokio::time::timeout(STOPS_WITHIN, self.orders.stop(self.edge, step));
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
    out: mpsc::Sender<ToEdge>,
    sending: JoinHandle<()>,
}

impl Attached {
    /// Answers when the run is over: its stream is then to be closed.
    pub async fn over(&self) {
        self.run.over.cancelled().await;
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
                    state.steps.remove(&id)
                };
                if let Some(step) = step {
                    let _ = step.end.send(Ok(end));
                }
                // Answered also for a step nobody waits for: it is sent again
                // until it is.
                let out = self.out.clone();
                tokio::spawn(async move {
                    let _ = out.send(ToEdge::ContainerEndedReceived(id)).await;
                });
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

/// Send the ports the sidecar is to listen on, then each frame and each new
/// list of ports, until the stream takes no more.
async fn send_on(
    mut frames: mpsc::Receiver<Frame>,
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
            Ok(()) = listens.changed() => ToEdge::Listens(listens.borrow_and_update().clone()),
        };
    }
}

/// The run whose step network is named `network`.
fn run_of_network(network: &str) -> Option<Uuid> {
    let (_, run) = network.rsplit_once('-')?;
    let run = Uuid::try_parse(run).ok()?;
    (RunNetwork::name_of(RunNetworkKind::Steps, run) == network).then_some(run)
}

/// The order for `config`'s container, or what of it an edge host is not
/// given yet. Nothing is left out unsaid.
fn order_of(run: Uuid, step: Uuid, config: &ContainerStepConfig) -> Result<ContainerOrder, String> {
    let not_yet = |what: &str| Err(format!("{what} is not carried to an edge host yet"));
    if config.registry_credentials.is_some() {
        return not_yet("a registry's credential");
    }
    if config.workflow_execution_id.is_some() && !config.volumes.is_empty() {
        return not_yet("a workflow's volume");
    }
    if config.volumes.len() > 1 || config.volumes.iter().any(|volume| volume.read_only) {
        return not_yet("a volume other than the container's own");
    }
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
        image: config.image.clone(),
        entrypoint: config.entrypoint.clone(),
        command: config.command.clone(),
        env: config.env.clone().into_iter().collect(),
        workdir: config.workdir.clone(),
        volume: config
            .volumes
            .first()
            .map(|volume| volume.mount_path.clone()),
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
    /// The host makes both networks when it is given the run, so that a host
    /// that is not there is found out once.
    async fn create(
        &self,
        execution_id: Uuid,
        kind: RunNetworkKind,
        subnet: Option<Subnet>,
    ) -> Result<RunNetwork, RunNetworkError> {
        self.placed(execution_id)?;
        // Refused here, before there is a network whose removal would end
        // the run.
        if matches!(kind, RunNetworkKind::FurtherServices(_)) {
            return Err(RunNetworkError::Runtime(
                "a run on an edge host has one service at most".to_string(),
            ));
        }
        Ok(RunNetwork {
            name: RunNetwork::name_of(kind, execution_id),
            execution_id,
            kind,
            subnet,
        })
    }

    async fn destroy(&self, network: &RunNetwork) -> Result<(), RunNetworkError> {
        self.forget(network.execution_id);
        Ok(())
    }

    async fn connect(
        &self,
        _network: &RunNetwork,
        _container: &str,
        _address: Option<Ipv4Addr>,
    ) -> Result<(), RunNetworkError> {
        Err(RunNetworkError::NotBuilt)
    }

    async fn disconnect(
        &self,
        _network: &RunNetwork,
        _container: &str,
    ) -> Result<(), RunNetworkError> {
        Err(RunNetworkError::NotBuilt)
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
            run.orders.open(run.edge, &order).await?;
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
            let _ = run.orders.close(run.edge, execution_id).await;
            return Err(failed(format!("edge host {}: {why}", run.edge)));
        }
        Ok(execution_id.to_string())
    }

    async fn remove(&self, id: &str) -> Result<(), RunNetworkError> {
        let Some(run) = Uuid::try_parse(id).ok().and_then(|id| self.run(id)) else {
            return Ok(());
        };
        self.forget(run.id);
        run.orders.close(run.edge, run.id).await.map_err(|why| {
            RunNetworkError::Runtime(format!(
                "edge host {} did not take the end of the run; it ends it itself once the run's \
                 stream has been down: {why}",
                run.edge
            ))
        })
    }
}

#[async_trait]
impl ContainerStepRunner for EdgeRuns {
    async fn run_step(
        &self,
        config: ContainerStepConfig,
    ) -> Result<ContainerStepResult, ContainerStepError> {
        let (execution_id, step_name) = (config.execution_id, config.name.clone());
        let state_name = config.state_name.to_string();
        // Read before the step starts: at its end the run may be gone.
        let edge_id = self.run_of_step(&config).map(|run| run.edge);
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
        let ended = self.run_on_host(&config).await;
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

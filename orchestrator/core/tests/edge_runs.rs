// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The orchestrator's half of a run on an edge host (ADR-117, Update of
//! 2026-12-23; DEC-117 clauses 10 and 11; zaru ITEM-907), with a host played
//! by the test and the network layer's sockets in a real run directory.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use aegis_orchestrator_core::domain::edge::Enrolment;
use aegis_orchestrator_core::domain::edge_run::{
    ContainerEnd, ContainerOrder, OrderedShared, RunOrder,
};
use aegis_orchestrator_core::domain::edge_secrets::{EdgeSecretLog, SentSecret};
use aegis_orchestrator_core::domain::events::ContainerRunEvent;
use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::network_layer::{
    RunNetwork, RunNetworkKind, RunNetworkProvider, Subnet,
};
use aegis_orchestrator_core::domain::runtime::{
    ContainerResources, ContainerStepConfig, ContainerStepError, ContainerStepResult,
    ContainerStepRunner, ContainerVolumeMount, RunEndpoint, StepCall,
};
use aegis_orchestrator_core::domain::shared_kernel::{ImagePullPolicy, NodeId, TenantId};
use aegis_orchestrator_core::domain::step_log::{LiveOutput, LogStream, StepPhase};
use aegis_orchestrator_core::domain::step_output::{KeptOutput, StreamCapture};
use aegis_orchestrator_core::domain::workflow::StateName;
use aegis_orchestrator_core::domain::workspace_secrets::SecretRef;
use aegis_orchestrator_core::infrastructure::edge::edge_runs::{
    Attached, EdgeHostOrders, EdgeRuns, FromEdge, ToEdge,
};
use aegis_orchestrator_core::infrastructure::edge::run_network_mux::{End, Mux, Socket};
use aegis_orchestrator_core::infrastructure::event_bus::{DomainEvent, EventBus};
use aegis_orchestrator_core::infrastructure::network_layer::forwarder::Listen;
use aegis_orchestrator_core::infrastructure::network_layer::run::SidecarRuntime;
use chrono::DateTime;
use parking_lot::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;
use uuid::Uuid;

/// How long a run waits for its stream here.
const RECONNECT: Duration = Duration::from_millis(300);

/// An edge host that takes every order while it is reachable, and opens the
/// run's stream when it is given one.
#[derive(Default)]
struct Host {
    edge: Uuid,
    runs: OnceLock<Weak<EdgeRuns>>,
    unreachable: AtomicBool,
    /// What it is given cannot be recorded.
    unrecorded: AtomicBool,
    asked: Mutex<Vec<String>>,
    containers: Mutex<Vec<ContainerOrder>>,
    /// The parts of its files the host was sent.
    parts: Mutex<Vec<RunFiles>>,
    /// Whether the run's step is stopped while its files are on their way.
    stopped_at_files: AtomicBool,
    stream: Mutex<Option<Stream>>,
}

struct Stream {
    attached: Arc<Attached>,
    from_core: mpsc::Receiver<ToEdge>,
}

impl Host {
    /// The enrolment its runs are placed on.
    fn enrolled(&self) -> Enrolment {
        Enrolment {
            node_id: NodeId(self.edge),
            tenant_id: TenantId::consumer(),
            enrolled_at: DateTime::UNIX_EPOCH,
        }
    }

    fn attached(&self) -> Arc<Attached> {
        let stream = self.stream.lock();
        stream.as_ref().unwrap().attached.clone()
    }

    fn hears(&self, order: String) -> Result<(), String> {
        if self.unreachable.load(Ordering::SeqCst) {
            return Err("it is not connected".to_string());
        }
        self.asked.lock().push(order);
        Ok(())
    }

    fn open_stream(&self, run: Uuid) -> Result<(), String> {
        let runs = self.runs.get().unwrap().upgrade().unwrap();
        let (out, from_core) = mpsc::channel(16);
        let attached = Arc::new(runs.attach(run, &self.enrolled(), out)?);
        *self.stream.lock() = Some(Stream {
            attached,
            from_core,
        });
        Ok(())
    }

    fn has_heard(&self, order: &str) -> usize {
        self.asked.lock().iter().filter(|o| *o == order).count()
    }

    fn ends(&self, step: Uuid) {
        self.ends_with(step, None);
    }

    fn ends_with(&self, step: Uuid, error: Option<&str>) {
        let end = ContainerEnd {
            step,
            exit_code: 0,
            stdout: "done\n".to_string(),
            stderr: String::new(),
            duration_ms: 7,
            error: error.map(str::to_string),
        };
        let stream = self.stream.lock();
        let attached = &stream.as_ref().unwrap().attached;
        attached.receive(FromEdge::ContainerEnded(end)).unwrap();
    }
}

#[async_trait::async_trait]
impl EdgeHostOrders for Host {
    async fn open(&self, edge: &Enrolment, order: &RunOrder) -> Result<(), String> {
        assert_eq!(*edge, self.enrolled());
        self.hears(format!(
            "open {} {} {}",
            order.run, order.steps, order.services
        ))?;
        self.open_stream(order.run)
    }
    async fn run(&self, _edge: &Enrolment, order: &ContainerOrder) -> Result<(), String> {
        self.hears(format!("run {}", order.step))?;
        self.containers.lock().push(order.clone());
        Ok(())
    }
    async fn files(&self, edge: &Enrolment, part: &RunFiles) -> Result<(), String> {
        assert_eq!(*edge, self.enrolled());
        self.hears(format!("files {}", part.run))?;
        self.parts.lock().push(part.clone());
        if self.stopped_at_files.load(Ordering::SeqCst) {
            let runs = self.runs.get().unwrap().upgrade().unwrap();
            let step = runs.find_step(ExecutionId(part.run)).await.unwrap();
            runs.remove_step(&step).await;
        }
        Ok(())
    }
    async fn stop(&self, _edge: &Enrolment, step: Uuid) -> Result<(), String> {
        self.hears(format!("stop {step}"))
    }
    async fn close(&self, _edge: &Enrolment, run: Uuid) -> Result<(), String> {
        self.hears(format!("close {run}"))
    }
    async fn join(&self, edge: &Enrolment, order: &ServiceNetworkOrder) -> Result<(), String> {
        assert_eq!(*edge, self.enrolled());
        self.hears(format!(
            "join {} {} {}",
            order.run, order.service, order.subnet
        ))
    }
    async fn leave(&self, _edge: &Enrolment, run: Uuid, service: u32) -> Result<(), String> {
        self.hears(format!("leave {run} {service}"))
    }
}

/// The record of what the host is given, among what it was asked, in order.
#[async_trait::async_trait]
impl EdgeSecretLog for Host {
    async fn sending(
        &self,
        edge: &Enrolment,
        run: Option<&str>,
        secrets: &BTreeSet<String>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(!self.unrecorded.load(Ordering::SeqCst), "no room");
        assert_eq!(*edge, self.enrolled());
        self.asked
            .lock()
            .push(format!("record {} {secrets:?}", run.unwrap()));
        Ok(())
    }
    async fn sent(&self, _: &TenantId, _: &NodeId) -> anyhow::Result<Vec<SentSecret>> {
        Ok(vec![])
    }
}

/// A run placed and opened on `host`, the network layer played by the test.
struct Open {
    runs: Arc<EdgeRuns>,
    host: Arc<Host>,
    events: Arc<EventBus>,
    run: Uuid,
    sidecar: String,
    control: UnixStream,
    conn: UnixListener,
    dial: PathBuf,
    _dir: tempfile::TempDir,
}

async fn open() -> Open {
    let host = Arc::new(Host {
        edge: Uuid::new_v4(),
        ..Default::default()
    });
    let events = Arc::new(EventBus::new(64));
    let runs = EdgeRuns::new(host.clone(), events.clone(), RECONNECT).recording(host.clone());
    let runs = Arc::new(runs);
    host.runs.set(Arc::downgrade(&runs)).ok().unwrap();
    let run = Uuid::new_v4();
    runs.place(run, host.enrolled());

    let dir = tempfile::tempdir().unwrap();
    let control = UnixListener::bind(dir.path().join("control")).unwrap();
    let conn = UnixListener::bind(dir.path().join("conn")).unwrap();
    let network = |kind, subnet: &str| {
        let runs = runs.clone();
        let subnet = Subnet::parse(subnet).unwrap();
        async move { runs.create(run, kind, Some(subnet)).await.unwrap() }
    };
    let steps = network(RunNetworkKind::Steps, "10.90.0.0/28").await;
    let services = network(RunNetworkKind::Services, "10.90.0.16/28").await;
    let sidecar = runs
        .start(run, "an image", "0:0", dir.path(), &steps, &services)
        .await
        .unwrap();
    let (control, _) = control.accept().await.unwrap();
    Open {
        runs,
        host,
        events,
        run,
        sidecar,
        control,
        conn,
        dial: dir.path().join("dial"),
        _dir: dir,
    }
}

fn step(run: Uuid) -> ContainerStepConfig {
    ContainerStepConfig {
        name: "agent".to_string(),
        image: format!("ghcr.io/example/agent@sha256:{}", "a".repeat(64)),
        image_pull_policy: ImagePullPolicy::IfNotPresent,
        entrypoint: None,
        command: vec!["work".to_string()],
        stdin: None,
        env: HashMap::new(),
        workdir: Some("/workspace".to_string()),
        volumes: vec![ContainerVolumeMount {
            name: Uuid::new_v4().to_string(),
            mount_path: "/workspace".to_string(),
            read_only: false,
        }],
        resources: Some(ContainerResources {
            cpu: Some(500),
            memory: Some("512Mi".to_string()),
            timeout: Some(Duration::from_secs(60)),
        }),
        registry_credentials: None,
        tenant_id: None,
        execution_id: ExecutionId(run),
        state_name: StateName::new("HARNESS").unwrap(),
        read_only_root_filesystem: false,
        run_as_user: Some("1000:1000".to_string()),
        network_mode: None,
        run_endpoint: Some(RunEndpoint {
            network: RunNetwork::name_for(run),
            address: "10.90.0.3".parse().unwrap(),
            nal_address: "10.90.0.2".parse().unwrap(),
        }),
        workflow_execution_id: None,
        files: Vec::new(),
        restore: Vec::new(),
        collect: Vec::new(),
        output: KeptOutput::of_a_run_step(HashMap::new()),
    }
}

type Running = tokio::task::JoinHandle<Result<(i32, String), String>>;

/// Start `config` and answer once the host took it, with the host's id of it.
async fn started(open: &Open, config: ContainerStepConfig) -> (Running, Uuid) {
    let before = open.host.containers.lock().len();
    let runs = open.runs.clone();
    let running = tokio::spawn(async move {
        let ended = runs.run_step(config).await;
        ended
            .map(|r| (r.exit_code, r.stdout))
            .map_err(|e| e.to_string())
    });
    until(|| open.host.containers.lock().len() > before).await;
    let step = open.host.containers.lock()[before].step;
    (running, step)
}

async fn until(what: impl Fn() -> bool) {
    within(async {
        while !what() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
}

async fn within<F: std::future::Future>(what: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(10), what)
        .await
        .expect("in time")
}

#[tokio::test]
async fn a_step_runs_on_its_host_and_answers_its_end() {
    let open = open().await;
    let run = open.run;
    assert_eq!(
        open.host
            .has_heard(&format!("open {run} 10.90.0.0/28 10.90.0.16/28")),
        1
    );
    let (running, step) = started(&open, self::step(run)).await;
    let order = open.host.containers.lock()[0].clone();
    assert_eq!(
        (order.run, order.volume.as_deref()),
        (run, Some("/workspace"))
    );
    assert_eq!(order.memory_bytes, Some(512 * 1024 * 1024));
    assert_eq!(
        (order.cpu_millis, order.timeout_secs),
        (Some(500), Some(60))
    );

    // The host sends an end until it is told that it came.
    open.host.ends(step);
    open.host.ends(step);
    assert_eq!(
        within(running).await.unwrap(),
        Ok((0, "done\n".to_string()))
    );
    let mut stream = open.host.stream.lock().take().unwrap();
    let mut told = 0;
    while told < 2 {
        let message = within(stream.from_core.recv())
            .await
            .expect("the stream is open");
        told += usize::from(message == ToEdge::ContainerEndedReceived(step));
    }
    assert_eq!(open.host.has_heard(&format!("stop {step}")), 0);
}

/// Run `step`, limited to a minute, for a call whose own time ends in
/// `ends_in`.
fn called(
    open: &Open,
    ends_in: Duration,
) -> tokio::task::JoinHandle<Result<ContainerStepResult, ContainerStepError>> {
    let (runs, config) = (open.runs.clone(), step(open.run));
    let ends_at = Some(tokio::time::Instant::now() + ends_in);
    tokio::spawn(async move {
        let call = StepCall {
            call: "call-1",
            attempt: 1,
            ends_at,
        };
        let mounts = config.execution_id;
        runs.run_step_called(config, mounts, Some(call)).await
    })
}

/// A host counts a container's limit from its start, after the image is
/// pulled. So it is given no more than what is left of the step's own time.
#[tokio::test]
async fn a_host_is_given_what_is_left_of_a_steps_own_time() {
    let open = open().await;
    let running = called(&open, Duration::from_secs(30));
    until(|| !open.host.containers.lock().is_empty()).await;
    let order = open.host.containers.lock()[0].clone();
    let limit = order.timeout_secs.expect("a limit");
    assert!((20..=30).contains(&limit), "{limit} s");
    open.host.ends(order.step);
    assert_eq!(within(running).await.unwrap().unwrap().exit_code, 0);
}

/// A host that still pulls the image when the step's own time is over is told
/// to stop, so the container never starts there.
#[tokio::test]
async fn a_step_is_stopped_on_its_host_once_its_own_time_is_over() {
    let open = open().await;
    let running = called(&open, Duration::from_millis(1500));
    until(|| !open.host.containers.lock().is_empty()).await;
    let step = open.host.containers.lock()[0].step;
    let ended = within(running).await.unwrap();
    assert!(
        matches!(ended, Err(ContainerStepError::TimeoutExpired { .. })),
        "{ended:?}"
    );
    until(|| open.host.has_heard(&format!("stop {step}")) == 1).await;
}

/// A step whose own time is over is not sent to its host.
#[tokio::test]
async fn a_step_out_of_time_is_not_sent_to_its_host() {
    let open = open().await;
    let ended = within(called(&open, Duration::ZERO)).await.unwrap();
    assert!(
        matches!(ended, Err(ContainerStepError::TimeoutExpired { .. })),
        "{ended:?}"
    );
    assert!(open.host.containers.lock().is_empty());
}

/// What a step keeps of its output, and the values taken out of it first, go
/// to the host with its order: the host reads the output, and cuts it.
#[tokio::test]
async fn an_order_says_what_the_host_keeps_of_the_output() {
    let open = open().await;
    let mut config = step(open.run);
    let token = SecretRef::parse("deploy/key#token").unwrap();
    config.output = KeptOutput::of_a_run_step([(token, "hunter2".to_string())].into());
    let kept = (config.output.first as u64, config.output.last as u64);
    let (running, step) = started(&open, config).await;
    let order = open.host.containers.lock()[0].clone();
    assert_eq!((order.output.first, order.output.last), kept);
    let hidden = &order.output.secrets;
    assert_eq!(
        hidden.get("deploy/key#token").map(String::as_str),
        Some("hunter2")
    );
    open.host.ends(step);
    assert_eq!(
        within(running).await.unwrap(),
        Ok((0, "done\n".to_string()))
    );
}

/// What a host says of a failure is its own text. The step's secrets are
/// taken out of it before it is told or published, a value of several lines
/// line by line.
#[tokio::test]
async fn a_hosts_error_is_told_without_the_steps_secrets() {
    let open = open().await;
    let mut heard = open.events.subscribe();
    let mut config = step(open.run);
    let token = SecretRef::parse("deploy/key#token").unwrap();
    let value = "hunter2-first\nhunter2-second".to_string();
    config.output = KeptOutput::of_a_run_step([(token, value)].into());
    let (running, step) = started(&open, config).await;
    let error = "create it: hunter2-second is no name";
    open.host.ends_with(step, Some(error));

    let told = within(running).await.unwrap().unwrap_err();
    let published = within(async {
        loop {
            let event = heard.recv().await.expect("an event");
            if let DomainEvent::ContainerRun(
                failed @ ContainerRunEvent::ContainerRunFailed { .. },
            ) = event
            {
                return format!("{failed:?}");
            }
        }
    })
    .await;
    for text in [told, published] {
        assert!(!text.contains("hunter2"), "{text}");
        assert!(text.contains("[secret deploy/key#token]"), "{text}");
    }
}

/// What a host says of a failure is told in a few kilobytes at most, of a step
/// and of a service.
#[tokio::test]
async fn a_hosts_long_error_is_cut() {
    let open = open().await;
    let long = "no such image ".repeat(100_000);
    let (running, step) = started(&open, self::step(open.run)).await;
    open.host.ends_with(step, Some(&long));
    let of_step = within(running).await.unwrap().unwrap_err();
    let id = start_service(&open, &postgres()).await.unwrap();
    open.host
        .ends_with(Uuid::parse_str(&id).unwrap(), Some(&long));
    let of_service = end_of(&open, &id).await.expect("it did not start");
    for told in [of_step, of_service] {
        assert!(told.contains("no such image"));
        assert!(told.len() < 8 * 1024, "{} bytes were told", told.len());
    }
}

/// Which secrets a step's host is given is on record before the step is sent.
/// When it cannot be, the step is not sent; a step without a secret is.
#[tokio::test]
async fn a_steps_secrets_are_recorded_before_its_host_is_given_them() {
    let open = open().await;
    let with_secret = || {
        let token = SecretRef::parse("deploy/key#token").unwrap();
        let mut config = step(open.run);
        config.output = KeptOutput::of_a_run_step([(token, "hunter2".to_string())].into());
        config
    };
    let (running, id) = started(&open, with_secret()).await;
    open.host.ends(id);
    within(running).await.unwrap().unwrap();
    let asked = open.host.asked.lock().clone();
    let record = format!("record {} {{\"deploy/key#token\"}}", open.run);
    let at = |what: String| asked.iter().position(|asked| *asked == what);
    let (recorded, sent) = (at(record), at(format!("run {id}")));
    assert!(recorded.is_some() && recorded < sent, "{asked:?}");

    open.host.unrecorded.store(true, Ordering::SeqCst);
    let refused = within(open.runs.run_step(with_secret())).await;
    let refused = refused.expect_err("a refusal").to_string();
    assert!(refused.contains("could not be recorded"), "{refused}");
    assert!(!refused.contains("hunter2"), "{refused}");
    assert_eq!(open.host.containers.lock().len(), 1);

    let (running, id) = started(&open, step(open.run)).await;
    open.host.ends(id);
    within(running).await.unwrap().unwrap();
}

/// Every event of a step names the host it runs on, of one that succeeds too.
#[tokio::test]
async fn a_steps_events_name_the_host_it_runs_on() {
    let open = open().await;
    let mut heard = open.events.subscribe();
    let mut told = Vec::new();
    for error in [None, Some("the engine is gone")] {
        let (running, step) = started(&open, self::step(open.run)).await;
        open.host.ends_with(step, error);
        assert_eq!(within(running).await.unwrap().is_ok(), error.is_none());
        for _ in ["its start", "its end"] {
            told.push(match within(heard.recv()).await.expect("an event") {
                DomainEvent::ContainerRun(event) => match event {
                    ContainerRunEvent::ContainerRunStarted { edge_id, .. } => ("started", edge_id),
                    ContainerRunEvent::ContainerRunCompleted { edge_id, .. } => {
                        ("completed", edge_id)
                    }
                    ContainerRunEvent::ContainerRunFailed { edge_id, .. } => ("failed", edge_id),
                    other => panic!("no event of a step's start or end: {other:?}"),
                },
                other => panic!("no event of a step: {other:?}"),
            });
        }
    }
    let host = Some(open.host.edge);
    assert_eq!(
        told,
        [
            ("started", host),
            ("completed", host),
            ("started", host),
            ("failed", host)
        ]
    );
}

/// Clause 11: a container's connection comes to this run's network layer, the
/// layer's own connection to a service goes back, and the sidecar is asked
/// for the layer's ports.
#[tokio::test]
async fn a_runs_connections_pass_between_its_host_and_the_network_layer() {
    let mut open = open().await;
    let Stream {
        attached,
        mut from_core,
    } = open.host.stream.lock().take().unwrap();
    let (frames, mut from_edge) = mpsc::channel(16);
    let edge = Arc::new(Mux::new(End::Edge, frames));
    let (tell_opened, mut opened) = mpsc::unbounded_channel();
    let (tell_listens, mut listens) = mpsc::unbounded_channel();
    let to = edge.clone();
    let from_host = attached.clone();
    tokio::spawn(async move {
        while let Some(frame) = from_edge.recv().await {
            from_host.receive(FromEdge::Socket(frame)).unwrap();
        }
    });
    tokio::spawn(async move {
        while let Some(message) = from_core.recv().await {
            match message {
                ToEdge::Socket(frame) => {
                    if let Some(connection) = to.receive(frame).unwrap() {
                        let _ = tell_opened.send(connection);
                    }
                }
                ToEdge::Listens(ports) => drop(tell_listens.send(ports)),
                ToEdge::ContainerEndedReceived(_) => {}
            }
        }
    });

    open.control.write_all(b"udp 53\ntcp 3128\n").await.unwrap();
    let asked = BTreeSet::from([Listen::Udp(53), Listen::Tcp(3128)]);
    while within(listens.recv()).await.unwrap() != asked {}

    let (mut container, carried) = tokio::io::duplex(64);
    edge.open(Socket::Conn, carried).await.unwrap();
    let (mut layer, _) = within(open.conn.accept()).await.unwrap();
    container.write_all(b"ask").await.unwrap();
    let mut got = [0u8; 3];
    within(layer.read_exact(&mut got)).await.unwrap();
    assert_eq!(&got, b"ask");

    let mut layer = UnixStream::connect(&open.dial).await.unwrap();
    let connection = within(opened.recv()).await.unwrap();
    assert_eq!(connection.socket, Socket::Dial);
    let (mut service, carried) = tokio::io::duplex(64);
    edge.accept(connection, carried);
    layer.write_all(b"row").await.unwrap();
    within(service.read_exact(&mut got)).await.unwrap();
    assert_eq!(&got, b"row");
}

/// Clause 11: a run whose stream stays down past its setting is failed. One
/// whose stream is back in time goes on.
#[tokio::test]
async fn a_run_whose_stream_does_not_come_back_is_failed() {
    let open = open().await;
    let (running, _) = started(&open, step(open.run)).await;
    drop(open.host.stream.lock().take());
    tokio::time::sleep(RECONNECT / 3).await;
    open.host.open_stream(open.run).unwrap();
    tokio::time::sleep(RECONNECT * 2).await;
    assert!(
        !running.is_finished(),
        "a run with its stream back was failed"
    );

    drop(open.host.stream.lock().take());
    let failed = within(running).await.unwrap().unwrap_err();
    assert!(failed.contains("stream was down"), "{failed}");
    until(|| open.host.has_heard(&format!("close {}", open.run)) == 1).await;
    assert!(
        open.host.open_stream(open.run).is_err(),
        "a lost run was joined again"
    );
    let late = open.runs.run_step(step(open.run)).await.map(|_| ());
    assert!(late.unwrap_err().to_string().contains("is over"));
}

/// The terms agreed with ITEM-1984: a run's end asks for a step until none is
/// left, and stops each. The step's own call then answers, at once for a host
/// that is not reachable, which is told when it is back.
#[tokio::test]
async fn a_stopped_step_answers_whether_or_not_its_host_does() {
    let open = open().await;
    let execution = ExecutionId(open.run);
    let (heard, first) = started(&open, step(open.run)).await;
    assert_eq!(
        open.runs.find_step(execution).await,
        Some(first.to_string())
    );
    open.runs.remove_step(&first.to_string()).await;
    open.runs.remove_step(&first.to_string()).await;
    assert_eq!(open.host.has_heard(&format!("stop {first}")), 1);
    assert_eq!(open.runs.find_step(execution).await, None);
    open.host.ends(first);
    assert!(within(heard).await.unwrap().is_ok());

    let (unheard, second) = started(&open, step(open.run)).await;
    open.host.unreachable.store(true, Ordering::SeqCst);
    drop(open.host.stream.lock().take());
    open.runs.remove_step(&second.to_string()).await;
    let stopped = within(unheard).await.unwrap().unwrap_err();
    assert!(stopped.contains("was stopped"), "{stopped}");
    open.host.unreachable.store(false, Ordering::SeqCst);
    open.host.open_stream(open.run).unwrap();
    until(|| open.host.has_heard(&format!("stop {second}")) > 0).await;
}

use aegis_orchestrator_core::domain::edge_run::RunFiles;
use aegis_orchestrator_core::domain::run_tree::{
    checkout_digest, sha256_hex, CheckoutFile, RunTreeFiles,
};
use base64::Engine as _;

/// The verified files of the one run `run`.
struct Trees {
    run: Uuid,
    files: Vec<CheckoutFile>,
}

#[async_trait::async_trait]
impl RunTreeFiles for Trees {
    async fn verified_files_of(
        &self,
        tenant: &aegis_orchestrator_core::domain::shared_kernel::TenantId,
        run: Uuid,
    ) -> Result<Vec<CheckoutFile>, String> {
        assert_eq!(tenant.as_str(), "acme");
        assert_eq!(run, self.run);
        Ok(self.files.clone())
    }
}

fn files_of(sizes: &[usize]) -> Vec<CheckoutFile> {
    let file = |(i, size): (usize, &usize)| {
        let bytes = vec![b'a' + i as u8; *size];
        CheckoutFile {
            path: format!("src/{i}"),
            mode: "100644".to_string(),
            sha256: sha256_hex(&bytes),
            content_base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
        }
    };
    sizes.iter().enumerate().map(file).collect()
}

/// A workflow's step that sees its run's files at `/src`.
fn step_with_files(run: Uuid) -> ContainerStepConfig {
    let mut config = step(run);
    config.workflow_execution_id = Some(run);
    config.tenant_id =
        Some(aegis_orchestrator_core::domain::shared_kernel::TenantId::new("acme").unwrap());
    config.volumes = vec![ContainerVolumeMount {
        name: "tree".to_string(),
        mount_path: "/src".to_string(),
        read_only: true,
    }];
    config
}

/// Clause 10: the host is given a run's files, never a right to read them.
/// They come in parts, each naming the run and small enough to be sent once
/// it is signed, before the first container that sees them, and once.
#[tokio::test]
async fn a_runs_files_reach_its_host_once_and_before_its_container() {
    let open = open().await;
    let mib = 1024 * 1024;
    let files = files_of(&[mib, mib, mib, 10]);
    let tree = checkout_digest(
        files
            .iter()
            .map(|f| (f.path.as_str(), f.mode.as_str(), f.sha256.as_str())),
    );
    open.runs.set_tree_files(Arc::new(Trees {
        run: open.run,
        files: files.clone(),
    }));
    for _ in ["the first step", "the second"] {
        let (running, step) = started(&open, step_with_files(open.run)).await;
        open.host.ends(step);
        assert!(within(running).await.unwrap().is_ok());
    }

    let parts = open.host.parts.lock().clone();
    assert!(parts.len() > 1);
    let mut sent = Vec::new();
    for (i, part) in parts.iter().enumerate() {
        assert_eq!((part.run, &part.tree), (open.run, &tree));
        assert_eq!((part.first, part.last), (i == 0, i + 1 == parts.len()));
        // An order is signed as base64 of its JSON, in a message of 4 MiB.
        let signed = serde_json::to_vec(part).unwrap().len() / 3 * 4;
        assert!(signed < 4 * mib - 64 * 1024, "part {i} is {signed} bytes");
        sent.extend(part.files.clone());
    }
    assert_eq!(sent, files);
    let asked = open.host.asked.lock().clone();
    let of_files = format!("files {}", open.run);
    let last = asked.iter().rposition(|order| *order == of_files);
    let first_run = asked.iter().position(|order| order.starts_with("run "));
    assert!(last < first_run, "{asked:?}");
    for order in open.host.containers.lock().iter() {
        let seen = order.tree.as_ref().expect("its run's files");
        assert_eq!((&seen.sha256, seen.path.as_str()), (&tree, "/src"));
        assert_eq!(order.volume, None);
    }
}

/// A tree that takes a while to read, and counts how many are read at once.
#[derive(Default)]
struct SlowTrees {
    now: std::sync::atomic::AtomicUsize,
    most: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl RunTreeFiles for SlowTrees {
    async fn verified_files_of(
        &self,
        _: &aegis_orchestrator_core::domain::shared_kernel::TenantId,
        _: Uuid,
    ) -> Result<Vec<CheckoutFile>, String> {
        let now = self.now.fetch_add(1, Ordering::SeqCst) + 1;
        self.most.fetch_max(now, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(50)).await;
        self.now.fetch_sub(1, Ordering::SeqCst);
        Ok(files_of(&[10]))
    }
}

/// A run's files are held in memory while they are sent, so two runs send
/// theirs at once and the others wait.
#[tokio::test]
async fn two_runs_send_their_files_at_once_and_the_others_wait() {
    let open = open().await;
    let trees = Arc::new(SlowTrees::default());
    open.runs.set_tree_files(trees.clone());
    let sending: Vec<_> = (0..5)
        .map(|_| {
            let (runs, run) = (open.runs.clone(), Uuid::new_v4());
            runs.place(run, open.host.enrolled());
            tokio::spawn(async move { runs.run_step(step_with_files(run)).await.map(|_| ()) })
        })
        .collect();
    until(|| open.host.containers.lock().len() == 5).await;
    assert_eq!(trees.most.load(Ordering::SeqCst), 2);
    for run in sending {
        run.abort();
    }
}

/// Files a host cannot be given are refused in a sentence, and no container
/// starts without them.
#[tokio::test]
async fn a_step_whose_files_cannot_be_given_is_refused() {
    let without = open().await;
    let refused = without.runs.run_step(step_with_files(without.run)).await;
    let refused = refused.map(|_| ()).unwrap_err().to_string();
    assert!(
        refused.contains("no Carbon Forge tree service"),
        "{refused}"
    );
    assert!(without.host.containers.lock().is_empty());

    let open = open().await;
    open.runs.set_tree_files(Arc::new(Trees {
        run: open.run,
        files: files_of(&[10, 3 * 1024 * 1024]),
    }));
    let mut writable = step_with_files(open.run);
    writable.volumes[0].read_only = false;
    let mut of_no_run = step_with_files(open.run);
    of_no_run.workflow_execution_id = None;
    let mut twice = step_with_files(open.run);
    twice.volumes.push(ContainerVolumeMount {
        name: "tree".to_string(),
        mount_path: "/again".to_string(),
        read_only: true,
    });
    for (config, why) in [
        (writable, "read-only on an edge host"),
        (of_no_run, "holds no tree"),
        (twice, "more than one mount"),
        (step_with_files(open.run), "src/1"),
    ] {
        let refused = open.runs.run_step(config).await.map(|_| ()).unwrap_err();
        assert!(refused.to_string().contains(why), "{refused}");
    }
    assert!(open.host.parts.lock().is_empty());
    assert!(open.host.containers.lock().is_empty());
}

/// A step stopped while its files are on their way does not start after it.
#[tokio::test]
async fn a_step_stopped_before_its_files_are_there_never_starts() {
    let open = open().await;
    open.runs.set_tree_files(Arc::new(Trees {
        run: open.run,
        files: files_of(&[10]),
    }));
    open.host.stopped_at_files.store(true, Ordering::SeqCst);
    let stopped = within(open.runs.run_step(step_with_files(open.run))).await;
    let stopped = stopped.map(|_| ()).unwrap_err().to_string();
    assert!(stopped.contains("was stopped"), "{stopped}");
    assert!(open.host.containers.lock().is_empty());
}

/// A step whose caller went away is stopped on its host.
#[tokio::test]
async fn a_step_nobody_waits_for_is_stopped() {
    let open = open().await;
    let (running, step) = started(&open, step(open.run)).await;
    running.abort();
    until(|| open.host.has_heard(&format!("stop {step}")) == 1).await;
}

/// A run has one stream. A newer one ends the one before it, whose end then
/// takes nothing from the run.
#[tokio::test]
async fn a_newer_stream_ends_the_one_before_it() {
    let open = open().await;
    let (running, step) = started(&open, step(open.run)).await;
    let first = open.host.attached();
    open.host.open_stream(open.run).unwrap();
    within(first.over()).await;
    drop(first);
    tokio::time::sleep(RECONNECT * 2).await;
    let second = open.host.attached();
    let over = tokio::time::timeout(Duration::from_millis(50), second.over()).await;
    assert!(over.is_err(), "the newer stream was ended");
    open.host.ends(step);
    assert!(within(running).await.unwrap().is_ok());
}

/// Each end a host sends is answered. One that sends ends and takes no answer
/// has its stream closed, so what waits to be sent is bounded.
#[tokio::test]
async fn a_host_that_takes_no_answer_to_its_ends_loses_its_stream() {
    let open = open().await;
    let attached = open.host.attached();
    let sends_an_end = || {
        attached.receive(FromEdge::ContainerEnded(ContainerEnd {
            step: Uuid::new_v4(),
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
            duration_ms: 7,
            error: None,
        }))
    };
    let taken = (0..10_000).take_while(|_| sends_an_end().is_ok()).count();
    assert!((64..10_000).contains(&taken), "{taken} were taken");
}

/// What a host sends as a container's output is kept as a hosted step's is,
/// whatever the host did with it: bounded, and without the step's secrets.
/// What a host kept as it was told is not cut again.
#[tokio::test]
async fn a_hosts_output_is_bounded_and_free_of_secrets_here_too() {
    let open = open().await;
    let token = SecretRef::parse("deploy/key#token").unwrap();
    let keep = KeptOutput::of_a_run_step([(token, "hunter2-canary".to_string())].into());
    let most = keep.first + keep.last;
    let printed = |stdout: String| {
        let mut config = step(open.run);
        config.output = keep.clone();
        let open = &open;
        async move {
            let (running, step) = started(open, config).await;
            let end = ContainerEnd {
                step,
                exit_code: 0,
                stdout,
                stderr: String::new(),
                duration_ms: 7,
                error: None,
            };
            let taken = open.host.attached().receive(FromEdge::ContainerEnded(end));
            taken.unwrap();
            within(running).await.unwrap().unwrap().1
        }
    };
    let long = format!("hunter2-canary {}", "x".repeat(4 * most));
    let mut on_host = StreamCapture::of(&keep, LogStream::Stdout);
    on_host.take(long.as_bytes());
    let as_told = on_host.finish().text;
    assert!(as_told.len() > most, "it was cut");
    assert_eq!(printed(as_told.clone()).await, as_told);

    let kept = printed(long).await;
    assert!(kept.len() < 2 * most, "{} bytes were kept", kept.len());
    assert!(kept.starts_with("[secret deploy/key#token] x"));
    assert!(!kept.contains("hunter2"));
}

/// What a step's log is told, each text with its stream.
#[derive(Default)]
struct Told(Mutex<Vec<(LogStream, String)>>);

impl LiveOutput for Told {
    fn text(&self, stream: LogStream, text: &str) {
        self.0.lock().push((stream, text.to_string()));
    }
    fn begins_again(&self) {}
    fn phase(&self, _: StepPhase) {}
    fn container(&self, _: &str) {}
}

/// What a step on an edge host printed is in its log once it has ended, each
/// stream as its own and without the step's secrets.
#[tokio::test]
async fn a_hosts_output_reaches_the_steps_log() {
    let open = open().await;
    let log = Arc::new(Told::default());
    let token = SecretRef::parse("deploy/key#token").unwrap();
    let keep = KeptOutput::of_a_run_step([(token, "hunter2-canary".to_string())].into());
    let mut config = step(open.run);
    config.output = keep.told_to(log.clone());
    let (running, step) = started(&open, config).await;
    let end = ContainerEnd {
        step,
        exit_code: 0,
        stdout: "built\n".to_string(),
        stderr: "used hunter2-canary\n".to_string(),
        duration_ms: 7,
        error: None,
    };
    let taken = open.host.attached().receive(FromEdge::ContainerEnded(end));
    taken.unwrap();
    within(running).await.unwrap().unwrap();
    let of = |stream: LogStream| -> String {
        let told = log.0.lock();
        let texts = told.iter().filter(|(of, _)| *of == stream);
        texts.map(|(_, text)| text.as_str()).collect()
    };
    assert_eq!(of(LogStream::Stdout), "built\n");
    assert_eq!(of(LogStream::Stderr), "used [secret deploy/key#token]\n");
}

/// A run belongs to its own host, and a run that ended to none.
#[tokio::test]
async fn a_run_is_joined_by_its_own_host_alone() {
    let open = open().await;
    let join = |run, edge: Enrolment| {
        let (out, _) = mpsc::channel(1);
        open.runs.attach(run, &edge, out).map(|_| ())
    };
    let own = open.host.enrolled();
    let another = Enrolment {
        node_id: NodeId::new(),
        ..own.clone()
    };
    let of_another_tenant = Enrolment {
        tenant_id: TenantId::new("t-other").unwrap(),
        ..own.clone()
    };
    let enrolled_later = Enrolment {
        enrolled_at: own.enrolled_at + chrono::Duration::seconds(1),
        ..own.clone()
    };
    for (run, edge) in [
        (open.run, another),
        (open.run, of_another_tenant),
        (open.run, enrolled_later),
        (Uuid::new_v4(), own.clone()),
    ] {
        assert!(join(run, edge).unwrap_err().contains("has no run"));
    }

    let attached = open.host.attached();
    open.runs.remove(&open.sidecar).await.unwrap();
    within(attached.over()).await;
    assert_eq!(open.host.has_heard(&format!("close {}", open.run)), 1);
    assert!(join(open.run, own).is_err());
}

/// A step on an edge host gets every variable it declares, as a hosted step
/// does, whatever the name.
#[tokio::test]
async fn a_declared_variable_arrives_whatever_its_name() {
    let open = open().await;
    let mut config = step(open.run);
    let declared = [
        ("DATABASE_URL", "postgres://postgres@db/test"),
        ("AEGIS_TEST_DATABASE_URL", "postgres://postgres@db/other"),
    ];
    config.env = declared
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .into();
    let (running, step) = started(&open, config).await;
    let order = open.host.containers.lock()[0].clone();
    for (name, value) in declared {
        assert_eq!(order.env.get(name).map(String::as_str), Some(value));
    }
    open.host.ends(step);
    assert!(within(running).await.unwrap().is_ok());
}

/// DEC-117 clause 15: a run's service past its first has a network of its
/// own, which its host makes when it is asked. Its end, and one that could not
/// be made, end that network alone, and the run goes on.
#[tokio::test]
async fn a_further_service_network_comes_and_goes_and_the_run_goes_on() {
    let open = open().await;
    let run = open.run;
    let subnet = Subnet::parse("10.90.0.32/28").unwrap();
    let kind = RunNetworkKind::FurtherServices(2);
    let network = open.runs.create(run, kind, Some(subnet)).await.unwrap();
    let address = Some(subnet.nal_address());
    let joined = open.runs.connect(&network, &open.sidecar, address).await;
    joined.unwrap();
    let join = format!("join {run} 2 10.90.0.32/28");
    assert_eq!(open.host.has_heard(&join), 1);
    let left = open.runs.disconnect(&network, &open.sidecar).await;
    left.unwrap();
    open.runs.destroy(&network).await.unwrap();
    assert_eq!(open.host.has_heard(&format!("leave {run} 2")), 1);

    open.host.unreachable.store(true, Ordering::SeqCst);
    let refused = open.runs.connect(&network, &open.sidecar, address).await;
    assert!(refused.is_err());
    open.runs.destroy(&network).await.unwrap();
    open.host.unreachable.store(false, Ordering::SeqCst);

    let (running, step) = started(&open, self::step(run)).await;
    open.host.ends(step);
    assert!(within(running).await.unwrap().is_ok());
}

use aegis_orchestrator_core::application::state_services::ServiceContainers;
use aegis_orchestrator_core::domain::edge_run::ServiceNetworkOrder;
use aegis_orchestrator_core::domain::network_decision::InternalHosts;
use aegis_orchestrator_core::domain::network_event::{
    NetworkEvent, NetworkEventContext, NetworkEventSink,
};
use aegis_orchestrator_core::domain::network_layer::SubnetPool;
use aegis_orchestrator_core::domain::network_policy::NetworkPolicy;
use aegis_orchestrator_core::domain::workflow::ContainerService;
use aegis_orchestrator_core::infrastructure::edge::edge_runs::ServicesByRun;
use aegis_orchestrator_core::infrastructure::network_layer::nal::{
    ContainerBinding, SystemResolver,
};
use aegis_orchestrator_core::infrastructure::network_layer::run::{NalAttachment, RunNetworkLayer};

/// A database as a state declares it, which names no size.
fn postgres() -> ContainerService {
    ContainerService {
        name: "postgres".to_string(),
        image: format!("docker.io/library/postgres@sha256:{}", "b".repeat(64)),
        env: HashMap::from([("POSTGRES_PASSWORD".to_string(), "test".to_string())]),
        command: Vec::new(),
        ports: vec![5432],
        registry_credentials: None,
        network: None,
        resources: None,
    }
}

/// Start `service` on the second service network of `open`'s run.
async fn start_service(open: &Open, service: &ContainerService) -> Result<String, String> {
    let endpoint = RunEndpoint {
        network: RunNetwork::name_of(RunNetworkKind::FurtherServices(2), open.run),
        address: "10.90.0.35".parse().unwrap(),
        nal_address: "10.90.0.34".parse().unwrap(),
    };
    let state = StateName::new("TEST").unwrap();
    let (tenant, none) = (TenantId::consumer(), HashMap::new());
    open.runs
        .start_service(open.run, &tenant, &state, service, &endpoint, &none)
        .await
}

/// Why the service `id` of `open`'s run is no longer running, or `None`.
async fn end_of(open: &Open, id: &str) -> Option<String> {
    open.runs.exited(id, &HashMap::new()).await
}

/// A service runs on its run's host, on its own network and with limits. When
/// it ends early its state is told how, with its last output; it is no step
/// that a run's end asks for.
#[tokio::test]
async fn a_service_runs_on_its_runs_host_and_its_early_end_is_told() {
    let open = open().await;
    let id = start_service(&open, &postgres()).await.unwrap();
    let order = open.host.containers.lock()[0].clone();
    assert_eq!((order.run, order.service), (open.run, Some(2)));
    assert_eq!(order.step.to_string(), id);
    assert_eq!(order.timeout_secs, None);
    assert!(order.cpu_millis.is_some() && order.memory_bytes.is_some());
    assert_eq!(
        order.env.get("POSTGRES_PASSWORD").map(String::as_str),
        Some("test")
    );
    assert_eq!(end_of(&open, &id).await, None);
    assert_eq!(open.runs.find_step(ExecutionId(open.run)).await, None);

    open.host.ends(order.step);
    let told = end_of(&open, &id).await.expect("it ended");
    assert_eq!(told, "exited with code 0; its last output: done");
    open.runs.remove_service(&id).await;
    assert_eq!(open.host.has_heard(&format!("stop {id}")), 0);

    let id = start_service(&open, &postgres()).await.unwrap();
    let step = Uuid::parse_str(&id).unwrap();
    open.host.ends_with(step, Some("pull image: no space left"));
    let told = end_of(&open, &id).await.expect("it did not start");
    assert!(told.contains("no space left"), "{told}");
}

/// A service may print what a step of its run gave it. The run's secrets are
/// taken out of what is told of its end.
#[tokio::test]
async fn a_services_end_is_told_without_its_runs_secrets() {
    let open = open().await;
    let mut config = step(open.run);
    let token = SecretRef::parse("deploy/key#token").unwrap();
    config.output = KeptOutput::of_a_run_step([(token, "hunter2-canary".to_string())].into());
    let (running, step) = started(&open, config).await;
    let id = start_service(&open, &postgres()).await.unwrap();
    let service = Uuid::parse_str(&id).unwrap();
    let error = "no such role: hunter2-canary";
    open.host.ends_with(service, Some(error));
    let told = end_of(&open, &id).await.expect("it ended");
    assert!(told.contains("[secret deploy/key#token]"), "{told}");
    assert!(!told.contains("hunter2"), "{told}");
    open.host.ends(step);
    within(running).await.unwrap().unwrap();
}

/// The next service may be given the network and the address of one that is
/// removed, so a removal answers once the host says the container is gone.
#[tokio::test]
async fn a_removed_service_is_gone_before_its_place_is_given_back() {
    let open = open().await;
    let id = start_service(&open, &postgres()).await.unwrap();
    let removing = {
        let (runs, id) = (open.runs.clone(), id.clone());
        tokio::spawn(async move { runs.remove_service(&id).await })
    };
    until(|| open.host.has_heard(&format!("stop {id}")) == 1).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!removing.is_finished(), "its container may still be there");
    open.host.ends(Uuid::parse_str(&id).unwrap());
    within(removing).await.unwrap();
    within(open.runs.remove_service(&id)).await;
    assert_eq!(open.host.has_heard(&format!("stop {id}")), 1);
}

/// The services of a run that is lost are over with it.
#[tokio::test]
async fn a_lost_runs_service_is_told_as_ended() {
    let open = open().await;
    let id = start_service(&open, &postgres()).await.unwrap();
    drop(open.host.stream.lock().take());
    until(|| open.host.has_heard(&format!("close {}", open.run)) == 1).await;
    let told = end_of(&open, &id).await.expect("it is over");
    assert!(told.contains("stream was down"), "{told}");
    let late = start_service(&open, &postgres()).await.unwrap_err();
    assert!(late.contains("is over"), "{late}");
}

/// What a service on an edge host may not have is refused in a sentence, and
/// the host is not asked.
#[tokio::test]
async fn a_service_an_edge_host_may_not_run_is_refused_unasked() {
    let open = open().await;
    let mut by_tag = postgres();
    by_tag.image = "docker.io/library/postgres:17".to_string();
    let mut with_login = postgres();
    with_login.registry_credentials = Some("secret:registry/ours".to_string());
    let mut with_secret = postgres();
    let secret = "((secret.db/main#password))".to_string();
    with_secret
        .env
        .insert("POSTGRES_PASSWORD".to_string(), secret);
    for (service, why) in [
        (by_tag, "is not pinned"),
        (with_login, "registry"),
        (with_secret, "secret"),
    ] {
        let refused = start_service(&open, &service).await.unwrap_err();
        assert!(refused.contains(why), "{refused}");
    }
    assert!(open.host.containers.lock().is_empty());
}

struct NoEvents;

impl NetworkEventSink for NoEvents {
    fn record(&self, _: NetworkEvent) {}
}

/// The network layer over a run on an edge host: three services at once are on
/// three networks, a network whose service ended is used again, and the run's
/// end removes the further ones and closes the run.
#[tokio::test]
async fn three_services_of_a_run_are_on_three_networks_of_its_host() {
    let host = Arc::new(Host {
        edge: Uuid::new_v4(),
        ..Default::default()
    });
    let runs = EdgeRuns::new(host.clone(), Arc::new(EventBus::new(16)), RECONNECT);
    let runs = Arc::new(runs);
    host.runs.set(Arc::downgrade(&runs)).ok().unwrap();
    let run = Uuid::new_v4();
    runs.place(run, host.enrolled());
    let root = tempfile::tempdir().unwrap();
    let layer = RunNetworkLayer::new(
        runs.clone(),
        Some(runs.clone()),
        NalAttachment::Sidecar {
            image: "an image".to_string(),
            user: "0:0".to_string(),
            run_root: root.path().to_path_buf(),
        },
        SubnetPool::new(Subnet::parse("10.90.0.0/24").unwrap()).unwrap(),
        Arc::new(SystemResolver),
        InternalHosts::default(),
        Arc::new(NoEvents),
    );
    let place = || async {
        let binding = ContainerBinding {
            policy: NetworkPolicy::deny_all(),
            context: NetworkEventContext {
                tenant_id: TenantId::consumer().as_str().to_string(),
                execution_id: run,
                state_name: None,
                container_role: "service".to_string(),
                workload_identity: None,
            },
            peers: HashMap::new(),
        };
        let kind = RunNetworkKind::Services;
        let placed = layer.place(run, kind, binding, Duration::ZERO).await;
        placed.expect("the service is placed")
    };
    let (first, second, third) = (place().await, place().await, place().await);
    let networks = BTreeSet::from([&first.network, &second.network, &third.network]);
    assert_eq!(networks.len(), 3);
    let joins = || {
        let asked = host.asked.lock();
        asked.iter().filter(|o| o.starts_with("join ")).count()
    };
    assert_eq!(joins(), 2, "the first is made with the run");
    layer.release(run, second.address).await;
    assert_eq!(place().await.network, second.network);
    assert_eq!(joins(), 2);

    layer.end_run(run).await;
    let asked = host.asked.lock().clone();
    let at = |what: String| asked.iter().position(|order| *order == what);
    let closed = at(format!("close {run}"));
    assert!(closed.is_some(), "{asked:?}");
    for service in [2, 3] {
        let left = at(format!("leave {run} {service}"));
        assert!(left.is_some() && left < closed, "{asked:?}");
    }
}

/// This server's own engine, which only says what it was asked.
#[derive(Default)]
struct Hosted(Mutex<Vec<String>>);

#[async_trait::async_trait]
impl ServiceContainers for Hosted {
    async fn start_service(
        &self,
        run: Uuid,
        _: &TenantId,
        _: &StateName,
        _: &ContainerService,
        _: &RunEndpoint,
        _: &HashMap<SecretRef, String>,
    ) -> Result<String, String> {
        self.0.lock().push(format!("start {run}"));
        Ok("c".repeat(64))
    }
    async fn exited(&self, _: &str, _: &HashMap<SecretRef, String>) -> Option<String> {
        Some("hosted".to_string())
    }
    async fn remove_service(&self, id: &str) {
        self.0.lock().push(format!("remove {id}"));
    }
}

/// A state's services run where its run does: on the edge host it is placed
/// on, and on this server's own engine for any other run.
#[tokio::test]
async fn a_service_runs_where_its_run_is() {
    let open = open().await;
    let hosted = Arc::new(Hosted::default());
    let services = ServicesByRun::new(hosted.clone());
    services.set_edges(open.runs.clone());
    let start = |run: Uuid| {
        let services = &services;
        async move {
            let endpoint = RunEndpoint {
                network: RunNetwork::name_of(RunNetworkKind::Services, run),
                address: "10.90.0.19".parse().unwrap(),
                nal_address: "10.90.0.18".parse().unwrap(),
            };
            let (tenant, state) = (TenantId::consumer(), StateName::new("TEST").unwrap());
            let none = HashMap::new();
            services
                .start_service(run, &tenant, &state, &postgres(), &endpoint, &none)
                .await
                .unwrap()
        }
    };
    let other = Uuid::new_v4();
    let (on_edge, here) = (start(open.run).await, start(other).await);
    assert_eq!(open.host.containers.lock()[0].service, Some(1));
    assert_eq!(*hosted.0.lock(), [format!("start {other}")]);
    let none = HashMap::new();
    assert_eq!(services.exited(&on_edge, &none).await, None);
    let of_ours = services.exited(&here, &none).await;
    assert_eq!(of_ours.as_deref(), Some("hosted"));
    open.host.ends(Uuid::parse_str(&on_edge).unwrap());
    services.remove_service(&on_edge).await;
    services.remove_service(&here).await;
    assert_eq!(hosted.0.lock().len(), 2);
}

/// The steps of a run that name a volume of it are given the same one. The
/// host is told its id, and that is all it is told of our volume.
#[tokio::test]
async fn the_steps_of_a_run_are_given_the_volume_they_share() {
    let open = open().await;
    let volume = Uuid::new_v4();
    for read_only in [false, true] {
        let mut config = step(open.run);
        config.workflow_execution_id = Some(open.run);
        config.volumes = vec![ContainerVolumeMount {
            name: volume.to_string(),
            mount_path: "/out".to_string(),
            read_only,
        }];
        let (running, step) = started(&open, config).await;
        open.host.ends(step);
        assert!(within(running).await.unwrap().is_ok());
        let order = open.host.containers.lock().last().unwrap().clone();
        assert_eq!(order.volume, None);
        let path = "/out".to_string();
        assert_eq!(
            order.shared,
            [OrderedShared {
                volume,
                path,
                read_only
            }]
        );
    }
    let mut of_another = step(open.run);
    of_another.workflow_execution_id = Some(Uuid::new_v4());
    let refused = open.runs.run_step(of_another).await.map(|_| ());
    let refused = refused.unwrap_err().to_string();
    assert!(refused.contains("another run's volume"), "{refused}");
}

/// What an edge host is not given yet is refused in a sentence, and the host
/// is not asked.
#[tokio::test]
async fn what_is_not_carried_yet_is_refused() {
    let open = open().await;
    let mut with_login = step(open.run);
    with_login.registry_credentials = Some("secret:registry/ours".to_string());
    let mut of_workflow = step(open.run);
    of_workflow.workflow_execution_id = Some(open.run);
    of_workflow.volumes[0].name = "workspace".to_string();
    let mut by_tag = step(open.run);
    by_tag.image = "ghcr.io/example/agent:latest".to_string();
    for (config, why) in [
        (with_login, "a registry's credential is not carried"),
        (of_workflow, "the volume workspace is not carried"),
        (by_tag, "is not pinned"),
    ] {
        let refused = open.runs.run_step(config).await.map(|_| ()).unwrap_err();
        assert!(refused.to_string().contains(why), "{refused}");
    }
    assert!(open.host.containers.lock().is_empty());
}

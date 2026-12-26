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

use aegis_orchestrator_core::domain::edge_run::{ContainerEnd, ContainerOrder, RunOrder};
use aegis_orchestrator_core::domain::events::ContainerRunEvent;
use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::network_layer::{
    RunNetwork, RunNetworkKind, RunNetworkProvider, Subnet,
};
use aegis_orchestrator_core::domain::runtime::{
    ContainerResources, ContainerStepConfig, ContainerStepRunner, ContainerVolumeMount, RunEndpoint,
};
use aegis_orchestrator_core::domain::shared_kernel::ImagePullPolicy;
use aegis_orchestrator_core::domain::step_output::KeptOutput;
use aegis_orchestrator_core::domain::workflow::StateName;
use aegis_orchestrator_core::domain::workspace_secrets::SecretRef;
use aegis_orchestrator_core::infrastructure::edge::edge_runs::{
    Attached, EdgeHostOrders, EdgeRuns, FromEdge, ToEdge,
};
use aegis_orchestrator_core::infrastructure::edge::run_network_mux::{End, Mux, Socket};
use aegis_orchestrator_core::infrastructure::event_bus::{DomainEvent, EventBus};
use aegis_orchestrator_core::infrastructure::network_layer::forwarder::Listen;
use aegis_orchestrator_core::infrastructure::network_layer::run::SidecarRuntime;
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
    asked: Mutex<Vec<String>>,
    containers: Mutex<Vec<ContainerOrder>>,
    stream: Mutex<Option<Stream>>,
}

struct Stream {
    attached: Arc<Attached>,
    from_core: mpsc::Receiver<ToEdge>,
}

impl Host {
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
        let attached = Arc::new(runs.attach(run, self.edge, out)?);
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
    async fn open(&self, edge: Uuid, order: &RunOrder) -> Result<(), String> {
        assert_eq!(edge, self.edge);
        self.hears(format!(
            "open {} {} {}",
            order.run, order.steps, order.services
        ))?;
        self.open_stream(order.run)
    }
    async fn run(&self, _edge: Uuid, order: &ContainerOrder) -> Result<(), String> {
        self.hears(format!("run {}", order.step))?;
        self.containers.lock().push(order.clone());
        Ok(())
    }
    async fn stop(&self, _edge: Uuid, step: Uuid) -> Result<(), String> {
        self.hears(format!("stop {step}"))
    }
    async fn close(&self, _edge: Uuid, run: Uuid) -> Result<(), String> {
        self.hears(format!("close {run}"))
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
    let runs = Arc::new(EdgeRuns::new(host.clone(), events.clone(), RECONNECT));
    host.runs.set(Arc::downgrade(&runs)).ok().unwrap();
    let run = Uuid::new_v4();
    runs.place(run, host.edge);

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

/// A step whose caller went away is stopped on its host.
#[tokio::test]
async fn a_step_nobody_waits_for_is_stopped() {
    let open = open().await;
    let (running, step) = started(&open, step(open.run)).await;
    running.abort();
    until(|| open.host.has_heard(&format!("stop {step}")) == 1).await;
}

/// A run belongs to its own host, and a run that ended to none.
#[tokio::test]
async fn a_run_is_joined_by_its_own_host_alone() {
    let open = open().await;
    let join = |run, edge| {
        let (out, _) = mpsc::channel(1);
        open.runs.attach(run, edge, out).map(|_| ())
    };
    let (other_run, other_edge) = (Uuid::new_v4(), Uuid::new_v4());
    assert!(join(open.run, other_edge)
        .unwrap_err()
        .contains("has no run"));
    assert!(join(other_run, open.host.edge)
        .unwrap_err()
        .contains("has no run"));

    let attached = open.host.stream.lock().as_ref().unwrap().attached.clone();
    open.runs.remove(&open.sidecar).await.unwrap();
    within(attached.over()).await;
    assert_eq!(open.host.has_heard(&format!("close {}", open.run)), 1);
    assert!(join(open.run, open.host.edge).is_err());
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

/// A run's service past its first has a network of its own, which an edge
/// host does not make. It is refused, and the run goes on.
#[tokio::test]
async fn a_further_service_network_is_refused_and_the_run_goes_on() {
    let open = open().await;
    let subnet = Subnet::parse("10.90.0.32/28").unwrap();
    let kind = RunNetworkKind::FurtherServices(2);
    let refused = open.runs.create(open.run, kind, Some(subnet)).await;
    let refused = refused.map(|_| ()).unwrap_err().to_string();
    assert!(refused.contains("one service at most"), "{refused}");
    let (running, step) = started(&open, self::step(open.run)).await;
    open.host.ends(step);
    assert!(within(running).await.unwrap().is_ok());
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
    let mut by_tag = step(open.run);
    by_tag.image = "ghcr.io/example/agent:latest".to_string();
    for (config, why) in [
        (with_login, "a registry's credential is not carried"),
        (of_workflow, "a workflow's volume is not carried"),
        (by_tag, "is not pinned"),
    ] {
        let refused = open.runs.run_step(config).await.map(|_| ()).unwrap_err();
        assert!(refused.to_string().contains(why), "{refused}");
    }
    assert!(open.host.containers.lock().is_empty());
}

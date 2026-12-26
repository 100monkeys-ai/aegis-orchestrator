// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! An edge host's half of an isolated run (AEGIS ADR-117, Update of
//! 2026-12-23; DEC-117 clauses 10 and 11; zaru ITEM-907), against an engine
//! that records what it is asked. The clauses' own tests need a real edge
//! host; these show what the host asks its engine for, and in what order.

use aegis_orchestrator_core::domain::edge_run::{
    Bytes, ContainerOrder, OrderedFile, OrderedOutput, RunOrder,
};
use aegis_orchestrator_core::domain::network_layer::Subnet;
use aegis_orchestrator_core::infrastructure::edge::run_host::RunHost;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use uuid::Uuid;

/// One request the engine was sent: `METHOD path?query`, and its body.
#[derive(Clone)]
struct Asked {
    line: String,
    body: Vec<u8>,
}

/// A Docker-API engine that has every image, records each request and
/// answers it as if done.
#[derive(Clone, Default)]
struct Engine {
    asked: Arc<Mutex<Vec<Asked>>>,
    /// A request whose line holds this is answered 500.
    refuses: Arc<Mutex<Option<String>>>,
    /// The user its images name.
    image_user: Arc<Mutex<Option<String>>>,
    /// Whether a container writes and ends at once, or runs on.
    ends: bool,
    /// Whether the engine runs as root on its host.
    as_root: bool,
}

impl Engine {
    async fn serve(&self, socket: &Path) -> bollard::Docker {
        let listener = UnixListener::bind(socket).expect("bind the engine's socket");
        let engine = self.clone();
        tokio::spawn(async move {
            while let Ok((conn, _)) = listener.accept().await {
                tokio::spawn(engine.clone().answer(conn));
            }
        });
        bollard::Docker::connect_with_unix(
            socket.to_str().expect("a UTF-8 path"),
            10,
            bollard::API_DEFAULT_VERSION,
        )
        .expect("a client on the engine's socket")
    }

    async fn answer(self, mut conn: UnixStream) {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            match conn.read_u8().await {
                Ok(byte) => head.push(byte),
                Err(_) => return,
            }
        }
        let head = String::from_utf8_lossy(&head).to_string();
        let length = head
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, value)| value.trim().parse().ok())
            .unwrap_or(0);
        let mut body = vec![0u8; length];
        if conn.read_exact(&mut body).await.is_err() {
            return;
        }
        let request = head.lines().next().unwrap_or_default();
        let mut words = request.split(' ');
        let method = words.next().unwrap_or_default();
        let target = words.next().unwrap_or_default();
        // The client puts the API version first: `/v1.53/containers/...`.
        let path = target
            .strip_prefix("/v")
            .and_then(|rest| rest.find('/').map(|at| &rest[at..]))
            .unwrap_or(target);
        let line = format!("{method} {path}");
        self.asked.lock().push(Asked {
            line: line.clone(),
            body,
        });

        let refused = self
            .refuses
            .lock()
            .as_ref()
            .is_some_and(|part| line.contains(part.as_str()));
        if !refused && line.contains("/attach") {
            // As Podman answers: the stream's type is named in `Upgrade`.
            let reply = "HTTP/1.1 101 UPGRADED\r\nContent-Type: tcp\r\nConnection: Upgrade\r\nUpgrade: application/vnd.docker.multiplexed-stream\r\n\r\n";
            let _ = conn.write_all(reply.as_bytes()).await;
            if !self.ends {
                // A container that writes nothing and does not end.
                std::future::pending::<()>().await;
            }
            let mut frame = vec![1u8, 0, 0, 0, 0, 0, 0, 5];
            frame.extend_from_slice(b"done\n");
            let _ = conn.write_all(&frame).await;
            let _ = conn.shutdown().await;
            return;
        }
        let mut kind = "application/json";
        let (status, body) = if refused {
            (
                "500 Internal Server Error",
                json_of(json!({"message": "refused"})),
            )
        } else if line.starts_with("GET /info") {
            // A profile's own name says nothing of the engine.
            let mut options = vec!["name=seccomp,profile=/etc/rootless.json"];
            if !self.as_root {
                options.push("name=rootless");
            }
            ("200 OK", json_of(json!({"SecurityOptions": options})))
        } else if line.starts_with("GET /images/") {
            let user = self.image_user.lock().clone();
            (
                "200 OK",
                json_of(json!({"Id": "sha256:1", "Config": {"User": user}})),
            )
        } else if line.starts_with("POST /networks/create") {
            ("201 Created", json_of(json!({"Id": "n", "Warning": ""})))
        } else if line.starts_with("POST /networks/") {
            ("200 OK", Vec::new())
        } else if line.starts_with("POST /volumes/create") {
            let volume = json!({
                "Name": "v", "Driver": "local", "Mountpoint": "/v", "Labels": {},
                "Scope": "local", "Options": {}
            });
            ("201 Created", json_of(volume))
        } else if line.starts_with("GET /volumes") {
            let volume = json!({
                "Name": "left-volume", "Driver": "local", "Mountpoint": "/v", "Labels": {},
                "Scope": "local", "Options": {}
            });
            (
                "200 OK",
                json_of(json!({"Volumes": [volume], "Warnings": []})),
            )
        } else if line.starts_with("POST /containers/create") {
            ("201 Created", json_of(json!({"Id": "c", "Warnings": []})))
        } else if line.starts_with("GET /containers/json") {
            ("200 OK", json_of(json!([{"Id": "left-container"}])))
        } else if line.contains("/logs") {
            if !self.ends {
                // A container that writes nothing and does not end.
                std::future::pending::<()>().await;
            }
            kind = "application/octet-stream";
            let mut frame = vec![1u8, 0, 0, 0, 0, 0, 0, 5];
            frame.extend_from_slice(b"done\n");
            ("200 OK", frame)
        } else if line.contains("/wait") {
            ("200 OK", json_of(json!({"StatusCode": 0})))
        } else if line.starts_with("GET /containers/") {
            ("200 OK", json_of(json!({"Config": {"Tty": false}})))
        } else if line.contains("/archive") {
            ("200 OK", Vec::new())
        } else {
            ("204 No Content", Vec::new())
        };
        let mut reply = format!("HTTP/1.1 {status}\r\nConnection: close\r\n");
        if !status.starts_with("204") {
            reply.push_str(&format!(
                "Content-Type: {kind}\r\nContent-Length: {}\r\n",
                body.len()
            ));
        }
        reply.push_str("\r\n");
        let _ = conn.write_all(reply.as_bytes()).await;
        let _ = conn.write_all(&body).await;
        let _ = conn.shutdown().await;
    }

    fn lines(&self) -> Vec<String> {
        self.asked.lock().iter().map(|a| a.line.clone()).collect()
    }

    /// Where the first request starting with `start` is, in the order asked.
    fn at(&self, start: &str) -> usize {
        self.lines()
            .iter()
            .position(|line| line.starts_with(start))
            .unwrap_or_else(|| panic!("no {start} in {:#?}", self.lines()))
    }

    fn body_of(&self, start: &str) -> Vec<u8> {
        // Looked up before the lock is taken here: `at` takes it too.
        let at = self.at(start);
        self.asked.lock()[at].body.clone()
    }
}

fn json_of(value: Value) -> Vec<u8> {
    value.to_string().into_bytes()
}

struct Host {
    engine: Engine,
    host: Arc<RunHost>,
    root: std::path::PathBuf,
    _dir: tempfile::TempDir,
}

async fn host(ends: bool) -> Host {
    host_on(ends, false).await
}

/// A host whose engine is Podman, when `podman` says so.
async fn host_on(ends: bool, podman: bool) -> Host {
    let dir = tempfile::tempdir().expect("a directory");
    let engine = Engine {
        ends,
        ..Default::default()
    };
    let socket = dir.path().join("engine");
    let docker = engine.serve(&socket).await;
    let root = dir.path().join("runs");
    let image = "aegis-runtime:test".to_string();
    let host = RunHost::new(docker, root.clone(), image, podman.then_some(socket))
        .await
        .expect("a host");
    Host {
        engine,
        host: Arc::new(host),
        root,
        _dir: dir,
    }
}

fn run_order(run: Uuid) -> RunOrder {
    RunOrder {
        run,
        steps: Subnet::parse("10.90.0.0/28").unwrap(),
        services: Subnet::parse("10.90.0.16/28").unwrap(),
    }
}

fn container_order(run: Uuid) -> ContainerOrder {
    ContainerOrder {
        run,
        step: Uuid::new_v4(),
        image: format!("ghcr.io/example/agent@sha256:{}", "a".repeat(64)),
        entrypoint: None,
        command: vec!["work".to_string()],
        env: [("TASK".to_string(), "one".to_string())].into(),
        workdir: Some("/workspace".to_string()),
        volume: Some("/workspace".to_string()),
        files: vec![OrderedFile {
            path: "/workspace/task.md".to_string(),
            content: Bytes(b"the task".to_vec()),
            mode: 0o644,
        }],
        stdin: None,
        run_as_user: Some("1000:1000".to_string()),
        read_only_root_filesystem: false,
        cpu_millis: Some(1500),
        memory_bytes: Some(512 * 1024 * 1024),
        timeout_secs: Some(30),
        address: "10.90.0.5".parse().unwrap(),
        nal_address: "10.90.0.2".parse().unwrap(),
        output: OrderedOutput {
            first: 1024,
            last: 1024,
            secrets: Default::default(),
        },
    }
}

/// Open `run`, the sidecar played by a connection to its control socket.
async fn open(host: &Host, run: Uuid) {
    let control = host.root.join(run.simple().to_string()).join("control");
    let sidecar = tokio::spawn(async move {
        loop {
            if let Ok(stream) = UnixStream::connect(&control).await {
                return stream;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    host.host
        .open(&run_order(run))
        .await
        .map(|_| ())
        .expect("the run opens");
    sidecar.await.expect("the sidecar connected");
}

/// Clause 10: a container of an edge run gets no path, engine socket or
/// credential of the host, and is on its run's network alone.
#[tokio::test]
async fn a_container_is_given_nothing_of_the_host() {
    let host = host(true).await;
    let run = Uuid::new_v4();
    open(&host, run).await;
    host.engine.asked.lock().clear();
    let order = container_order(run);
    let end = host.host.accept(order).expect("taken").run().await;
    assert_eq!(end.error, None);

    let body: Value =
        serde_json::from_slice(&host.engine.body_of("POST /containers/create")).unwrap();
    let given = &body["HostConfig"];
    let steps = format!("aegis-run-{}", run.simple());
    assert_eq!(given["NetworkMode"], json!(steps));
    assert_eq!(given["Dns"], json!(["10.90.0.2"]));
    assert_eq!(given["Privileged"], json!(false));
    assert_eq!(given["CapDrop"], json!(["ALL"]));
    assert_eq!(given["CapAdd"], json!([]));
    assert_eq!(given["SecurityOpt"], json!(["no-new-privileges"]));
    assert_eq!(given["NanoCpus"], json!(1_500_000_000_i64));
    assert_eq!(given["LogConfig"]["Type"], json!("json-file"));
    for absent in [
        "Binds",
        "Devices",
        "VolumesFrom",
        "ExtraHosts",
        "PortBindings",
    ] {
        assert!(
            given.get(absent).is_none_or(Value::is_null),
            "{absent}: {given}"
        );
    }
    let mounts = given["Mounts"].as_array().expect("its volume");
    assert_eq!(mounts.len(), 1, "{mounts:?}");
    assert_eq!(mounts[0]["Type"], json!("volume"));
    assert_eq!(mounts[0]["Target"], json!("/workspace"));
    let env = body["Env"].as_array().unwrap();
    assert!(
        env.contains(&json!("HTTPS_PROXY=http://10.90.0.2:3128")),
        "{env:?}"
    );
}

/// A container whose order names no user starts as its image does, and has
/// the capabilities of that user: none for one that is not root, and none
/// where the image cannot be read.
#[tokio::test]
async fn a_container_has_the_capabilities_of_the_user_its_image_names() {
    let given = |image_user: Option<&'static str>, readable: bool| async move {
        let host = host(true).await;
        let run = Uuid::new_v4();
        open(&host, run).await;
        *host.engine.image_user.lock() = image_user.map(String::from);
        if !readable {
            *host.engine.refuses.lock() = Some("GET /images/".to_string());
        }
        host.engine.asked.lock().clear();
        let mut order = container_order(run);
        order.run_as_user = None;
        let end = host.host.accept(order).expect("taken").run().await;
        assert_eq!(end.error, None);
        let body = host.engine.body_of("POST /containers/create");
        let body: Value = serde_json::from_slice(&body).unwrap();
        body["HostConfig"]["CapAdd"].clone()
    };
    assert_eq!(given(Some("node"), true).await, json!([]));
    assert_eq!(given(None, false).await, json!([]));
    let of_root = given(None, true).await;
    assert!(
        of_root.as_array().unwrap().contains(&json!("CHOWN")),
        "{of_root}"
    );
}

/// On Podman a run's networks are made through Podman's own API, as a node's
/// are: a container on one then asks the network layer itself for names.
#[tokio::test]
async fn on_podman_a_runs_networks_are_made_through_podmans_own_api() {
    let host = host_on(true, true).await;
    open(&host, Uuid::new_v4()).await;
    let lines = host.engine.lines();
    let made = |start: &str| lines.iter().filter(|l| l.starts_with(start)).count();
    assert_eq!(made("POST /libpod/networks/create"), 2, "{lines:#?}");
    assert_eq!(made("POST /networks/create"), 0, "{lines:#?}");
}

/// On an engine that runs as root a run's network has an address of the
/// host, and root in a container is the host's. Such an engine is refused, and
/// so is one that does not say, before anything is made.
#[tokio::test]
async fn a_host_whose_engine_is_not_rootless_is_refused() {
    for says_so in [true, false] {
        let dir = tempfile::tempdir().expect("a directory");
        let engine = Engine {
            as_root: says_so,
            ..Default::default()
        };
        if !says_so {
            *engine.refuses.lock() = Some("GET /info".to_string());
        }
        let docker = engine.serve(&dir.path().join("engine")).await;
        let root = dir.path().join("runs");
        let image = "aegis-runtime:test".to_string();
        let refused = RunHost::new(docker, root.clone(), image, None).await;
        let refused = refused.err().expect("refused").to_string();
        assert!(refused.contains("rootless"), "{refused}");
        assert!(!root.exists());
    }
}

/// An image that can change under its name is refused, and so is a run this
/// host does not have, before the engine is asked for anything.
#[tokio::test]
async fn what_the_host_may_not_run_is_refused_unasked() {
    let host = host(true).await;
    let run = Uuid::new_v4();
    let unknown = host
        .host
        .accept(container_order(run))
        .err()
        .expect("refused");
    assert!(unknown.contains("has no run"), "{unknown}");

    open(&host, run).await;
    host.engine.asked.lock().clear();
    let mut by_tag = container_order(run);
    by_tag.image = "ghcr.io/example/agent:latest".to_string();
    let refused = host.host.accept(by_tag).err().expect("refused");
    assert!(refused.contains("is not pinned"), "{refused}");
    assert!(host.engine.lines().is_empty(), "{:?}", host.engine.lines());
}

/// The volume is given to the container's user after its files are placed: a
/// file below it brings the directory itself, owned by root.
#[tokio::test]
async fn the_working_volume_belongs_to_the_containers_user() {
    let host = host(true).await;
    let run = Uuid::new_v4();
    open(&host, run).await;
    let order = container_order(run);
    let name = format!("aegis-edge-step-{}", order.step.simple());
    host.host.accept(order).expect("taken").run().await;

    let placed: Vec<Asked> = host
        .engine
        .asked
        .lock()
        .iter()
        .filter(|a| {
            a.line
                .starts_with(&format!("PUT /containers/{name}/archive"))
        })
        .cloned()
        .collect();
    assert_eq!(placed.len(), 2);
    let mut last = tar::Archive::new(placed[1].body.as_slice());
    let entry = last.entries().unwrap().next().unwrap().unwrap();
    assert_eq!(entry.path_bytes().as_ref(), b"./");
    assert_eq!(entry.header().uid().unwrap(), 1000);
    assert_eq!(entry.header().gid().unwrap(), 1000);
    let started = host.engine.at(&format!("POST /containers/{name}/start"));
    let lines = host.engine.lines();
    assert!(
        lines[started..]
            .iter()
            .all(|line| !line.starts_with("PUT ")),
        "{lines:#?}"
    );
}

/// Clause 10: the working volume is gone at the end, with the container.
#[tokio::test]
async fn a_container_that_ended_is_removed_with_its_volume() {
    let host = host(true).await;
    let run = Uuid::new_v4();
    open(&host, run).await;
    let order = container_order(run);
    let step = order.step;
    let end = host.host.accept(order).expect("taken").run().await;

    assert_eq!((end.step, end.exit_code), (step, 0));
    assert_eq!(end.stdout, "done\n");
    let container = host.engine.at(&format!(
        "DELETE /containers/aegis-edge-step-{}",
        step.simple()
    ));
    let volume = host.engine.at(&format!(
        "DELETE /volumes/aegis-edge-work-{}",
        step.simple()
    ));
    assert!(
        container < volume,
        "an engine keeps a volume that is in use"
    );
}

/// A stop ends a container that would run on, and is heard from the moment
/// the host took it. Said twice, or for a container that is gone, it does
/// nothing more.
#[tokio::test]
async fn a_stopped_container_is_removed_and_answers() {
    let host = host(false).await;
    let run = Uuid::new_v4();
    open(&host, run).await;

    let early = host.host.accept(container_order(run)).expect("taken");
    let again = container_order(run);
    let step = again.step;
    let running = host.host.accept(again.clone()).expect("taken");
    let twice = host.host.accept(again).err().expect("refused");
    assert!(twice.contains("already running"), "{twice}");

    let running = tokio::spawn(running.run());
    let started = format!("POST /containers/aegis-edge-step-{}/start", step.simple());
    while !host
        .engine
        .lines()
        .iter()
        .any(|line| line.starts_with(&started))
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    host.host.stop(step);
    host.host.stop(step);
    let end = tokio::time::timeout(Duration::from_secs(10), running)
        .await
        .expect("a stopped container answers")
        .unwrap();
    assert_eq!(end.exit_code, -1);
    assert!(end.error.unwrap().contains("stopped"));
    host.engine.at(&format!(
        "DELETE /containers/aegis-edge-step-{}",
        step.simple()
    ));
    host.host.stop(step);

    // Stopped between being taken and being run.
    let creates = |host: &Host| {
        let lines = host.engine.lines();
        lines
            .iter()
            .filter(|l| l.starts_with("POST /containers/create"))
            .count()
    };
    let before = creates(&host);
    let (closed, end) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(host.host.close(run), early.run())
    })
    .await
    .expect("both answer");
    assert_eq!(closed, Ok(()));
    assert!(end.error.is_some());
    assert_eq!(
        creates(&host),
        before,
        "a stopped container was made all the same"
    );
}

/// Update of 2026-12-23, item 7: on restart the daemon removes what it no
/// longer has a run for. What the engine would not remove is tried again at
/// the next start, and a directory that is no run's is left alone.
#[tokio::test]
async fn a_daemon_that_starts_removes_the_runs_left_here() {
    let host = host(true).await;
    let run = Uuid::new_v4();
    let left = host.root.join(run.simple().to_string());
    std::fs::create_dir(&left).unwrap();
    std::fs::create_dir(host.root.join("notes")).unwrap();

    *host.engine.refuses.lock() = Some("DELETE /networks/".to_string());
    assert_eq!(host.host.remove_left_runs().await, 0);
    assert!(left.exists(), "the record of a run still here was removed");

    *host.engine.refuses.lock() = None;
    host.engine.asked.lock().clear();
    assert_eq!(host.host.remove_left_runs().await, 1);
    let id = run.simple();
    let network = host.engine.at(&format!("DELETE /networks/aegis-run-{id}"));
    host.engine.at(&format!("DELETE /networks/aegis-svc-{id}"));
    host.engine.at("DELETE /volumes/left-volume");
    assert!(host.engine.at("DELETE /containers/left-container") < network);
    assert!(
        host.engine
            .at(&format!("DELETE /containers/aegis-nal-{id}"))
            < network
    );
    assert!(!left.exists());
    assert!(host.root.join("notes").exists());
}

/// A run that could not be opened leaves nothing, and an order for a run
/// already here does not remove the one that is.
#[tokio::test]
async fn a_run_that_does_not_open_leaves_nothing() {
    let host = host(true).await;
    let run = Uuid::new_v4();
    *host.engine.refuses.lock() = Some("POST /containers/create".to_string());
    assert!(host.host.open(&run_order(run)).await.is_err());
    host.engine
        .at(&format!("DELETE /networks/aegis-run-{}", run.simple()));
    assert!(!host.root.join(run.simple().to_string()).exists());

    *host.engine.refuses.lock() = None;
    open(&host, run).await;
    host.engine.asked.lock().clear();
    assert!(host.host.open(&run_order(run)).await.is_err());
    assert!(host.engine.lines().is_empty(), "{:?}", host.engine.lines());
    assert!(host.root.join(run.simple().to_string()).exists());
}

/// A host's first run finds no sidecar image there: it is pulled, not
/// refused.
#[tokio::test]
async fn a_hosts_first_run_pulls_the_sidecars_image() {
    let host = host(true).await;
    *host.engine.refuses.lock() = Some("GET /images/".to_string());
    open(&host, Uuid::new_v4()).await;
    let pull = host.engine.at("POST /images/create");
    assert!(host.engine.lines()[pull].contains("aegis-runtime"));
    assert!(pull < host.engine.at("POST /containers/create"));
}

/// A container's output is read from before its start, as a hosted step's
/// is, and what its order names as a secret is not in the host's answer.
#[tokio::test]
async fn an_output_is_read_from_the_start_without_the_orders_secrets() {
    let host = host(true).await;
    let run = Uuid::new_v4();
    open(&host, run).await;
    let mut order = container_order(run);
    order.output.secrets = [("deploy/key#token".to_string(), "done".to_string())].into();
    let name = format!("aegis-edge-step-{}", order.step.simple());
    let end = host.host.accept(order).expect("taken").run().await;

    assert_eq!(end.error, None);
    assert_eq!(end.stdout, "[secret deploy/key#token]\n");
    let attached = host.engine.at(&format!("POST /containers/{name}/attach"));
    assert!(attached < host.engine.at(&format!("POST /containers/{name}/start")));
}

/// An order that asks a host to keep more of an output than a host keeps, or
/// whose secret has no readable reference, is refused; the refusal quotes no
/// value.
#[test]
fn an_order_the_host_cannot_keep_to_is_refused() {
    let mut much = container_order(Uuid::new_v4());
    much.output.first = 1024 * 1024 + 1;
    let refused = much.refusal().expect("refused");
    assert!(refused.contains("keeps at most"), "{refused}");

    let mut unnamed = container_order(Uuid::new_v4());
    unnamed.output.secrets = [("no field".to_string(), "hunter2".to_string())].into();
    let refused = unnamed.refusal().expect("refused");
    assert!(
        refused.contains("PATH#FIELD") && !refused.contains("hunter2"),
        "{refused}"
    );
}

/// An order says which container it is in a log, and nothing it was given;
/// one with a field this build does not know is refused.
#[test]
fn an_order_is_read_whole_and_logged_without_its_secrets() {
    let mut order = container_order(Uuid::new_v4());
    order.env.insert("TOKEN".to_string(), "hunter2".to_string());
    let logged = format!("{order:?}");
    assert!(
        !logged.contains("hunter2") && !logged.contains("TOKEN"),
        "{logged}"
    );

    let mut text = serde_json::to_value(&order).unwrap();
    assert!(serde_json::from_value::<ContainerOrder>(text.clone()).unwrap() == order);
    text["privileged"] = json!(true);
    assert!(serde_json::from_value::<ContainerOrder>(text).is_err());
}

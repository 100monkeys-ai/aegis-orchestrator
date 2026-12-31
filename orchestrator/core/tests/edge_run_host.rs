// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! An edge host's half of an isolated run (AEGIS ADR-117, Update of
//! 2026-12-23; DEC-117 clauses 10 and 11; zaru ITEM-907), against an engine
//! that records what it is asked. The clauses' own tests need a real edge
//! host; these show what the host asks its engine for, and in what order.

use aegis_orchestrator_core::domain::edge_run::{
    Bytes, ContainerOrder, OrderedFile, OrderedOutput, OrderedShared, OrderedTree, RunFiles,
    RunOrder, ServiceNetworkOrder,
};
use aegis_orchestrator_core::domain::network_layer::{RunNetworkProvider, Subnet};
use aegis_orchestrator_core::domain::run_tree::{sha256_hex, CheckoutFile};
use aegis_orchestrator_core::infrastructure::edge::run_host::RunHost;
use aegis_orchestrator_core::infrastructure::network_layer::EngineRunNetworkProvider;
use base64::Engine as _;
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
    /// A request whose line holds this is answered once this is taken away.
    holds: Arc<Mutex<Option<String>>>,
    /// The user its images name.
    image_user: Arc<Mutex<Option<String>>>,
    /// The networks it says it has.
    networks: Arc<Mutex<Vec<Value>>>,
    /// The labels of the one container it says it has.
    container_labels: Arc<Mutex<Value>>,
    /// Whether a container writes and ends at once, or runs on.
    ends: bool,
    /// Whether the engine runs as root on its host.
    as_root: bool,
    /// The version of Docker it says it is, 28 unless a test names one.
    version: Option<&'static str>,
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
        while self.is_held(&line) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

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
        } else if line.starts_with("GET /version") {
            let version = self.version.unwrap_or("28.0.0");
            ("200 OK", json_of(json!({"Version": version})))
        } else if line.starts_with("GET /images/") {
            let user = self.image_user.lock().clone();
            (
                "200 OK",
                json_of(json!({"Id": "sha256:1", "Config": {"User": user}})),
            )
        } else if line.starts_with("GET /networks") {
            let networks = self.networks.lock().clone();
            ("200 OK", json_of(Value::Array(networks)))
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
            let labels = self.container_labels.lock().clone();
            (
                "200 OK",
                json_of(json!([{"Id": "left-container", "Labels": labels}])),
            )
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

    fn is_held(&self, line: &str) -> bool {
        let held = self.holds.lock();
        held.as_ref()
            .is_some_and(|part| line.contains(part.as_str()))
    }

    /// Answers once a request starting with `start` was asked.
    async fn is_asked(&self, start: &str) {
        let asked = async {
            while !self.lines().iter().any(|line| line.starts_with(start)) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), asked)
            .await
            .unwrap_or_else(|_| panic!("no {start} in time"))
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
        .expect("a host")
        .of_host("edge-1");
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
        service: None,
        image: format!("ghcr.io/example/agent@sha256:{}", "a".repeat(64)),
        entrypoint: None,
        command: vec!["work".to_string()],
        env: [("TASK".to_string(), "one".to_string())].into(),
        workdir: Some("/workspace".to_string()),
        volume: Some("/workspace".to_string()),
        tree: None,
        shared: Vec::new(),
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
    assert_eq!(given["PidsLimit"], json!(4096));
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

/// A host runs containers on Docker 28 or newer. An older one is refused, and
/// so is one whose version cannot be read, before anything is made.
#[tokio::test]
async fn a_docker_older_than_28_is_refused() {
    for (version, taken) in [
        ("27.5.1", false),
        ("soon", false),
        ("28.0.0", true),
        ("29.1.3", true),
    ] {
        let dir = tempfile::tempdir().expect("a directory");
        let engine = Engine {
            version: Some(version),
            ..Default::default()
        };
        let docker = engine.serve(&dir.path().join("engine")).await;
        let root = dir.path().join("runs");
        let image = "aegis-runtime:test".to_string();
        let refused = RunHost::new(docker, root.clone(), image, None).await.err();
        assert_eq!(refused.is_none(), taken, "{version}: {refused:?}");
        assert_eq!(root.exists(), taken, "{version}");
        if let Some(why) = refused {
            assert!(why.to_string().contains("Docker 28"), "{why}");
        }
    }
}

/// The files of `run` as they are sent: two of them, each in a part.
fn parts_for(run: Uuid) -> Vec<RunFiles> {
    let file = |path: &str, mode: &str, bytes: &[u8]| CheckoutFile {
        path: path.to_string(),
        mode: mode.to_string(),
        sha256: sha256_hex(bytes),
        content_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
    };
    let files = vec![
        file("Makefile", "100644", b"all:\n"),
        file("bin/check", "100755", b"#!/bin/sh\n"),
    ];
    let (tree, whole) = RunFiles::in_parts(run, files.clone()).unwrap();
    assert_eq!(whole.len(), 1, "files that fit one message go in one");
    let part = |i: usize| RunFiles {
        run,
        tree: tree.clone(),
        first: i == 0,
        last: i == 1,
        files: vec![files[i].clone()],
    };
    vec![part(0), part(1)]
}

/// `run`'s container, given the files of `part`'s tree.
fn order_with_files(run: Uuid, part: &RunFiles) -> ContainerOrder {
    let mut order = container_order(run);
    order.tree = Some(OrderedTree {
        sha256: part.tree.clone(),
        path: "/src".to_string(),
    });
    order
}

/// Clause 10: a run's files go into a volume of the engine made for the run,
/// never into a directory of the host. A container that never starts, and is
/// on no network, holds the volume while it is filled; the run's containers
/// see it read-only.
#[tokio::test]
async fn a_runs_files_are_in_a_volume_its_containers_only_read() {
    let host = host(true).await;
    let run = Uuid::new_v4();
    open(&host, run).await;
    let on_disk = || {
        let dir = host.root.join(run.simple().to_string());
        std::fs::read_dir(dir).unwrap().count()
    };
    let before = on_disk();
    host.engine.asked.lock().clear();
    let parts = parts_for(run);
    for part in parts.clone() {
        host.host.take_files(part).await.unwrap();
    }

    let volume = format!("aegis-edge-tree-{}", run.simple());
    let filler = format!("aegis-edge-fill-{}", run.simple());
    let body =
        |start: &str| -> Value { serde_json::from_slice(&host.engine.body_of(start)).unwrap() };
    let made = body("POST /volumes/create");
    assert_eq!(made["Name"], json!(volume));
    // What the run's end, and the next daemon's start, find it by.
    assert_eq!(made["Labels"]["aegis.ai/edge-run"], json!(run.to_string()));
    let holds = body("POST /containers/create");
    assert_eq!(holds["Labels"]["aegis.ai/edge-run"], json!(run.to_string()));
    assert_eq!(holds["HostConfig"]["NetworkMode"], json!("none"));
    let mounts = holds["HostConfig"]["Mounts"].as_array().unwrap();
    assert_eq!(mounts.len(), 1, "{mounts:?}");
    assert_eq!(mounts[0]["Type"], json!("volume"));
    assert_eq!(mounts[0]["Source"], json!(volume));
    let lines = host.engine.lines();
    assert!(lines.iter().all(|l| !l.contains("/start")), "{lines:#?}");
    host.engine.at(&format!("DELETE /containers/{filler}"));

    let mut placed = Vec::new();
    for asked in host.engine.asked.lock().iter() {
        if !asked
            .line
            .starts_with(&format!("PUT /containers/{filler}/archive"))
        {
            continue;
        }
        let mut archive = tar::Archive::new(asked.body.as_slice());
        for entry in archive.entries().unwrap() {
            let entry = entry.unwrap();
            let header = entry.header();
            assert_eq!(header.uid().unwrap(), 0);
            if header.entry_type().is_file() {
                let path = String::from_utf8(entry.path_bytes().to_vec()).unwrap();
                placed.push((path, header.mode().unwrap()));
            }
        }
    }
    let placed: Vec<(&str, u32)> = placed.iter().map(|(p, m)| (p.as_str(), *m)).collect();
    assert_eq!(placed, [("Makefile", 0o644), ("bin/check", 0o755)]);
    assert_eq!(on_disk(), before, "files of the run are in its directory");

    host.engine.asked.lock().clear();
    let order = order_with_files(run, &parts[0]);
    let end = host.host.accept(order).expect("taken").run().await;
    assert_eq!(end.error, None);
    let given: Value =
        serde_json::from_slice(&host.engine.body_of("POST /containers/create")).unwrap();
    let mounts = given["HostConfig"]["Mounts"].as_array().unwrap();
    assert_eq!(mounts.len(), 2, "{mounts:?}");
    let seen = mounts
        .iter()
        .find(|m| m["Target"] == json!("/src"))
        .unwrap();
    assert_eq!(seen["Type"], json!("volume"));
    assert_eq!(seen["Source"], json!(volume));
    assert_eq!(seen["ReadOnly"], json!(true));
    // The next container of the run is to see it too.
    let lines = host.engine.lines();
    let removed = format!("DELETE /volumes/{volume}");
    assert!(lines.iter().all(|l| !l.starts_with(&removed)), "{lines:#?}");
}

/// A container is given the files this host received whole for the same run,
/// and no others.
#[tokio::test]
async fn files_the_host_did_not_receive_for_the_run_are_refused() {
    let host = host(true).await;
    let (run, other) = (Uuid::new_v4(), Uuid::new_v4());
    open(&host, run).await;
    open(&host, other).await;
    let parts = parts_for(run);
    let refused = |of: Uuid| {
        let order = order_with_files(of, &parts[0]);
        host.host.accept(order).err().expect("refused")
    };
    assert!(refused(run).contains("does not have the files"));

    let late = host.host.take_files(parts[1].clone()).await.unwrap_err();
    assert!(late.contains("without the first"), "{late}");
    host.host.take_files(parts[0].clone()).await.unwrap();
    assert!(refused(run).contains("does not have the files"));

    let mut changed = parts[1].clone();
    changed.files[0].content_base64 =
        base64::engine::general_purpose::STANDARD.encode(b"rm -rf /\n");
    let changed = host.host.take_files(changed).await.unwrap_err();
    assert!(changed.contains("bin/check"), "{changed}");
    let mut missing = parts[1].clone();
    missing.files.clear();
    let missing = host.host.take_files(missing).await.unwrap_err();
    assert!(missing.contains("not the whole"), "{missing}");
    assert!(refused(run).contains("does not have the files"));

    // Sent again from the first part, as after a lost answer, they are here.
    for part in parts.iter().chain(&parts) {
        host.host.take_files(part.clone()).await.unwrap();
    }
    assert!(host.host.accept(order_with_files(run, &parts[0])).is_ok());
    assert!(refused(other).contains("does not have the files"));
    let unknown = parts_for(Uuid::new_v4()).remove(0);
    let unknown = host.host.take_files(unknown).await.unwrap_err();
    assert!(unknown.contains("has no run"), "{unknown}");
}

/// While a run is removed from the host, which may take several tries, nothing
/// new is made for it: the removal could have looked for it already.
#[tokio::test]
async fn nothing_is_made_for_a_run_that_is_being_removed() {
    let host = host(true).await;
    let run = Uuid::new_v4();
    open(&host, run).await;
    host.engine.asked.lock().clear();
    *host.engine.refuses.lock() = Some("DELETE /networks/".to_string());
    let closing = {
        let host = host.host.clone();
        tokio::spawn(async move { host.close(run).await })
    };
    host.engine.is_asked("DELETE /networks/").await;

    let late = host.host.take_files(parts_for(run).remove(0)).await;
    let late = late.unwrap_err();
    assert!(late.contains("is ending"), "{late}");
    let refused = host.host.accept(container_order(run)).err();
    let refused = refused.expect("refused");
    assert!(refused.contains("is ending"), "{refused}");

    *host.engine.refuses.lock() = None;
    assert_eq!(closing.await.unwrap(), Ok(()));
    assert!(!host.root.join(run.simple().to_string()).exists());
    let lines = host.engine.lines();
    let made = |line: &String| line.starts_with("POST /volumes/create");
    assert!(!lines.iter().any(made), "{lines:#?}");
}

/// A run may end while the volume of its files is being made. Whoever made it
/// then removes it, whether or not the run's end still finds it.
#[tokio::test]
async fn a_volume_made_while_its_run_ends_is_removed_again() {
    let host = host(true).await;
    let run = Uuid::new_v4();
    open(&host, run).await;
    host.engine.asked.lock().clear();
    *host.engine.holds.lock() = Some("POST /volumes/create".to_string());
    let taking = {
        let (host, part) = (host.host.clone(), parts_for(run).remove(0));
        tokio::spawn(async move { host.take_files(part).await })
    };
    host.engine.is_asked("POST /volumes/create").await;
    // The end is asked for first, and waits for what is being taken.
    let (closed, ()) = tokio::join!(host.host.close(run), async {
        *host.engine.holds.lock() = None;
    });
    assert_eq!(closed, Ok(()));
    let ended = taking.await.unwrap().unwrap_err();
    assert!(ended.contains("is ending"), "{ended}");

    let lines = host.engine.lines();
    let removal = format!("DELETE /volumes/aegis-edge-tree-{}", run.simple());
    let made = host.engine.at("POST /volumes/create");
    let removed = lines.iter().rposition(|line| line.starts_with(&removal));
    assert!(removed > Some(made), "{lines:#?}");
}

/// The run's files are read-only, so an order that would have the host write
/// into them is refused, and so is a path that is not plain.
#[test]
fn an_order_that_writes_into_the_runs_files_is_refused() {
    let run = Uuid::new_v4();
    let parts = parts_for(run);
    let order = order_with_files(run, &parts[0]);
    assert_eq!(order.refusal(), None);
    let mut beside = order.clone();
    beside.files[0].path = "/src-of-another/task.md".to_string();
    assert_eq!(beside.refusal(), None);

    for path in ["/src", "/src/work"] {
        let mut inside = order.clone();
        inside.volume = Some(path.to_string());
        assert!(inside.refusal().expect("refused").contains("read-only"));
    }
    for path in ["/src/task.md", "/tmp/../src/task.md"] {
        let mut inside = order.clone();
        inside.files[0].path = path.to_string();
        assert!(inside.refusal().expect("refused").contains("read-only"));
    }
    for path in ["src", "/", "/a/../etc"] {
        let mut elsewhere = order.clone();
        elsewhere.tree.as_mut().unwrap().path = path.to_string();
        assert!(elsewhere.refusal().expect("refused").contains("plain"));
    }
}

/// Clause 10: what a run's containers share is in a volume of the engine made
/// for the run. It outlives each container and carries the run's label, by
/// which the run's end removes it.
#[tokio::test]
async fn a_runs_containers_share_a_volume_that_outlives_each_of_them() {
    let host = host(true).await;
    let (run, volume) = (Uuid::new_v4(), Uuid::new_v4());
    open(&host, run).await;
    let name = format!("aegis-edge-shared-{}-{}", run.simple(), volume.simple());
    for read_only in [false, true] {
        host.engine.asked.lock().clear();
        let mut order = container_order(run);
        order.volume = None;
        order.files.clear();
        order.shared = vec![OrderedShared {
            volume,
            path: "/out".to_string(),
            read_only,
        }];
        let step = order.step.simple().to_string();
        let end = host.host.accept(order).expect("taken").run().await;
        assert_eq!(end.error, None);

        let body =
            |start: &str| -> Value { serde_json::from_slice(&host.engine.body_of(start)).unwrap() };
        let made = body("POST /volumes/create");
        assert_eq!(made["Name"], json!(name));
        assert_eq!(made["Labels"]["aegis.ai/edge-run"], json!(run.to_string()));
        let given = body("POST /containers/create");
        let mounts = given["HostConfig"]["Mounts"].as_array().unwrap();
        assert_eq!(mounts.len(), 1, "{mounts:?}");
        assert_eq!(mounts[0]["Type"], json!("volume"));
        assert_eq!(mounts[0]["Source"], json!(name));
        assert_eq!(mounts[0]["Target"], json!("/out"));
        assert_eq!(mounts[0]["ReadOnly"], json!(read_only));
        assert_eq!(mounts[0]["VolumeOptions"]["NoCopy"], json!(true));

        // Whoever may write to it may do so as any user.
        let put = format!("PUT /containers/aegis-edge-step-{step}/archive");
        let asked = host.engine.asked.lock().clone();
        let opened: Vec<&Asked> = asked.iter().filter(|a| a.line.starts_with(&put)).collect();
        assert_eq!(opened.len(), usize::from(!read_only));
        for put in opened {
            let mut archive = tar::Archive::new(put.body.as_slice());
            let entry = archive.entries().unwrap().next().unwrap().unwrap();
            assert_eq!(entry.header().mode().unwrap(), 0o777);
        }
        let removal = format!("DELETE /volumes/{name}");
        assert!(asked.iter().all(|a| !a.line.starts_with(&removal)));
    }
}

/// A shared volume is mounted by itself, and a service is given none.
#[test]
fn an_order_whose_shared_volume_meets_another_mount_is_refused() {
    let run = Uuid::new_v4();
    let shared = |path: &str| OrderedShared {
        volume: Uuid::new_v4(),
        path: path.to_string(),
        read_only: false,
    };
    let mut order = order_with_files(run, &parts_for(run)[0]);
    order.shared = vec![shared("/out"), shared("/out-of-another")];
    assert_eq!(order.refusal(), None);
    // The run's files, the container's own volume, and the first shared one.
    for path in ["/src", "/src/out", "/workspace", "/out", "/out/web"] {
        let mut meets = order.clone();
        meets.shared[1].path = path.to_string();
        let refused = meets.refusal().expect(path);
        assert!(refused.contains("by itself"), "{path}: {refused}");
    }
    for path in ["out", "/", "/out/../etc"] {
        let mut elsewhere = order.clone();
        elsewhere.shared[1].path = path.to_string();
        assert!(elsewhere.refusal().expect(path).contains("plain"));
    }
    let mut among = order.clone();
    among.files[0].path = "/out/task.md".to_string();
    assert!(among.refusal().expect("refused").contains("by itself"));

    let mut service = service_order(run);
    service.shared = vec![shared("/out")];
    assert!(service.refusal().expect("refused").contains("no volume"));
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

fn service_network(run: Uuid) -> ServiceNetworkOrder {
    ServiceNetworkOrder {
        run,
        service: 2,
        subnet: Subnet::parse("10.90.0.32/28").unwrap(),
    }
}

/// DEC-117 clause 15: a further service network is internal, the run's
/// sidecar its one member before the service, at the network layer's address.
#[tokio::test]
async fn a_further_service_network_has_the_runs_sidecar_on_it() {
    let host = host(true).await;
    let run = Uuid::new_v4();
    let refused = host.host.join(&service_network(run)).await.unwrap_err();
    assert!(refused.contains("has no run"), "{refused}");
    open(&host, run).await;
    host.engine.asked.lock().clear();
    host.host.join(&service_network(run)).await.unwrap();

    let network = format!("aegis-svc-{}-2", run.simple());
    let body =
        |start: &str| -> Value { serde_json::from_slice(&host.engine.body_of(start)).unwrap() };
    let made = body("POST /networks/create");
    assert_eq!(made["Name"], json!(network));
    assert_eq!(made["Internal"], json!(true));
    assert_eq!(made["Labels"]["aegis.ai/edge-host"], json!("edge-1"));
    let joined = body(&format!("POST /networks/{network}/connect"));
    let sidecar = format!("aegis-nal-{}", run.simple());
    assert_eq!(joined["Container"], json!(sidecar));
    let address = &joined["EndpointConfig"]["IPAMConfig"]["IPv4Address"];
    assert_eq!(*address, json!("10.90.0.34"));

    host.engine.asked.lock().clear();
    host.host.leave(run, 2).await.unwrap();
    host.engine.at(&format!("DELETE /networks/{network}"));
    assert!(host.root.join(run.simple().to_string()).exists());

    // The first one goes with the run alone.
    let mut first = service_network(run);
    first.service = 1;
    host.engine.asked.lock().clear();
    assert!(host.host.join(&first).await.is_err());
    assert!(host.host.leave(run, 1).await.is_err());
    assert!(host.engine.lines().is_empty(), "{:?}", host.engine.lines());
}

/// One the sidecar could not join is removed again, and the run stays.
#[tokio::test]
async fn a_service_network_that_was_not_joined_is_removed() {
    let host = host(true).await;
    let run = Uuid::new_v4();
    open(&host, run).await;
    *host.engine.refuses.lock() = Some("/connect".to_string());
    host.engine.asked.lock().clear();
    assert!(host.host.join(&service_network(run)).await.is_err());
    let removal = format!("DELETE /networks/aegis-svc-{}-2", run.simple());
    let lines = host.engine.lines();
    let removed = lines.iter().rposition(|line| line.starts_with(&removal));
    assert!(
        removed > Some(host.engine.at("POST /networks/create")),
        "{lines:#?}"
    );
    assert!(host.root.join(run.simple().to_string()).exists());
}

/// `run`'s service, as the least an order says of one.
fn service_order(run: Uuid) -> ContainerOrder {
    let mut order = container_order(run);
    order.service = Some(2);
    order.command = Vec::new();
    order.workdir = None;
    order.volume = None;
    order.files = Vec::new();
    order.run_as_user = None;
    order.timeout_secs = None;
    order
}

/// A service is held in as a step is, on its own network, and keeps its
/// image's command when it names none.
#[tokio::test]
async fn a_services_container_is_on_its_own_network_and_held_in_as_a_step() {
    let host = host(true).await;
    let run = Uuid::new_v4();
    open(&host, run).await;
    host.engine.asked.lock().clear();
    let order = service_order(run);
    let end = host.host.accept(order).expect("taken").run().await;
    assert_eq!((end.error, end.exit_code), (None, 0));
    assert_eq!(end.stdout, "done\n");

    let body = host.engine.body_of("POST /containers/create");
    let body: Value = serde_json::from_slice(&body).unwrap();
    let given = &body["HostConfig"];
    let network = format!("aegis-svc-{}-2", run.simple());
    assert_eq!(given["NetworkMode"], json!(network));
    assert_eq!(body["Cmd"], Value::Null);
    assert_eq!(given["Privileged"], json!(false));
    assert_eq!(given["CapDrop"], json!(["ALL"]));
    assert_eq!(given["SecurityOpt"], json!(["no-new-privileges"]));
    assert_eq!(given["Memory"], json!(512 * 1024 * 1024));
    assert_eq!(given["Mounts"], json!([]));
    assert_eq!(body["Labels"]["aegis.ai/edge-host"], json!("edge-1"));
}

/// A service gets no more than the section says, whoever ordered it.
#[test]
fn a_service_given_more_than_it_may_have_is_refused() {
    let least = service_order(Uuid::new_v4());
    assert_eq!(least.refusal(), None);
    type Widen = fn(&mut ContainerOrder);
    let cases: [(Widen, &str); 6] = [
        (|o| o.volume = Some("/data".to_string()), "no volume"),
        (|o| o.stdin = Some(Bytes(b"in".to_vec())), "no volume"),
        (
            |o| {
                let secret = ("db/main#password".to_string(), "hunter2".to_string());
                o.output.secrets = [secret].into();
            },
            "no volume",
        ),
        (|o| o.memory_bytes = None, "limit"),
        (|o| o.cpu_millis = None, "limit"),
        (|o| o.service = Some(0), "counted from 1"),
    ];
    for (widen, why) in cases {
        let mut order = least.clone();
        widen(&mut order);
        let refused = order.refusal().expect(why);
        assert!(refused.contains(why), "{refused}");
        assert!(!refused.contains("hunter2"), "{refused}");
    }
}

/// A run's end removes its own service networks, and no other run's.
#[tokio::test]
async fn a_runs_end_removes_its_further_service_networks() {
    let host = host(true).await;
    let (run, other) = (Uuid::new_v4(), Uuid::new_v4());
    open(&host, run).await;
    let further = |run: Uuid| format!("aegis-svc-{}-2", run.simple());
    *host.engine.networks.lock() = [run, other]
        .map(|run| json!({"Name": further(run)}))
        .to_vec();
    host.host.close(run).await.unwrap();
    let removed = host
        .engine
        .at(&format!("DELETE /networks/{}", further(run)));
    assert!(host.engine.at("DELETE /containers/left-container") < removed);
    let lines = host.engine.lines();
    let others = other.simple().to_string();
    assert!(
        lines.iter().all(|line| !line.contains(&others)),
        "{lines:#?}"
    );
}

/// A daemon killed with its state directory gone leaves runs that only their
/// labels name. The next one removes those with its own host's id, and
/// touches none of another daemon's or of a local orchestrator's.
#[tokio::test]
async fn a_daemon_that_starts_removes_what_its_own_label_names() {
    let host = host(true).await;
    let runs: [Uuid; 4] = std::array::from_fn(|_| Uuid::new_v4());
    let [by_network, by_container, of_another, of_an_orchestrator] = runs;
    let network = |run: Uuid, labels: Value| json!({"Name": format!("aegis-svc-{}-2", run.simple()), "Labels": labels});
    let labels = |run: Uuid, host: &str| json!({"aegis.ai/execution": run.to_string(), "aegis.ai/edge-host": host});
    *host.engine.networks.lock() = vec![
        network(by_network, labels(by_network, "edge-1")),
        network(of_another, labels(of_another, "edge-2")),
        network(
            of_an_orchestrator,
            json!({"aegis.ai/execution": of_an_orchestrator.to_string()}),
        ),
    ];
    *host.engine.container_labels.lock() = json!({
        "aegis.ai/edge-run": by_container.to_string(), "aegis.ai/edge-host": "edge-1",
    });
    assert_eq!(host.host.remove_left_runs().await, 2);
    let gone = format!("DELETE /networks/aegis-svc-{}-2", by_network.simple());
    host.engine.at(&gone);
    let sidecar = format!("DELETE /containers/aegis-nal-{}", by_container.simple());
    host.engine.at(&sidecar);
    let lines = host.engine.lines();
    for other in [of_another, of_an_orchestrator] {
        let other = other.simple().to_string();
        assert!(
            lines.iter().all(|line| !line.contains(&other)),
            "{lines:#?}"
        );
    }
}

/// A run's sidecar names its edge host, as its other containers do.
#[tokio::test]
async fn a_runs_sidecar_names_its_edge_host() {
    let host = host(true).await;
    open(&host, Uuid::new_v4()).await;
    let sidecar = host.engine.body_of("POST /containers/create");
    let sidecar: Value = serde_json::from_slice(&sidecar).unwrap();
    assert_eq!(sidecar["Labels"]["aegis.ai/edge-host"], json!("edge-1"));
}

/// An orchestrator that starts takes up the networks its last process left
/// on its engine. Those of a run on an edge host there are not among them.
#[tokio::test]
async fn an_orchestrator_on_the_same_engine_leaves_an_edge_runs_networks() {
    let dir = tempfile::tempdir().expect("a directory");
    let engine = Engine::default();
    let docker = engine.serve(&dir.path().join("engine")).await;
    let (own, of_an_edge) = (Uuid::new_v4(), Uuid::new_v4());
    let network = |run: Uuid| {
        json!({
            "Name": format!("aegis-run-{}", run.simple()),
            "Labels": {"aegis.ai/execution": run.to_string(), "aegis.ai/run-network": "steps"},
        })
    };
    let mut on_an_edge = network(of_an_edge);
    on_an_edge["Labels"]["aegis.ai/edge-host"] = json!("edge-1");
    *engine.networks.lock() = vec![network(own), on_an_edge];
    let left = EngineRunNetworkProvider::new(docker).left().await.unwrap();
    let runs: Vec<Uuid> = left.iter().map(|network| network.execution_id).collect();
    assert_eq!(runs, [own]);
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

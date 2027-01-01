// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A node and its Temporal worker that start together, and a worker that
//! starts late, end with every built-in workflow (zaru ITEM-1463).

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::Router;
use tokio::net::{TcpListener, TcpSocket};

use super::builtin_workflows::{register_until_taken, BuiltinWorkflows};

const NAMES: [&str; 2] = ["a-first-built-in", "a-second-built-in"];

/// A stand-in worker. Like the real one it takes nothing before it has its
/// keys, and it fetches them from the node's HTTP port.
struct Worker {
    keys_at: String,
    has_keys: AtomicBool,
    refused: AtomicUsize,
    taken: Mutex<Vec<String>>,
}

impl Worker {
    fn new(keys_at: String) -> Arc<Self> {
        Arc::new(Self {
            keys_at,
            has_keys: AtomicBool::new(false),
            refused: AtomicUsize::new(0),
            taken: Mutex::default(),
        })
    }

    fn serve(self: &Arc<Self>, listener: TcpListener) {
        let app = Router::new()
            .route("/register-workflow", post(take))
            .with_state(self.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });
    }
}

async fn take(State(worker): State<Arc<Worker>>, name: String) -> StatusCode {
    if !worker.has_keys.load(Ordering::SeqCst) {
        let keys = reqwest::Client::new()
            .get(&worker.keys_at)
            .timeout(Duration::from_millis(100))
            .send()
            .await;
        if !keys.is_ok_and(|answer| answer.status().is_success()) {
            worker.refused.fetch_add(1, Ordering::SeqCst);
            return StatusCode::SERVICE_UNAVAILABLE;
        }
        worker.has_keys.store(true, Ordering::SeqCst);
    }
    worker.taken.lock().unwrap().push(name);
    StatusCode::OK
}

/// Registers [`NAMES`] with the worker at `worker_url` as the daemon does,
/// and answers how often the archive step ran.
async fn register_all(workflows: &BuiltinWorkflows, worker_url: String) -> usize {
    let settled = AtomicUsize::new(0);
    register_until_taken(
        workflows,
        Duration::from_millis(20),
        |name| {
            let url = format!("{worker_url}/register-workflow");
            async move {
                let answer = reqwest::Client::new().post(url).body(name).send().await?;
                answer.error_for_status()?;
                Ok(())
            }
        },
        || async {
            settled.fetch_add(1, Ordering::SeqCst);
        },
    )
    .await;
    settled.into_inner()
}

async fn listener() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    (listener, url)
}

/// Node and worker start together. The worker has no keys and the node does
/// not answer yet, so the first tries are refused; once the node serves its
/// port, the worker ends with every built-in, each given once.
#[tokio::test]
async fn a_worker_that_starts_with_the_node_ends_with_every_built_in() {
    let (node, node_url) = listener().await;
    let (worker_listener, worker_url) = listener().await;
    let worker = Worker::new(format!("{node_url}/keys"));
    worker.serve(worker_listener);
    let workflows = Arc::new(BuiltinWorkflows::expecting(NAMES));
    let registering = tokio::spawn({
        let workflows = workflows.clone();
        async move { register_all(&workflows, worker_url).await }
    });

    while worker.refused.load(Ordering::SeqCst) < 2 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(workflows.missing(), NAMES, "none is called registered yet");
    let app = Router::new().route("/keys", get(|| async { "keys" }));
    tokio::spawn(async move { axum::serve(node, app).await });

    tokio::time::timeout(Duration::from_secs(20), registering)
        .await
        .expect("the worker takes them once the node answers")
        .unwrap();
    let mut taken = worker.taken.lock().unwrap().clone();
    taken.sort();
    assert_eq!(taken, NAMES);
    assert!(workflows.missing().is_empty());
}

/// A worker that does not listen yet refuses the connection. It is asked
/// again too, and the archive step runs once more when it has taken them.
#[tokio::test]
async fn a_worker_that_listens_late_ends_with_every_built_in() {
    let (node, node_url) = listener().await;
    let app = Router::new().route("/keys", get(|| async { "keys" }));
    tokio::spawn(async move { axum::serve(node, app).await });
    // Bound and not listening: it refuses, and no other test gets the port.
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let worker_url = format!("http://{}", socket.local_addr().unwrap());
    let workflows = Arc::new(BuiltinWorkflows::expecting(NAMES));
    let registering = tokio::spawn({
        let workflows = workflows.clone();
        async move { register_all(&workflows, worker_url).await }
    });

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(workflows.missing(), NAMES);
    let worker = Worker::new(format!("{node_url}/keys"));
    worker.serve(socket.listen(1024).unwrap());

    let settled = tokio::time::timeout(Duration::from_secs(20), registering)
        .await
        .expect("the late worker takes them")
        .unwrap();
    // It may begin to listen between two tries of one round, and then takes
    // the second before the first.
    let mut taken = worker.taken.lock().unwrap().clone();
    taken.sort();
    assert_eq!(taken, NAMES);
    assert!(workflows.missing().is_empty());
    assert!(settled >= 2, "the archive step ran {settled} time(s)");
}

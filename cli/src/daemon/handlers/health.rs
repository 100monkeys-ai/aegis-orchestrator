// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Health check handlers.

use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use aegis_orchestrator_core::application::cluster::PeerProber;
use aegis_orchestrator_core::presentation::grpc::health::{postgres_readiness, ReadinessCheck};
use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use sqlx::postgres::PgPool;
use tokio::sync::Mutex;

use crate::daemon::run_host::RunHost;
use crate::daemon::state::AppState;

#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct HealthView {
    pub(crate) status: String,
    pub(crate) mode: String,
    pub(crate) uptime_seconds: u64,
    /// The commit CI built the running executable from; `null` for a local
    /// build.
    pub(crate) commit: Option<&'static str>,
    /// The configured services the node does without because they do not
    /// answer. `status` stays `healthy`: the node runs everything else, so
    /// nothing takes it out of service for this. Absent when there is none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) degraded: Vec<&'static str>,
}

pub(crate) async fn health_handler(State(state): State<Arc<AppState>>) -> Json<HealthView> {
    Json(health_view(
        state.start_time.elapsed().as_secs(),
        degraded_services(state.cortex_client.as_ref().map(|cortex| cortex.answers())),
    ))
}

/// `cortex`: whether Cortex answers, `None` when none is configured.
fn degraded_services(cortex: Option<bool>) -> Vec<&'static str> {
    match cortex {
        Some(false) => vec!["cortex"],
        Some(true) | None => vec![],
    }
}

fn health_view(uptime_seconds: u64, degraded: Vec<&'static str>) -> HealthView {
    HealthView {
        status: "healthy".to_string(),
        mode: "live".to_string(),
        uptime_seconds,
        commit: crate::daemon::handlers::daemon_release::BUILD_COMMIT,
        degraded,
    }
}

/// How long `/health/ready` waits for the database's `SELECT 1`.
pub(crate) const DATABASE_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// How long one answer from the database is reused before it is asked again.
/// The edge's load balancer polls every origin's `/health/ready`; whatever
/// the rate, the pool sees at most one `SELECT 1` per TTL.
pub(crate) const DATABASE_PROBE_TTL: Duration = Duration::from_secs(5);

/// Whether the daemon's database answers, as `/health/ready` reports it.
pub(crate) struct DatabaseReadiness {
    /// `spec.database` is set: the daemon is meant to run on PostgreSQL.
    configured: bool,
    /// `SELECT 1` on the pool the repositories use, within
    /// [`DATABASE_PROBE_TIMEOUT`]; `None` when no pool was connected.
    probe: Option<ReadinessCheck>,
    /// How long one answer is reused.
    ttl: Duration,
    /// The last answer and when it was taken. Held across the probe, so
    /// concurrent asks wait for one probe rather than each starting one.
    last: Mutex<Option<(Instant, bool)>>,
    /// The cluster node's view of its peers, once it probes them: what tells
    /// a fault of this node from one that every node shares.
    peers: OnceLock<Arc<PeerProber>>,
    /// What this node's host needs to run a container; judged only in a
    /// cluster, where another node can take the requests.
    run_host: OnceLock<Arc<RunHost>>,
    /// Whether an operator's drain of this node stands.
    drain_orders: OnceLock<tokio::sync::watch::Receiver<bool>>,
}

/// The reason a node is unfit for. A drained one goes on with what only it
/// can run, and the Temporal worker beside it learns here that its host cannot,
/// so what the host lost is named before the drain.
fn why_unfit(cluster: Option<&'static str>, host: Option<&'static str>) -> Option<&'static str> {
    match cluster {
        Some("draining") => host.or(cluster),
        _ => cluster.or(host),
    }
}

impl DatabaseReadiness {
    pub(crate) fn new(configured: bool, pool: Option<PgPool>, ttl: Duration) -> Self {
        Self {
            configured,
            probe: pool.map(|pool| postgres_readiness(pool, DATABASE_PROBE_TIMEOUT)),
            ttl,
            last: Mutex::new(None),
            peers: OnceLock::new(),
            run_host: OnceLock::new(),
            drain_orders: OnceLock::new(),
        }
    }

    /// Answer that this node is drained while `orders` says so.
    pub(crate) fn follow_drain_orders(&self, orders: tokio::sync::watch::Receiver<bool>) {
        let _ = self.drain_orders.set(orders);
    }

    /// Judge this node by `peers` from now on.
    pub(crate) fn compare_with(&self, peers: Arc<PeerProber>) {
        let _ = self.peers.set(peers);
    }

    /// Judge this node by what its host can run, too, from now on.
    pub(crate) fn runs_on(&self, host: Arc<RunHost>) {
        let _ = self.run_host.set(host);
    }

    /// Why this node alone should get no requests, if so
    /// ([`PeerProber::unfit`], [`RunHost::unfit`]). A node without a cluster
    /// is never unfit.
    pub(crate) fn unfit(&self) -> Option<&'static str> {
        let peers = self.peers.get().and_then(|peers| peers.unfit());
        let drained = self
            .drain_orders
            .get()
            .is_some_and(|ordered| *ordered.borrow());
        why_unfit(
            peers.or(drained.then_some("draining")),
            self.run_host.get().and_then(|host| host.unfit()),
        )
    }

    /// True when no database is configured. With one configured: false when
    /// the daemon holds no pool for it, else whether `SELECT 1` completes
    /// within [`DATABASE_PROBE_TIMEOUT`], reused for the TTL.
    pub(crate) async fn ready(&self) -> bool {
        if !self.configured {
            return true;
        }
        let Some(probe) = self.probe.as_ref() else {
            return false;
        };
        let mut last = self.last.lock().await;
        if let Some((_, ready)) = last.filter(|(at, _)| at.elapsed() < self.ttl) {
            return ready;
        }
        let ready = probe().await;
        *last = Some((Instant::now(), ready));
        ready
    }
}

/// The body `/health/ready` answers. `missing_builtins` are the built-in
/// workflows the Temporal worker has not taken yet; they are named, and with
/// one of them missing the node is not ready.
pub(crate) fn readiness_view(
    database: bool,
    temporal: bool,
    cluster_repository: bool,
    missing_builtins: &[&str],
    uptime_seconds: u64,
) -> serde_json::Value {
    let builtin_workflows = missing_builtins.is_empty();
    let ready = temporal && database && builtin_workflows;
    let mut view = serde_json::json!({
        "status": if ready { "ready" } else { "degraded" },
        "uptime_seconds": uptime_seconds,
        "dependencies": {
            "database": database,
            "temporal": temporal,
            "cluster_repository": cluster_repository,
            "builtin_workflows": builtin_workflows,
        }
    });
    if !builtin_workflows {
        view["missing_builtin_workflows"] = serde_json::json!(missing_builtins);
    }
    view
}

/// The answer, by ADR-152 D9.2. The edge's balancer reads the status alone:
/// 200 keeps this node, anything else takes it out. A dependency that does
/// not answer is `degraded` and stays 200, since every node may have lost it
/// and the pool must not empty; a fault of this node alone is 503 `unfit`.
pub(crate) fn readiness_answer(
    mut view: serde_json::Value,
    unfit: Option<&'static str>,
) -> (StatusCode, serde_json::Value) {
    let Some(reason) = unfit else {
        return (StatusCode::OK, view);
    };
    view["status"] = "unfit".into();
    view["unfit"] = reason.into();
    (StatusCode::SERVICE_UNAVAILABLE, view)
}

pub(crate) async fn readiness_handler(
    State(state): State<Arc<AppState>>,
) -> (StatusCode, Json<serde_json::Value>) {
    let temporal_ready = if state.config.spec.temporal.is_some() {
        state.temporal_client_container.read().await.is_some()
    } else {
        true
    };

    let view = readiness_view(
        state.database_readiness.ready().await,
        temporal_ready,
        state.cluster_repo.is_some(),
        &state.builtin_workflows.missing(),
        state.start_time.elapsed().as_secs(),
    );
    let (status, view) = readiness_answer(view, state.database_readiness.unfit());
    (status, Json(view))
}

#[cfg(test)]
mod tests {
    use super::{
        degraded_services, health_view, readiness_answer, readiness_view, DatabaseReadiness,
        DATABASE_PROBE_TTL,
    };
    use crate::daemon::cluster_helpers::cluster_repository;
    use crate::daemon::handlers::daemon_release::BUILD_COMMIT;
    use crate::daemon::run_host::RunHost;
    use aegis_orchestrator_core::domain::node_config::{ClusterConfig, NodeConfigManifest};
    use axum::http::StatusCode;
    use sqlx::postgres::{PgPool, PgPoolOptions};
    use std::sync::Arc;
    use std::time::Duration;

    /// The Temporal worker beside a drained node goes on with what only this
    /// node can run, so a lost container engine is named also then.
    #[test]
    fn a_drained_node_names_what_its_host_lost() {
        use super::why_unfit;
        assert_eq!(why_unfit(Some("draining"), None), Some("draining"));
        assert_eq!(
            why_unfit(Some("draining"), Some("podman_unreachable")),
            Some("podman_unreachable")
        );
        assert_eq!(
            why_unfit(Some("fenced"), Some("podman_unreachable")),
            Some("fenced")
        );
        assert_eq!(why_unfit(None, None), None);
    }

    /// The test's PostgreSQL; in CI it must be set.
    fn postgres_url() -> Option<String> {
        match std::env::var("AEGIS_TEST_POSTGRES_URL") {
            Ok(url) if !url.is_empty() => Some(url),
            _ if std::env::var_os("CI").is_some() => {
                panic!(
                    "AEGIS_TEST_POSTGRES_URL is not set; in CI these tests must reach PostgreSQL"
                )
            }
            _ => {
                eprintln!("skipped: AEGIS_TEST_POSTGRES_URL is not set");
                None
            }
        }
    }

    /// A pool whose server refuses every connection: nothing listens on
    /// port 1.
    fn unreachable_pool() -> PgPool {
        PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(500))
            .connect_lazy("postgres://postgres@127.0.0.1:1/postgres")
            .expect("lazy pool")
    }

    /// With no `spec.database`, the daemon runs on its in-memory
    /// repositories and readiness does not wait on a database.
    #[tokio::test]
    async fn readiness_without_a_configured_database_is_true() {
        let readiness = DatabaseReadiness::new(false, None, DATABASE_PROBE_TTL);
        assert!(
            readiness.ready().await,
            "no database configured, yet database reads false"
        );
    }

    /// A configured database that answers `SELECT 1` reads true.
    #[tokio::test]
    async fn readiness_with_a_reachable_database_is_true() {
        let Some(url) = postgres_url() else { return };
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("connect to the test PostgreSQL");
        let readiness = DatabaseReadiness::new(true, Some(pool.clone()), DATABASE_PROBE_TTL);
        let database = readiness.ready().await;
        pool.close().await;
        assert!(
            database,
            "the database answers SELECT 1, yet /health/ready reports database false"
        );
        let view = readiness_view(database, true, false, &[], 3);
        assert_eq!(view["status"], "ready", "{view}");
        assert_eq!(view["dependencies"]["database"], true, "{view}");
    }

    /// A configured database that refuses connections reads false, and
    /// readiness reports degraded; the answer comes within the probe's
    /// timeout.
    #[tokio::test]
    async fn readiness_with_an_unreachable_database_is_false_and_degraded() {
        let readiness = DatabaseReadiness::new(true, Some(unreachable_pool()), DATABASE_PROBE_TTL);
        let started = std::time::Instant::now();
        let database = readiness.ready().await;
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "the probe took {:?}, longer than its timeout",
            started.elapsed()
        );
        assert!(
            !database,
            "the database refuses connections, yet database reads true"
        );
        let view = readiness_view(database, true, false, &[], 3);
        assert_eq!(view["status"], "degraded", "{view}");
        assert_eq!(view["dependencies"]["database"], false, "{view}");
    }

    /// A configured database the daemon never connected (it fell back to
    /// its in-memory repositories) reads false.
    #[tokio::test]
    async fn readiness_with_a_configured_database_and_no_pool_is_false() {
        let readiness = DatabaseReadiness::new(true, None, DATABASE_PROBE_TTL);
        assert!(
            !readiness.ready().await,
            "a database is configured and no pool exists, yet database reads true"
        );
    }

    /// aegis-architecture ITEM-362, ADR-152 D9.2: the balancer reads the
    /// status alone. A loss that every node may share is said in the body and
    /// keeps the node; a fault of this node alone takes it out.
    #[test]
    fn only_a_fault_of_this_node_alone_fails_readiness() {
        let (status, body) = readiness_answer(readiness_view(true, true, true, &[], 3), None);
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], "ready", "{body}");

        let (status, body) = readiness_answer(readiness_view(false, true, true, &[], 3), None);
        assert_eq!(
            status,
            StatusCode::OK,
            "a shared loss must not empty the pool"
        );
        assert_eq!(body["status"], "degraded", "{body}");

        let (status, body) = readiness_answer(
            readiness_view(false, true, true, &[], 3),
            Some("database_unreachable_from_this_node"),
        );
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["status"], "unfit", "{body}");
        assert_eq!(
            body["unfit"], "database_unreachable_from_this_node",
            "{body}"
        );
        assert_eq!(body["dependencies"]["database"], false, "{body}");
    }

    /// A node outside a cluster has no peer to compare itself with.
    #[test]
    fn a_node_without_a_cluster_is_never_unfit() {
        let readiness = DatabaseReadiness::new(true, None, DATABASE_PROBE_TTL);
        assert_eq!(readiness.unfit(), None);
    }

    /// A host that cannot start a container answers its port all the same.
    #[tokio::test]
    async fn a_node_whose_host_runs_nothing_is_unfit() {
        let readiness = DatabaseReadiness::new(true, None, DATABASE_PROBE_TTL);
        let host = Arc::new(RunHost::without_podman().await);
        readiness.runs_on(host);
        assert_eq!(readiness.unfit(), Some("podman_unreachable"));
    }

    /// A second ask within the TTL is answered from the last probe: the
    /// pool is closed after the first, and the cached answer stands.
    #[tokio::test]
    async fn readiness_reuses_its_answer_within_the_ttl() {
        let Some(url) = postgres_url() else { return };
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("connect to the test PostgreSQL");
        let readiness = DatabaseReadiness::new(true, Some(pool.clone()), Duration::from_secs(3600));
        assert!(readiness.ready().await, "the first probe reads false");
        pool.close().await;
        assert!(
            readiness.ready().await,
            "the second ask within the TTL probed the closed pool instead of reusing the answer"
        );
        let fresh = DatabaseReadiness::new(true, Some(pool), Duration::ZERO);
        assert!(
            !fresh.ready().await,
            "a closed pool reads true with no cached answer"
        );
    }

    /// An enabled cluster node with a database holds the PostgreSQL cluster
    /// repository, and `/health/ready` reports `cluster_repository` true.
    #[tokio::test]
    async fn cluster_repository_is_present_on_an_enabled_cluster_node_with_a_database() {
        let mut config = NodeConfigManifest::default();
        let enabled = serde_json::json!({ "enabled": true });
        let cluster: ClusterConfig = serde_json::from_value(enabled).expect("cluster config");
        config.spec.cluster = Some(cluster);
        let pool = unreachable_pool();
        let repo = cluster_repository(&config, Some(&pool));
        assert!(
            repo.is_some(),
            "clustering is enabled and a pool exists, yet the daemon holds no cluster repository"
        );
        let view = readiness_view(true, true, repo.is_some(), &[], 3);
        assert_eq!(view["dependencies"]["cluster_repository"], true, "{view}");

        assert!(
            cluster_repository(&config, None).is_none(),
            "a cluster repository without a database"
        );
        config.spec.cluster = None;
        assert!(
            cluster_repository(&config, Some(&pool)).is_none(),
            "a cluster repository on a standalone node"
        );
    }

    /// zaru ITEM-1463: a node whose worker has not taken a built-in workflow
    /// does not call itself ready, and names the workflow. The balancer keeps
    /// it: every node shares the worker.
    #[test]
    fn readiness_names_the_built_in_workflows_the_worker_has_not_taken() {
        let view = readiness_view(true, true, false, &["a-built-in"], 3);
        let (status, view) = readiness_answer(view, None);
        assert_eq!(status, StatusCode::OK, "{view}");
        assert_eq!(view["status"], "degraded", "{view}");
        assert_eq!(view["dependencies"]["builtin_workflows"], false, "{view}");
        assert_eq!(
            view["missing_builtin_workflows"],
            serde_json::json!(["a-built-in"]),
            "{view}"
        );

        let view = readiness_view(true, true, false, &[], 3);
        assert_eq!(view["status"], "ready", "{view}");
        assert_eq!(view["dependencies"]["builtin_workflows"], true, "{view}");
        assert!(view.get("missing_builtin_workflows").is_none(), "{view}");
    }

    /// zaru ITEM-1899: a node that does without Cortex says so, and stays
    /// healthy: it still runs everything else.
    #[test]
    fn health_names_cortex_when_it_does_not_answer_and_stays_healthy() {
        assert_eq!(degraded_services(Some(false)), vec!["cortex"]);
        assert!(degraded_services(Some(true)).is_empty());
        assert!(
            degraded_services(None).is_empty(),
            "a node configured without Cortex lacks nothing"
        );

        let down = serde_json::to_value(health_view(7, vec!["cortex"])).expect("health view");
        assert_eq!(down["status"], "healthy", "{down}");
        assert_eq!(down["degraded"], serde_json::json!(["cortex"]), "{down}");
        let up = serde_json::to_value(health_view(7, vec![])).expect("health view");
        assert!(up.get("degraded").is_none(), "{up}");
    }

    /// A member's commit is read from its `/health`: the commit CI built the
    /// running executable from, `null` for a local build.
    #[test]
    fn health_names_the_commit_the_node_runs() {
        let view = serde_json::to_value(health_view(7, vec![])).expect("health view");
        assert!(
            view.as_object().is_some_and(|o| o.contains_key("commit")),
            "/health does not name the commit: {view}"
        );
        assert_eq!(view["commit"], serde_json::json!(BUILD_COMMIT));
        assert_eq!(view["uptime_seconds"], 7);
    }
}

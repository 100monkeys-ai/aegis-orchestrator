// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Applies split by host (migration 078; ADR-157 D6, Update of 2026-12-11)
//! against a real PostgreSQL:
//!
//! - only live, active members with a recorded host may take a host;
//! - a host of an apply is claimed once: two claims of the same row, one
//!   wins;
//! - a lapsed claim is failed as lost and never claimed again;
//! - a failed host is reopened by a retry of the same apply, an applied one
//!   is not;
//! - a host's applied version is recorded only when it applied.
//!
//! CI sets `AEGIS_TEST_POSTGRES_URL`; elsewhere the tests say they were
//! skipped and pass.

use aegis_orchestrator_core::application::host_apply_handoff::{
    HostApply, HostApplyStatus, HostApplyStore, LOST,
};
use aegis_orchestrator_core::domain::shared_kernel::{NodeId, TenantId};
use aegis_orchestrator_core::infrastructure::repositories::postgres_host_apply::PgHostApplyStore;
use chrono::Utc;
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use uuid::Uuid;

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

fn postgres_url() -> Option<String> {
    match std::env::var("AEGIS_TEST_POSTGRES_URL") {
        Ok(url) if !url.is_empty() => Some(url),
        _ if std::env::var_os("CI").is_some() => {
            panic!("AEGIS_TEST_POSTGRES_URL is not set; in CI these tests must reach PostgreSQL")
        }
        _ => {
            eprintln!("skipped: AEGIS_TEST_POSTGRES_URL is not set");
            None
        }
    }
}

struct TestDb {
    server: PgPool,
    name: String,
    pool: PgPool,
}

impl TestDb {
    async fn create() -> Option<Self> {
        let url = postgres_url()?;
        let server = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("connect to the test PostgreSQL");
        let name = format!("aegis_host_applies_{}", Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&server)
            .await
            .expect("create the test database");
        let options: PgConnectOptions = url.parse::<PgConnectOptions>().unwrap().database(&name);
        let pool = PgPoolOptions::new()
            .max_connections(6)
            .connect_with(options)
            .await
            .expect("connect to the test database");
        MIGRATOR.run(&pool).await.expect("apply every migration");
        Some(Self { server, name, pool })
    }

    async fn remove(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP DATABASE {} WITH (FORCE)", self.name))
            .execute(&self.server)
            .await
            .expect("drop the test database");
    }
}

fn n(i: u128) -> NodeId {
    NodeId(Uuid::from_u128(i))
}

async fn member(pool: &PgPool, node: NodeId, live: bool, status: &str) {
    sqlx::query(
        "INSERT INTO cluster_nodes (node_id, role, public_key, grpc_address, status, lease_expires_at) \
         VALUES ($1, 'controller', '\\x00', 'x:1', $2, now() + make_interval(secs => $3))",
    )
    .bind(node.0)
    .bind(status)
    .bind(if live { 60.0 } else { -60.0 })
    .execute(pool)
    .await
    .expect("insert a member");
}

fn row(apply: Uuid, executor: NodeId) -> HostApply {
    HostApply::new(
        apply,
        "host-a".into(),
        TenantId::new("t-465fa94f-36a6-464b-b82d-88f2bc07b03e").unwrap(),
        "motd".into(),
        3,
        executor,
        "user-1".into(),
    )
}

#[tokio::test]
async fn only_live_active_members_with_a_recorded_host_are_candidates() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = PgHostApplyStore::new(db.pool.clone());
    member(&db.pool, n(1), true, "active").await;
    member(&db.pool, n(2), false, "active").await;
    member(&db.pool, n(3), true, "draining").await;
    member(&db.pool, n(4), true, "active").await;
    for (node, host) in [(1, 101), (2, 102), (3, 103)] {
        store.record_member_host(n(node), n(host)).await.unwrap();
    }
    // Recorded twice: the latest host stands.
    store.record_member_host(n(1), n(100)).await.unwrap();

    let live = store.live_member_hosts().await.unwrap();
    assert_eq!(live.len(), 1, "{live:?}");
    assert_eq!((live[0].node_id, live[0].host_edge), (n(1), n(100)));
    db.remove().await;
}

/// An edge enrolled again under its id with another key may be another
/// machine: an apply approved before counts no more. The same key keeps it,
/// and so does a spoke, which is no enrolled edge.
#[tokio::test]
async fn an_approval_is_of_the_edge_as_it_was_enrolled() {
    use aegis_orchestrator_core::domain::cluster::NodePeerStatus;
    use aegis_orchestrator_core::domain::edge::{
        EdgeCapabilities, EdgeConnectionState, EdgeDaemon, EdgeDaemonRepository,
    };
    use aegis_orchestrator_core::infrastructure::edge::PgEdgeDaemonRepository;

    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = PgHostApplyStore::new(db.pool.clone());
    let edges = PgEdgeDaemonRepository::new(db.pool.clone());
    let tenant = TenantId::new("t-465fa94f-36a6-464b-b82d-88f2bc07b03e").unwrap();
    let enrolled = |key: u8, minutes: i64| EdgeDaemon {
        node_id: n(77),
        tenant_id: tenant.clone(),
        public_key: vec![key; 32],
        capabilities: EdgeCapabilities::default(),
        status: NodePeerStatus::Active,
        connection: EdgeConnectionState::Disconnected { since: Utc::now() },
        last_heartbeat_at: None,
        enrolled_at: Utc::now() + chrono::Duration::minutes(minutes),
        display_name: "edge".into(),
    };
    let edge = n(77).to_string();
    edges.upsert(&enrolled(7, -5)).await.unwrap();
    for host in [edge.as_str(), "spoke"] {
        let mut applied = row(Uuid::new_v4(), n(5));
        applied.host = host.into();
        store.open(&applied).await.unwrap();
    }
    let approved = || store.approved_as_enrolled(&tenant, "motd", 3);
    assert_eq!(approved().await.unwrap(), [edge.as_str(), "spoke"]);

    edges.upsert(&enrolled(7, 5)).await.unwrap();
    assert_eq!(approved().await.unwrap(), [edge.as_str(), "spoke"]);
    edges.upsert(&enrolled(8, 5)).await.unwrap();
    assert_eq!(approved().await.unwrap(), ["spoke"]);
    db.remove().await;
}

#[tokio::test]
async fn a_host_of_an_apply_is_claimed_once_and_a_lost_claim_is_never_run_again() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = PgHostApplyStore::new(db.pool.clone());
    let apply = Uuid::new_v4();
    store.open(&row(apply, n(5))).await.unwrap();
    let past = Utc::now() - chrono::Duration::seconds(1);

    let (a, b) = tokio::join!(
        store.claim(apply, "host-a", n(5), past),
        store.claim(apply, "host-a", n(5), past)
    );
    assert_eq!(
        [a.unwrap(), b.unwrap()].iter().filter(|w| **w).count(),
        1,
        "one claim wins"
    );
    // Another member may not take a row addressed to node 5.
    assert!(!store
        .claim(apply, "host-a", n(6), Utc::now())
        .await
        .unwrap());

    assert_eq!(store.fail_lapsed(Utc::now()).await.unwrap(), 1);
    let lost = store.get(apply, "host-a").await.unwrap().unwrap();
    assert_eq!(lost.status, HostApplyStatus::Failed);
    assert_eq!(lost.error.as_deref(), Some(LOST));
    assert!(store.pending_for(n(5)).await.unwrap().is_empty());
    db.remove().await;
}

/// A plan reads this: the hosts of applies of one version, and of no other
/// version, state or tenant.
#[tokio::test]
async fn the_approved_hosts_are_those_of_exactly_one_version() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = PgHostApplyStore::new(db.pool.clone());
    let tenant = TenantId::new("t-465fa94f-36a6-464b-b82d-88f2bc07b03e").unwrap();
    let other = TenantId::new("t-0b7d1c2e-0000-4000-8000-000000000001").unwrap();
    // Two applies of version 3 on one host, and one of version 4 on another.
    for _ in 0..2 {
        store.open(&row(Uuid::new_v4(), n(5))).await.unwrap();
    }
    let mut next = row(Uuid::new_v4(), n(5));
    (next.host, next.version) = ("host-b".into(), 4);
    store.open(&next).await.unwrap();

    for (tenant, name, version, hosts) in [
        (&tenant, "motd", 3, vec!["host-a"]),
        (&tenant, "motd", 4, vec!["host-b"]),
        (&tenant, "motd", 5, vec![]),
        (&tenant, "web", 3, vec![]),
        (&other, "motd", 3, vec![]),
    ] {
        let approved = store.approved_hosts(tenant, name, version).await.unwrap();
        assert_eq!(approved, hosts, "{name} {version}");
    }
    db.remove().await;
}

#[tokio::test]
async fn a_retry_reopens_a_failed_host_and_never_an_applied_one() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = PgHostApplyStore::new(db.pool.clone());
    let tenant = TenantId::new("t-465fa94f-36a6-464b-b82d-88f2bc07b03e").unwrap();
    let apply = Uuid::new_v4();
    store.open(&row(apply, n(5))).await.unwrap();
    assert!(store
        .claim(
            apply,
            "host-a",
            n(5),
            Utc::now() + chrono::Duration::seconds(60)
        )
        .await
        .unwrap());
    store
        .finish(
            apply,
            "host-a",
            false,
            None,
            Some("a resource failed".into()),
        )
        .await
        .unwrap();
    assert!(store
        .applied_versions(&tenant, "motd")
        .await
        .unwrap()
        .is_empty());

    // The retry: reopened, for the executor it names now.
    let reopened = store.open(&row(apply, n(7))).await.unwrap();
    assert_eq!(reopened.status, HostApplyStatus::Pending);
    assert_eq!(reopened.executor, n(7));
    assert_eq!(reopened.error, None);
    assert!(store
        .claim(
            apply,
            "host-a",
            n(7),
            Utc::now() + chrono::Duration::seconds(60)
        )
        .await
        .unwrap());
    store
        .finish(
            apply,
            "host-a",
            true,
            Some(serde_json::json!({"changed": 1})),
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        store.applied_versions(&tenant, "motd").await.unwrap(),
        vec![("host-a".to_string(), 3)]
    );

    // A further retry leaves the applied row as it is.
    let kept = store.open(&row(apply, n(9))).await.unwrap();
    assert_eq!(kept.status, HostApplyStatus::Applied);
    assert_eq!(kept.executor, n(7));
    assert_eq!(kept.attempts, 2);
    db.remove().await;
}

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

/// An edge under its id with another key may be another machine: it is
/// enrolled at another time, which an approval is compared with. The same key
/// keeps the time.
#[tokio::test]
async fn an_edge_is_enrolled_again_only_by_another_key() {
    use aegis_orchestrator_core::domain::cluster::NodePeerStatus;
    use aegis_orchestrator_core::domain::edge::{
        EdgeCapabilities, EdgeConnectionState, EdgeDaemon, EdgeDaemonRepository,
    };
    use aegis_orchestrator_core::infrastructure::edge::PgEdgeDaemonRepository;

    let Some(db) = TestDb::create().await else {
        return;
    };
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
    let mut seen = Vec::new();
    for (key, minutes) in [(7, -5), (7, 5), (8, 5)] {
        edges.upsert(&enrolled(key, minutes)).await.unwrap();
        seen.push(edges.get(&n(77)).await.unwrap().unwrap().enrolled_at);
    }
    assert_eq!(seen[0], seen[1]);
    assert!(seen[2] > seen[1]);
    db.remove().await;
}

/// A host opened again is opened by a new approval, and counts from it: a
/// failed one, and an applied one whose edge was enrolled since.
#[tokio::test]
async fn a_host_opened_again_counts_from_then() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = PgHostApplyStore::new(db.pool.clone());
    let tenant = TenantId::new("t-465fa94f-36a6-464b-b82d-88f2bc07b03e").unwrap();
    let apply = Uuid::new_v4();
    let ago = |hours: i64| Utc::now() - chrono::Duration::hours(hours);
    // The row's run ended so, a day ago.
    let ended = |applied: bool| {
        let (store, pool) = (&store, &db.pool);
        async move {
            let until = Utc::now() + chrono::Duration::seconds(60);
            assert!(store.claim(apply, "host-a", n(5), until).await.unwrap());
            store
                .finish(apply, "host-a", applied, None, None)
                .await
                .unwrap();
            sqlx::query(
                "UPDATE host_state_host_applies SET created_at = now() - interval '1 day' \
                 WHERE apply_id = $1",
            )
            .bind(apply)
            .execute(pool)
            .await
            .unwrap();
        }
    };
    let row = row(apply, n(5));

    store.open(&row, None).await.unwrap();
    ended(false).await;
    let again = store.open(&row, None).await.unwrap();
    assert_eq!(again.status, HostApplyStatus::Pending);
    let approved = store.approvals(&tenant, "motd", 3).await.unwrap();
    assert!(approved[0].1 > ago(1), "{approved:?}");

    ended(true).await;
    let kept = store.open(&row, Some(ago(48))).await.unwrap();
    assert_eq!(kept.status, HostApplyStatus::Applied);
    let again = store.open(&row, Some(ago(2))).await.unwrap();
    assert_eq!(again.status, HostApplyStatus::Pending);
    let approved = store.approvals(&tenant, "motd", 3).await.unwrap();
    assert!(approved[0].1 > ago(1), "{approved:?}");
    db.remove().await;
}

#[tokio::test]
async fn a_host_of_an_apply_is_claimed_once_and_a_lost_claim_is_never_run_again() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = PgHostApplyStore::new(db.pool.clone());
    let apply = Uuid::new_v4();
    store.open(&row(apply, n(5)), None).await.unwrap();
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
        store.open(&row(Uuid::new_v4(), n(5)), None).await.unwrap();
    }
    let mut next = row(Uuid::new_v4(), n(5));
    (next.host, next.version) = ("host-b".into(), 4);
    store.open(&next, None).await.unwrap();

    for (tenant, name, version, hosts) in [
        (&tenant, "motd", 3, vec!["host-a"]),
        (&tenant, "motd", 4, vec!["host-b"]),
        (&tenant, "motd", 5, vec![]),
        (&tenant, "web", 3, vec![]),
        (&other, "motd", 3, vec![]),
    ] {
        let approved = store.approvals(tenant, name, version).await.unwrap();
        let approved: Vec<String> = approved.into_iter().map(|(host, _)| host).collect();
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
    store.open(&row(apply, n(5)), None).await.unwrap();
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
    let reopened = store.open(&row(apply, n(7)), None).await.unwrap();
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
    let kept = store.open(&row(apply, n(9)), None).await.unwrap();
    assert_eq!(kept.status, HostApplyStatus::Applied);
    assert_eq!(kept.executor, n(7));
    assert_eq!(kept.attempts, 2);
    db.remove().await;
}

/// An approved apply opens each host once: a host that failed stays failed,
/// and every row names the hosts the apply is for.
#[tokio::test]
async fn a_host_of_an_approved_apply_is_opened_once_and_its_rows_are_read_together() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = PgHostApplyStore::new(db.pool.clone());
    let apply = Uuid::new_v4();
    let mut first = row(apply, n(5));
    first.planned = vec!["host-a".into(), "host-b".into()];
    store.open_once(&first).await.unwrap();
    let until = Utc::now() + chrono::Duration::seconds(60);
    assert!(store.claim(apply, "host-a", n(5), until).await.unwrap());
    let why = Some("a resource failed".to_string());
    store
        .finish(apply, "host-a", false, None, why)
        .await
        .unwrap();

    let kept = store.open_once(&row(apply, n(7))).await.unwrap();

    assert_eq!(kept.status, HostApplyStatus::Failed);
    assert_eq!(kept.executor, n(5));
    let rows = store.rows_of(apply).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].planned, vec!["host-a", "host-b"]);
    assert!(store.rows_of(Uuid::new_v4()).await.unwrap().is_empty());
    db.remove().await;
}

/// A plan reads this too: every host an approved apply began with, as of the
/// apply's first row, whenever its later rows were opened. A host with a row
/// of its own counts from that row.
#[tokio::test]
async fn the_hosts_an_approved_apply_began_with_are_approved_as_of_its_first_row() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = PgHostApplyStore::new(db.pool.clone());
    let tenant = TenantId::new("t-465fa94f-36a6-464b-b82d-88f2bc07b03e").unwrap();
    let apply = Uuid::new_v4();
    let hour_ago = Utc::now() - chrono::Duration::hours(1);
    let began_with = |host: &str| {
        let mut row = row(apply, n(5));
        row.host = host.into();
        row.planned = vec!["host-a".into(), "host-b".into(), "host-c".into()];
        row
    };

    // It began a day ago, at host-a.
    store.open_once(&began_with("host-a")).await.unwrap();
    sqlx::query(
        "UPDATE host_state_host_applies SET created_at = now() - interval '1 day' \
         WHERE apply_id = $1",
    )
    .bind(apply)
    .execute(&db.pool)
    .await
    .unwrap();
    let approved = store.approvals(&tenant, "motd", 3).await.unwrap();
    let hosts: Vec<&str> = approved.iter().map(|(host, _)| host.as_str()).collect();
    assert_eq!(hosts, ["host-a", "host-b", "host-c"]);
    assert!(
        approved.iter().all(|(_, at)| *at < hour_ago),
        "{approved:?}"
    );

    // Taken up now, it opens host-b.
    store.open_once(&began_with("host-b")).await.unwrap();
    let approved = store.approvals(&tenant, "motd", 3).await.unwrap();
    assert_eq!(approved.len(), 3, "{approved:?}");
    for (host, at) in &approved {
        let own_row_now = host == "host-b";
        assert_eq!(*at > hour_ago, own_row_now, "{approved:?}");
    }
    assert!(store
        .approvals(&tenant, "motd", 4)
        .await
        .unwrap()
        .is_empty());
    db.remove().await;
}

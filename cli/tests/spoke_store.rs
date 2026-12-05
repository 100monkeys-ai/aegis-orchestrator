// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The spoke store (AEGIS ADR-157 D10) against a real PostgreSQL, with the
//! migrations this binary ships.
//!
//! CI starts a PostgreSQL and sets `AEGIS_TEST_POSTGRES_URL` to a database a
//! superuser can connect to. Each test creates its own database there and
//! drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere the tests say they were skipped and pass.
//!
//! They cover: the spoke migrations are applied; a spoke registered through
//! the service reads back by id and in its tenant's list with its pinned host
//! key, port, tags and labels as registered; a spoke of one tenant is
//! invisible to another, cannot be removed by it, and cannot be resolved
//! through the other tenant's hub, while its own tenant's hub resolves it;
//! a spoke's name is unique within its tenant only; and the daemon a spoke
//! runs (migration 071) is recorded, looked up within its tenant alone, and
//! named by one spoke at most.

use std::collections::HashMap;
use std::sync::Arc;

use aegis_orchestrator_core::application::edge::fleet::resolver::{
    EdgeFleetResolver, ResolvedHost,
};
use aegis_orchestrator_core::application::edge::manage_spokes::{ManageSpokesService, SpokeError};
use aegis_orchestrator_core::domain::cluster::NodePeerStatus;
use aegis_orchestrator_core::domain::edge::{
    EdgeCapabilities, EdgeConnectionState, EdgeDaemon, EdgeDaemonRepository, EdgeTarget,
};
use aegis_orchestrator_core::domain::edge_spoke::{
    SpokeRegistration, SpokeRepoError, SpokeRepository, SSH_HUB_CAPABILITY,
};
use aegis_orchestrator_core::domain::shared_kernel::{NodeId, TenantId};
use aegis_orchestrator_core::infrastructure::edge::{
    EdgeConnectionRegistry, PgEdgeDaemonRepository, PgEdgeGroupRepository, PgSpokeRepository,
};
use chrono::Utc;
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use sqlx::Row;
use uuid::Uuid;

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

const HOST_KEY: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIazEu89wgQZ4bqs3d63QSMzYVa0MuJ2e2gKTKqu+UUO";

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
        let name = format!("aegis_spokes_{}", Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&server)
            .await
            .expect("create the test database");
        let options: PgConnectOptions = url.parse::<PgConnectOptions>().unwrap().database(&name);
        let pool = PgPoolOptions::new()
            .max_connections(4)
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

fn tenant(n: &str) -> TenantId {
    TenantId::new(format!("t-{n}")).unwrap()
}

/// An enrolled edge of `tenant`, a hub when `hub` is true.
async fn edge(db: &TestDb, tenant: &TenantId, hub: bool) -> NodeId {
    let node_id = NodeId::new();
    let local_tools = if hub {
        vec![SSH_HUB_CAPABILITY.to_string()]
    } else {
        Vec::new()
    };
    PgEdgeDaemonRepository::new(db.pool.clone())
        .upsert(&EdgeDaemon {
            node_id,
            tenant_id: tenant.clone(),
            public_key: vec![7; 32],
            capabilities: EdgeCapabilities {
                os: "linux".into(),
                arch: "x86_64".into(),
                local_tools,
                mount_points: Vec::new(),
                custom_labels: HashMap::new(),
                tags: Vec::new(),
            },
            status: NodePeerStatus::Active,
            connection: EdgeConnectionState::Disconnected { since: Utc::now() },
            last_heartbeat_at: None,
            enrolled_at: Utc::now(),
            display_name: format!("edge-{node_id}"),
        })
        .await
        .expect("enroll an edge");
    node_id
}

fn registration(name: &str, hub: NodeId) -> SpokeRegistration {
    SpokeRegistration {
        name: name.into(),
        hub: hub.to_string(),
        address: "10.121.0.9".into(),
        port: Some(2222),
        user: "aegis".into(),
        host_key: HOST_KEY.into(),
        ssh_key: format!("ssh/{name}#private_key"),
        tags: vec!["appliance".into()],
        labels: HashMap::from([("rack".to_string(), "r1".to_string())]),
        daemon: None,
    }
}

fn service(db: &TestDb) -> ManageSpokesService {
    ManageSpokesService::new(
        Arc::new(PgEdgeDaemonRepository::new(db.pool.clone())),
        Arc::new(PgSpokeRepository::new(db.pool.clone())),
    )
}

fn resolver(db: &TestDb, registry: &EdgeConnectionRegistry) -> EdgeFleetResolver {
    EdgeFleetResolver::new(
        Arc::new(PgEdgeDaemonRepository::new(db.pool.clone())),
        Arc::new(PgEdgeGroupRepository::new(db.pool.clone())),
        registry.clone(),
        Arc::new(PgSpokeRepository::new(db.pool.clone())),
    )
}

fn spoke_ids(hosts: &[ResolvedHost]) -> Vec<NodeId> {
    hosts
        .iter()
        .filter_map(|h| match h {
            ResolvedHost::Spoke(s) => Some(s.id),
            ResolvedHost::Daemon(_) => None,
        })
        .collect()
}

#[tokio::test]
async fn the_spoke_migrations_are_applied() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let applied: Vec<i64> = sqlx::query_scalar(
        "SELECT version FROM _sqlx_migrations WHERE version IN (70, 71) ORDER BY version",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(applied, vec![70, 71]);
    let columns: Vec<String> = sqlx::query(
        "SELECT column_name FROM information_schema.columns
         WHERE table_name = 'edge_spokes' ORDER BY column_name",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap()
    .iter()
    .map(|r| r.get("column_name"))
    .collect();
    for column in [
        "id",
        "tenant_id",
        "name",
        "hub_node_id",
        "address",
        "port",
        "ssh_user",
        "host_key",
        "ssh_key",
        "tags",
        "labels",
        "created_by",
        "created_at",
        "daemon_node_id",
    ] {
        assert!(
            columns.iter().any(|c| c == column),
            "edge_spokes has {column}"
        );
    }
    db.remove().await;
}

#[tokio::test]
async fn a_registered_spoke_reads_back_with_its_pinned_host_key() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let a = tenant("a");
    let hub = edge(&db, &a, true).await;
    let registered = service(&db)
        .register(&a, registration("appliance-1", hub), "user-1")
        .await
        .expect("register a spoke");

    let repo = PgSpokeRepository::new(db.pool.clone());
    let read = repo
        .get(&a, &registered.id)
        .await
        .unwrap()
        .expect("the spoke reads back by id");
    assert_eq!(read.host_key.to_line(), HOST_KEY);
    assert_eq!(read.host_key, registered.host_key);
    assert_eq!(read.hub, hub);
    assert_eq!(read.name, "appliance-1");
    assert_eq!(read.address, "10.121.0.9");
    assert_eq!(read.port, 2222);
    assert_eq!(read.user, "aegis");
    assert_eq!(read.ssh_key, "ssh/appliance-1#private_key");
    assert_eq!(read.tags, vec!["appliance".to_string()]);
    assert_eq!(read.labels.get("rack").map(String::as_str), Some("r1"));
    assert_eq!(read.created_by, "user-1");

    let stored: String = sqlx::query_scalar("SELECT host_key FROM edge_spokes WHERE id = $1")
        .bind(registered.id.0)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(stored, HOST_KEY, "the pinned key is stored as registered");

    let listed = repo.list_by_tenant(&a).await.unwrap();
    assert_eq!(
        listed.iter().map(|s| s.id).collect::<Vec<_>>(),
        vec![registered.id]
    );
    db.remove().await;
}

#[tokio::test]
async fn a_spoke_of_one_tenant_is_invisible_to_another_and_unreachable_through_its_hub() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let (a, b) = (tenant("a"), tenant("b"));
    let hub_a = edge(&db, &a, true).await;
    let hub_b = edge(&db, &b, true).await;
    let spoke = service(&db)
        .register(&a, registration("appliance-1", hub_a), "user-a")
        .await
        .unwrap();

    let repo = PgSpokeRepository::new(db.pool.clone());
    assert!(repo.get(&b, &spoke.id).await.unwrap().is_none());
    assert!(repo.list_by_tenant(&b).await.unwrap().is_empty());
    assert!(!repo.delete(&b, &spoke.id).await.unwrap());
    assert!(
        repo.get(&a, &spoke.id).await.unwrap().is_some(),
        "another tenant's delete leaves the spoke in place"
    );

    // Tenant B cannot register a spoke on tenant A's hub.
    let refused = service(&db)
        .register(&b, registration("appliance-2", hub_a), "user-b")
        .await;
    assert!(
        matches!(refused, Err(SpokeError::Invalid(_))),
        "{refused:?}"
    );

    let registry = EdgeConnectionRegistry::new();
    let (tx_a, _rx_a) = tokio::sync::mpsc::channel(1);
    let (tx_b, _rx_b) = tokio::sync::mpsc::channel(1);
    let _a_up = registry.register(hub_a, tx_a);
    let _b_up = registry.register(hub_b, tx_b);
    let resolver = resolver(&db, &registry);

    let by_b = resolver
        .resolve_hosts(&b, &EdgeTarget::Node(spoke.id))
        .await;
    assert!(
        by_b.as_ref()
            .map(|h| spoke_ids(h).is_empty())
            .unwrap_or(true),
        "tenant B's hub resolves tenant A's spoke: {by_b:?}"
    );
    let all_b = resolver.resolve_hosts(&b, &EdgeTarget::All).await.unwrap();
    assert!(spoke_ids(&all_b).is_empty(), "{all_b:?}");

    let by_a = resolver
        .resolve_hosts(&a, &EdgeTarget::Node(spoke.id))
        .await
        .unwrap();
    assert_eq!(spoke_ids(&by_a), vec![spoke.id]);
    db.remove().await;
}

#[tokio::test]
async fn a_spoke_name_is_unique_within_its_tenant_only() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let (a, b) = (tenant("a"), tenant("b"));
    let hub_a = edge(&db, &a, true).await;
    let hub_b = edge(&db, &b, true).await;
    let spokes = service(&db);
    spokes
        .register(&a, registration("appliance-1", hub_a), "user-a")
        .await
        .unwrap();
    let again = spokes
        .register(&a, registration("appliance-1", hub_a), "user-a")
        .await;
    assert!(matches!(again, Err(SpokeError::Exists(_))), "{again:?}");
    spokes
        .register(&b, registration("appliance-1", hub_b), "user-b")
        .await
        .expect("another tenant may use the same name");
    db.remove().await;
}

#[tokio::test]
async fn the_daemon_a_spoke_runs_is_recorded_looked_up_in_its_tenant_and_named_once() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let (a, b) = (tenant("a"), tenant("b"));
    let hub_a = edge(&db, &a, true).await;
    let member = edge(&db, &a, false).await;
    let spokes = service(&db);
    let mut registration_1 = registration("member-1", hub_a);
    registration_1.daemon = Some(member.to_string());
    let first = spokes.register(&a, registration_1, "user-a").await.unwrap();

    let repo = PgSpokeRepository::new(db.pool.clone());
    assert_eq!(
        repo.get(&a, &first.id).await.unwrap().unwrap().daemon,
        Some(member)
    );
    let found = repo.find_by_daemon(&a, &member).await.unwrap();
    assert_eq!(found.map(|s| s.id), Some(first.id));
    assert!(
        repo.find_by_daemon(&b, &member).await.unwrap().is_none(),
        "another tenant finds no spoke by this tenant's daemon"
    );

    // A second spoke naming the same daemon is refused, by the service and
    // by the store beneath it.
    let mut registration_2 = registration("member-2", hub_a);
    registration_2.daemon = Some(member.to_string());
    let again = spokes.register(&a, registration_2, "user-a").await;
    assert!(matches!(again, Err(SpokeError::Invalid(_))), "{again:?}");
    let second = spokes
        .register(&a, registration("member-2", hub_a), "user-a")
        .await
        .unwrap();
    let mut duplicate = second.clone();
    duplicate.id = NodeId::new();
    duplicate.name = "member-3".into();
    duplicate.daemon = Some(member);
    assert!(matches!(
        repo.create(&duplicate).await,
        Err(SpokeRepoError::Exists)
    ));
    assert!(matches!(
        repo.set_daemon(&a, &second.id, &member).await,
        Err(SpokeRepoError::Exists)
    ));

    // Bootstrap records the daemon it enrolled on the spoke it bootstrapped.
    let enrolled = NodeId::new();
    repo.set_daemon(&a, &second.id, &enrolled).await.unwrap();
    assert_eq!(
        repo.find_by_daemon(&a, &enrolled)
            .await
            .unwrap()
            .map(|s| s.id),
        Some(second.id)
    );
    // Another tenant cannot set a daemon on this tenant's spoke.
    let stray = NodeId::new();
    repo.set_daemon(&b, &second.id, &stray).await.unwrap();
    assert_eq!(
        repo.get(&a, &second.id).await.unwrap().unwrap().daemon,
        Some(enrolled)
    );
    db.remove().await;
}

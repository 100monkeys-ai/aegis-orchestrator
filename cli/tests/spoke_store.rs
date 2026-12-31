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
//! runs (migration 071) is recorded and looked up within its tenant alone;
//! a daemon host is a spoke of several hubs, once per hub, and never of
//! itself (migration 072); and a hub ring (ADR-157 Update R1 to R6) is
//! declared only with trust provisioned ahead, heals past its grace,
//! restores past its hold, and keeps each move sealed and audited; and a
//! change of an edge group writes only what it was given.

use std::collections::HashMap;
use std::sync::Arc;

use aegis_orchestrator_core::application::edge::fleet::resolver::{
    EdgeFleetResolver, ResolvedHost,
};
use aegis_orchestrator_core::application::edge::manage_groups::{
    ManageGroupError, ManageGroupsService,
};
use aegis_orchestrator_core::application::edge::manage_rings::{ManageRingsService, RingError};
use aegis_orchestrator_core::application::edge::manage_spokes::{ManageSpokesService, SpokeError};
use aegis_orchestrator_core::domain::cluster::NodePeerStatus;
use aegis_orchestrator_core::domain::edge::{
    EdgeCapabilities, EdgeConnectionState, EdgeDaemon, EdgeDaemonRepository, EdgeGroupId,
    EdgeSelector, EdgeTarget,
};
use aegis_orchestrator_core::domain::edge_ring::{
    HubRingDeclaration, HubRingRepository, MoveReason, RingRepoError,
};
use aegis_orchestrator_core::domain::edge_spoke::{
    SpokeRegistration, SpokeRepoError, SpokeRepository, SSH_HUB_CAPABILITY,
};
use aegis_orchestrator_core::domain::shared_kernel::{NodeId, TenantId};
use aegis_orchestrator_core::infrastructure::edge::{
    EdgeConnectionRegistry, PgEdgeDaemonRepository, PgEdgeGroupRepository, PgHubRingRepository,
    PgSpokeRepository,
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
        "SELECT version FROM _sqlx_migrations WHERE version IN (70, 71, 72) ORDER BY version",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(applied, vec![70, 71, 72]);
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
async fn a_daemon_host_is_a_spoke_of_several_hubs_once_per_hub_and_never_of_itself() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let (a, b) = (tenant("a"), tenant("b"));
    let hub_1 = edge(&db, &a, true).await;
    let hub_2 = edge(&db, &a, true).await;
    let member = edge(&db, &a, false).await;
    let spokes = service(&db);
    let via = |name: &str, hub: NodeId| {
        let mut r = registration(name, hub);
        r.daemon = Some(member.to_string());
        r
    };
    let first = spokes
        .register(&a, via("member-via-1", hub_1), "user-a")
        .await
        .unwrap();
    // Migration 072: the same daemon through a second hub is a second route.
    let second = spokes
        .register(&a, via("member-via-2", hub_2), "user-a")
        .await
        .unwrap();

    let repo = PgSpokeRepository::new(db.pool.clone());
    let routes = repo.list_by_daemon(&a, &member).await.unwrap();
    assert_eq!(
        routes.iter().map(|s| s.id).collect::<Vec<_>>(),
        vec![first.id, second.id],
        "one entry per hub, by name"
    );
    assert!(
        repo.list_by_daemon(&b, &member).await.unwrap().is_empty(),
        "another tenant finds no spoke by this tenant's daemon"
    );

    // The same (hub, daemon) twice is refused, by the service and by the store.
    let again = spokes
        .register(&a, via("member-via-1-again", hub_1), "user-a")
        .await;
    assert!(matches!(again, Err(SpokeError::Invalid(_))), "{again:?}");
    let mut duplicate = first.clone();
    duplicate.id = NodeId::new();
    duplicate.name = "member-via-1-copy".into();
    assert!(matches!(
        repo.create(&duplicate).await,
        Err(SpokeRepoError::Exists)
    ));

    // A hub is never a spoke of itself, whatever writes the row.
    let mut own = first.clone();
    own.id = NodeId::new();
    own.name = "hub-1-of-itself".into();
    own.daemon = Some(hub_1);
    assert!(
        repo.create(&own).await.is_err(),
        "the store refuses a hub as its own daemon"
    );

    // Bootstrap records the daemon it enrolled; a second entry of the same
    // hub cannot name it.
    let plain = spokes
        .register(&a, registration("new-host", hub_1), "user-a")
        .await
        .unwrap();
    let enrolled = NodeId::new();
    repo.set_daemon(&a, &plain.id, &enrolled).await.unwrap();
    assert_eq!(
        repo.list_by_daemon(&a, &enrolled)
            .await
            .unwrap()
            .iter()
            .map(|s| s.id)
            .collect::<Vec<_>>(),
        vec![plain.id]
    );
    let other = spokes
        .register(&a, registration("other-host", hub_1), "user-a")
        .await
        .unwrap();
    assert!(matches!(
        repo.set_daemon(&a, &other.id, &enrolled).await,
        Err(SpokeRepoError::Exists)
    ));
    // Another tenant cannot set a daemon on this tenant's spoke.
    repo.set_daemon(&b, &other.id, &NodeId::new())
        .await
        .unwrap();
    assert_eq!(repo.get(&a, &other.id).await.unwrap().unwrap().daemon, None);
    db.remove().await;
}

fn groups(db: &TestDb) -> ManageGroupsService {
    ManageGroupsService::new(Arc::new(PgEdgeGroupRepository::new(db.pool.clone())))
}

/// Return once a statement on this database waits for a lock.
async fn waiting_for_a_lock(pool: &PgPool) {
    for _ in 0..400 {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_stat_activity
             WHERE datname = current_database() AND wait_event_type = 'Lock'",
        )
        .fetch_one(pool)
        .await
        .expect("read what waits");
        if waiting > 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("no statement waits for a lock");
}

/// A rename leaves the members as they are when it is written, not as they
/// were when it began.
#[tokio::test]
async fn a_rename_brings_no_member_back() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let a = tenant("a");
    let (stays, leaves) = (NodeId::new(), NodeId::new());
    let groups = groups(&db);
    let group = groups
        .create(
            a.clone(),
            "builders".into(),
            EdgeSelector::default(),
            vec![stays, leaves],
            "user-a".into(),
        )
        .await
        .expect("store a group");

    // The rename reads the group, and waits to write until this has.
    let mut other = db.pool.begin().await.expect("begin");
    sqlx::query(
        "UPDATE edge_groups SET pinned_members = array_remove(pinned_members, $1::uuid)
         WHERE id = $2",
    )
    .bind(leaves.0)
    .bind(group.id.0)
    .execute(&mut *other)
    .await
    .expect("take a member out");
    let release = async {
        waiting_for_a_lock(&db.pool).await;
        other.commit().await.expect("commit without the member");
    };
    let rename = groups.amend(&a, group.id, Some("runners".into()), None, None);
    let (renamed, ()) = tokio::join!(rename, release);

    let renamed = renamed.expect("rename the group");
    let stored = groups.get(&a, group.id).await.expect("read the group");
    for (what, group) in [("answered", renamed), ("stored", stored)] {
        assert_eq!(group.name, "runners", "{what}");
        assert_eq!(group.pinned_members, vec![stays], "{what}");
    }
    db.remove().await;
}

#[tokio::test]
async fn a_group_change_writes_each_part_it_is_given_and_leaves_the_rest() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let (a, b) = (tenant("a"), tenant("b"));
    let (first, second) = (NodeId::new(), NodeId::new());
    let groups = groups(&db);
    let create = |name: &str| {
        groups.create(
            a.clone(),
            name.to_string(),
            EdgeSelector::default(),
            vec![first],
            "user-a".into(),
        )
    };
    let id = create("builders").await.expect("store a group").id;
    create("others").await.expect("store another group");
    let linux = EdgeSelector {
        os: Some("linux".into()),
        ..EdgeSelector::default()
    };

    let selected = groups
        .amend(&a, id, None, Some(linux.clone()), None)
        .await
        .expect("change the selector");
    assert_eq!(selected.name, "builders");
    assert_eq!(selected.selector, linux);
    assert_eq!(selected.pinned_members, vec![first]);

    let pinned = groups
        .amend(&a, id, None, None, Some(vec![second]))
        .await
        .expect("change the members");
    assert_eq!(pinned.selector, linux);
    assert_eq!(pinned.pinned_members, vec![second]);

    let emptied = groups
        .amend(&a, id, None, None, Some(Vec::new()))
        .await
        .expect("take every member out");
    assert!(emptied.pinned_members.is_empty());

    let taken = groups
        .amend(&a, id, Some("others".into()), None, None)
        .await;
    assert!(matches!(taken, Err(ManageGroupError::Exists)), "{taken:?}");
    let foreign = groups.amend(&b, id, Some("mine".into()), None, None).await;
    assert!(
        matches!(foreign, Err(ManageGroupError::CrossTenant)),
        "{foreign:?}"
    );
    let unknown = groups
        .amend(&a, EdgeGroupId::new(), Some("none".into()), None, None)
        .await;
    assert!(
        matches!(unknown, Err(ManageGroupError::NotFound)),
        "{unknown:?}"
    );

    let stored = groups.get(&a, id).await.expect("read the group");
    assert_eq!(stored.name, "builders");
    assert_eq!(stored.selector, linux);
    assert!(stored.pinned_members.is_empty());
    db.remove().await;
}

/// The platform's ring in miniature: four hubs of one tenant, each a spoke
/// of every other (R2), declared in order.
async fn ring_of_four(db: &TestDb, t: &TenantId) -> [NodeId; 4] {
    let ids = [
        edge(db, t, true).await,
        edge(db, t, true).await,
        edge(db, t, true).await,
        edge(db, t, true).await,
    ];
    let spokes = service(db);
    for m in &ids {
        for h in ids.iter().filter(|h| *h != m) {
            let mut r = registration(&format!("{m}-via-{h}"), *h);
            r.daemon = Some(m.to_string());
            r.ssh_key = "edge-hub/key#private_key".into();
            spokes.register(t, r, "user-a").await.unwrap();
        }
    }
    ids
}

fn rings(db: &TestDb, registry: &EdgeConnectionRegistry) -> ManageRingsService {
    ManageRingsService::new(
        Arc::new(PgEdgeDaemonRepository::new(db.pool.clone())),
        Arc::new(PgSpokeRepository::new(db.pool.clone())),
        Arc::new(PgHubRingRepository::new(db.pool.clone())),
        registry.clone(),
    )
}

fn declaration(ids: &[NodeId]) -> HubRingDeclaration {
    HubRingDeclaration {
        name: "platform".into(),
        members: ids.iter().map(|m| m.to_string()).collect(),
        grace_seconds: Some(60),
        hold_seconds: Some(300),
    }
}

#[tokio::test]
async fn a_ring_is_declared_only_with_trust_provisioned_ahead_and_heals_with_sealed_audited_moves()
{
    let Some(db) = TestDb::create().await else {
        return;
    };
    let (a, b) = (tenant("a"), tenant("b"));
    let ids = ring_of_four(&db, &a).await;
    let registry = EdgeConnectionRegistry::new();
    let service = rings(&db, &registry);

    // Missing trust is refused with its reason: a fifth hub nobody pins.
    let stranger = edge(&db, &a, true).await;
    let mut five = ids.to_vec();
    five.push(stranger);
    let refused = service.declare(&a, declaration(&five), "user-a").await;
    assert!(
        matches!(&refused, Err(RingError::Invalid(p)) if p.iter().any(|p| p.contains("is not a spoke of hub"))),
        "{refused:?}"
    );
    // Another tenant cannot declare a ring over these edges.
    let foreign = service.declare(&b, declaration(&ids), "user-b").await;
    assert!(matches!(foreign, Err(RingError::Invalid(_))), "{foreign:?}");

    let declared = service
        .declare(&a, declaration(&ids), "user-a")
        .await
        .unwrap();
    let ring = declared.ring.id;
    let spokes_before: i64 = sqlx::query_scalar("SELECT count(*) FROM edge_spokes")
        .fetch_one(&db.pool)
        .await
        .unwrap();

    // Every member but the first is connected; past the grace, the second
    // member re-homes from the first to the last.
    let mut guards = Vec::new();
    for m in &ids[1..] {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        guards.push((registry.register(*m, tx), _rx));
    }
    let t0 = Utc::now();
    assert!(service.heal_once(t0).await.unwrap().is_empty());
    assert!(service
        .heal_once(t0 + chrono::Duration::seconds(30))
        .await
        .unwrap()
        .is_empty());
    let moved = service
        .heal_once(t0 + chrono::Duration::seconds(61))
        .await
        .unwrap();
    assert_eq!(moved.len(), 1, "{moved:?}");
    assert_eq!(
        (moved[0].member, moved[0].from, moved[0].to),
        (ids[1], Some(ids[0]), Some(ids[3]))
    );
    assert_eq!(moved[0].reason, MoveReason::Rehome);

    // The route to the re-homed member is the effective hub's entry.
    let resolver =
        resolver(&db, &registry).with_rings(Arc::new(PgHubRingRepository::new(db.pool.clone())));
    let route = resolver
        .route_for_daemon(&a, &ids[1])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(route.hub, ids[3]);

    // The first member returns; past the hold the declared ring is restored.
    let (tx, _rx0) = tokio::sync::mpsc::channel(1);
    let _back = registry.register(ids[0], tx);
    assert!(service
        .heal_once(t0 + chrono::Duration::seconds(100))
        .await
        .unwrap()
        .is_empty());
    let restored = service
        .heal_once(t0 + chrono::Duration::seconds(401))
        .await
        .unwrap();
    assert_eq!(restored.len(), 1, "{restored:?}");
    assert_eq!(restored[0].reason, MoveReason::Restore);
    assert_eq!(restored[0].to, Some(ids[0]));
    let route = resolver
        .route_for_daemon(&a, &ids[1])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(route.hub, ids[0]);

    // Each move is kept in the ring's digest chain and in the audit log.
    let moves = service.moves(&a, &ring).await.unwrap();
    assert_eq!(moves.len(), 2);
    assert!(moves.iter().all(|m| m.verifies()), "{moves:?}");
    assert_eq!(moves[0].prev_digest, "");
    assert_eq!(moves[1].prev_digest, moves[0].digest);
    assert!(
        moves.iter().all(|m| m.spoke_id.is_some()),
        "each names the entry used"
    );
    let audited: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM admin_audit_log WHERE target_resource LIKE 'edge-ring:%' ORDER BY created_at",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(audited, vec!["edge.ring.rehome", "edge.ring.restore"]);
    assert!(
        service.moves(&b, &ring).await.is_err(),
        "another tenant reads no moves"
    );

    // Healing added no spoke, no pin and no key.
    let spokes_after: i64 = sqlx::query_scalar("SELECT count(*) FROM edge_spokes")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(spokes_before, spokes_after);

    // A step over a stale revision is dropped: a second process's step.
    let state = PgHubRingRepository::new(db.pool.clone())
        .get(&a, &ring)
        .await
        .unwrap()
        .unwrap();
    let repo = PgHubRingRepository::new(db.pool.clone());
    repo.record_step(&state.ring, state.revision, &state.health, &[])
        .await
        .unwrap();
    assert!(matches!(
        repo.record_step(&state.ring, state.revision, &state.health, &[])
            .await,
        Err(RingRepoError::Stale)
    ));
    drop(guards);
    db.remove().await;
}

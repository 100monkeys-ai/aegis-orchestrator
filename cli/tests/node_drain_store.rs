// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! An operator drains a node (AEGIS ADR-152, Update `node-drain-2027-01-01`),
//! against a real PostgreSQL holding the migrated schema:
//!
//! - a heartbeat, a registration, a renewed lease and a restart leave the
//!   order standing, and only its end brings the node back;
//! - a drained node is given no execution and no workflow state, and keeps
//!   the states it has and those only it can run;
//! - the last node that runs work is not drained, also by two orders at once;
//! - each act is one row of `admin_audit_log`, and is undone without it.
//!
//! CI sets `AEGIS_TEST_POSTGRES_URL`; elsewhere the tests say they were
//! skipped and pass.

use std::sync::Arc;
use std::time::Duration;

use aegis_orchestrator::daemon::migrations::{apply_migrations, MIGRATOR};
use aegis_orchestrator_core::application::cluster::{
    HeartbeatRequest, HeartbeatUseCase, LeaseTiming, NodeCommand, NodeMembership,
};
use aegis_orchestrator_core::domain::cluster::{
    NodeCapabilityAdvertisement, NodeClusterRepository, NodeId, NodePeer, NodePeerStatus, NodeRole,
};
use aegis_orchestrator_core::domain::cluster_membership::{
    DrainAct, MemberState, NodeDrainRepository, NodeJoin, PlacementRepository,
};
use aegis_orchestrator_core::domain::step_room::{Choice, Room, StepAsk, StepRoomRepository};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::cluster::step_room_repo::PgStepRoomRepository;
use aegis_orchestrator_core::infrastructure::cluster::{
    PgNodeClusterRepository, PgNodeDrainRepository, PgNodeLeaseRepository, PgPlacementRepository,
};
use chrono::Utc;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use uuid::Uuid;

const OPERATOR: &str = "op-ada";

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

struct Db {
    server: PgPool,
    name: String,
    pool: PgPool,
}

impl Db {
    async fn new() -> Option<Self> {
        let url = postgres_url()?;
        let server = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("connect to the test PostgreSQL");
        let name = format!("aegis_node_drain_{}", Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&server)
            .await
            .expect("create the test database");
        let options: PgConnectOptions = url.parse::<PgConnectOptions>().unwrap().database(&name);
        let pool = PgPoolOptions::new()
            .max_connections(8)
            .connect_with(options)
            .await
            .expect("connect to the test database");
        apply_migrations(&pool).await.expect("migrations apply");
        Some(Self { server, name, pool })
    }

    async fn drop(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP DATABASE {} WITH (FORCE)", self.name))
            .execute(&self.server)
            .await
            .expect("drop the test database");
    }

    fn drains(&self) -> PgNodeDrainRepository {
        PgNodeDrainRepository::new(self.pool.clone())
    }

    /// An operator approved `node` before it starts.
    async fn approved(&self, node: NodeId) {
        sqlx::query(
            "INSERT INTO registered_nodes (node_id, role, registry_status) \
             VALUES ($1, 'hybrid', 'active') ON CONFLICT (node_id) DO NOTHING",
        )
        .bind(node.0)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    /// `node`, which is approved, as a process that starts now.
    async fn start(&self, node_id: NodeId) -> Arc<NodeMembership> {
        self.approved(node_id).await;
        NodeMembership::join(
            Arc::new(PgNodeLeaseRepository::new(self.pool.clone())),
            NodeJoin {
                node_id,
                role: "hybrid".to_string(),
                public_key: vec![9; 32],
                grpc_address: "10.0.0.11:50056".to_string(),
                vrack_address: None,
                lease_ttl: Duration::ZERO,
                max_executions: Some(4),
                display_name: None,
            },
            LeaseTiming::new(Duration::from_secs(3), Duration::from_secs(60)).unwrap(),
        )
        .await
        .expect("the node joins")
    }

    async fn status(&self, node: NodeId) -> String {
        sqlx::query_scalar("SELECT status FROM cluster_nodes WHERE node_id = $1")
            .bind(node.0)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    /// A running workflow run of `u-1`.
    async fn run(&self) -> Uuid {
        let id = Uuid::new_v4();
        let mut tx = self.pool.begin().await.unwrap();
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO workflow_executions (id, tenant_id, workflow_id, temporal_workflow_id, \
             temporal_run_id, status, security_context_name) \
             VALUES ($1, 'u-1', $2, 'w', 'r', 'running', 'zaru-free')",
        )
        .bind(id)
        .bind(Uuid::new_v4())
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        id
    }

    async fn acts(&self) -> Vec<(String, String, String)> {
        sqlx::query_as(
            "SELECT actor_id, action, target_resource FROM admin_audit_log ORDER BY created_at, id",
        )
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }
}

fn gib(memory: u64, cpus: u64) -> Room {
    Room {
        cpu_millis: cpus * 1_000,
        memory_bytes: memory * 1_073_741_824,
    }
}

fn ask(run: Uuid, state: &str, only: Option<NodeId>) -> StepAsk {
    StepAsk {
        tenant_id: TenantId::new("u-1").unwrap(),
        run,
        state: state.to_string(),
        room: gib(2, 1),
        only,
    }
}

#[test]
fn the_migration_ships_and_every_write_is_bounded() {
    let sql = MIGRATOR
        .iter()
        .find(|m| m.sql.contains("CREATE TABLE IF NOT EXISTS node_drains"))
        .expect("the migration of the drains ships");
    assert!(!sql.sql.contains("DROP "), "forward only");
    for (name, sql) in aegis_orchestrator_core::infrastructure::cluster::node_drain_repo::STATEMENTS
    {
        let words = sql.to_ascii_lowercase();
        let words: Vec<_> = words.split_whitespace().collect();
        if matches!(words.first(), Some(&"update") | Some(&"delete")) {
            assert!(words.contains(&"where"), "{name}: {sql}");
        }
    }
}

#[tokio::test]
async fn a_drain_stands_through_a_renewal_and_a_restart_until_an_operator_ends_it() {
    let Some(db) = Db::new().await else { return };
    let (node, peer) = (NodeId::new(), NodeId::new());
    let me = db.start(node).await;
    db.start(peer).await;
    let drains = db.drains();
    let placement = PgPlacementRepository::new(db.pool.clone());
    assert_eq!(placement.candidates(peer).await.unwrap().len(), 1);

    let DrainAct::Changed = drains.order(node, OPERATOR).await.unwrap() else {
        panic!("the node is not drained");
    };
    assert!(placement.candidates(peer).await.unwrap().is_empty());
    me.renew_once().await;
    assert_eq!(me.state(), MemberState::Draining, "within one renewal");
    assert_eq!(db.status(node).await, "draining");

    let again = db.start(node).await;
    assert_eq!(
        again.state(),
        MemberState::Draining,
        "known before it takes any work"
    );
    again.renew_once().await;
    assert_eq!(db.status(node).await, "draining");
    assert!(placement.candidates(peer).await.unwrap().is_empty());
    let view = drains.view(node).await.unwrap().expect("a known node");
    assert_eq!(view.order.expect("it stands").ordered_by, OPERATOR);

    // Ordering it again changes nothing.
    let act = drains.order(node, "op-bob").await.unwrap();
    assert_eq!(act, DrainAct::Unchanged);

    assert_eq!(drains.end(node, OPERATOR).await.unwrap(), DrainAct::Changed);
    again.renew_once().await;
    assert_eq!(again.state(), MemberState::Active);
    assert_eq!(placement.candidates(peer).await.unwrap().len(), 1);
    let act = drains.end(node, OPERATOR).await.unwrap();
    assert_eq!(act, DrainAct::Unchanged);

    let target = format!("node/{}", node.0);
    let act = |action: &str| (OPERATOR.to_string(), action.to_string(), target.clone());
    assert_eq!(
        db.acts().await,
        [act("cluster.node.drain"), act("cluster.node.drain_end")]
    );
    db.drop().await;
}

/// A worker that reaches no database hears its orders in the answers to its
/// heartbeats.
#[tokio::test]
async fn a_separate_worker_hears_of_the_drain_and_of_its_end_at_its_heartbeat() {
    let Some(db) = Db::new().await else { return };
    db.start(NodeId::new()).await;
    let peers = Arc::new(PgNodeClusterRepository::new(db.pool.clone()));
    let worker = NodePeer {
        node_id: NodeId::new(),
        role: NodeRole::Worker,
        public_key: vec![1; 32],
        capabilities: NodeCapabilityAdvertisement::default(),
        grpc_address: "10.0.0.7:50056".to_string(),
        status: NodePeerStatus::Active,
        last_heartbeat_at: Utc::now(),
        registered_at: Utc::now(),
    };
    let node = worker.node_id;
    db.approved(node).await;
    peers.upsert_peer(&worker).await.unwrap();
    let heartbeats = HeartbeatUseCase::new(peers.clone());
    let beat = |status| {
        heartbeats.execute(HeartbeatRequest {
            node_id: node,
            status,
            active_executions: 2,
            available_memory_gb: 0,
            cpu_utilization_percent: 1.0,
        })
    };
    use NodePeerStatus::{Active, Draining};
    assert!(beat(Active).await.unwrap().pending_commands.is_empty());

    let act = db.drains().order(node, OPERATOR).await.unwrap();
    assert_eq!(act, DrainAct::Changed);
    peers.upsert_peer(&worker).await.unwrap();
    let status = db.status(node).await;
    assert_eq!(status, "draining", "registering ended the drain");
    let told = beat(Active).await.unwrap().pending_commands;
    assert!(matches!(told[..], [NodeCommand::Drain(true)]), "{told:?}");
    let told = beat(Draining).await.unwrap().pending_commands;
    assert!(told.is_empty(), "it obeys already: {told:?}");
    let view = db.drains().view(node).await.unwrap().unwrap();
    assert_eq!((view.runs, view.is_empty()), (2, false));

    let act = db.drains().end(node, OPERATOR).await.unwrap();
    assert_eq!(act, DrainAct::Changed);
    let told = beat(Draining).await.unwrap().pending_commands;
    assert!(matches!(told[..], [NodeCommand::Drain(false)]), "{told:?}");
    assert_eq!(db.status(node).await, "active");
    db.drop().await;
}

#[tokio::test]
async fn a_drained_node_gets_no_new_state_and_keeps_those_only_it_can_run() {
    let Some(db) = Db::new().await else { return };
    let (large, small) = (NodeId::new(), NodeId::new());
    let me = db.start(large).await;
    db.start(small).await;
    let rooms = PgStepRoomRepository::new(db.pool.clone(), None);
    rooms.lend(large, gib(16, 8)).await.unwrap();
    rooms.lend(small, gib(4, 2)).await.unwrap();
    let begun = ask(db.run().await, "TEST", None);
    assert_eq!(rooms.take(&begun).await.unwrap().choice, Choice::On(large));

    db.drains().order(large, OPERATOR).await.unwrap();
    me.renew_once().await;
    let new = ask(db.run().await, "TEST", None);
    assert_eq!(rooms.take(&new).await.unwrap().choice, Choice::On(small));
    assert_eq!(
        rooms.take(&begun).await.unwrap().choice,
        Choice::On(large),
        "a state that is tried again keeps its room"
    );
    let later = ask(begun.run, "PACKAGE", Some(large));
    assert_eq!(
        rooms.take(&later).await.unwrap().choice,
        Choice::On(large),
        "its run's image is only there"
    );
    let view = db.drains().view(large).await.unwrap().unwrap();
    assert_eq!((view.states, view.is_empty()), (2, false));

    // Its container engine is lost: it can keep no promise then.
    rooms.takes_steps(large, false).await.unwrap();
    let lost = ask(begun.run, "PUBLISH", Some(large));
    let choice = rooms.take(&lost).await.unwrap().choice;
    assert!(matches!(choice, Choice::Full { .. }), "{choice:?}");
    rooms.takes_steps(large, true).await.unwrap();

    for state in ["TEST", "PACKAGE", "PUBLISH"] {
        rooms
            .give_back(&TenantId::new("u-1").unwrap(), begun.run, state)
            .await
            .unwrap();
    }
    assert!(db.drains().view(large).await.unwrap().unwrap().is_empty());

    db.drains().end(large, OPERATOR).await.unwrap();
    me.renew_once().await;
    let next = ask(db.run().await, "TEST", None);
    assert_eq!(rooms.take(&next).await.unwrap().choice, Choice::On(large));
    db.drop().await;
}

#[tokio::test]
async fn the_last_node_that_runs_work_is_not_drained() {
    let Some(db) = Db::new().await else { return };
    let (a, b) = (NodeId::new(), NodeId::new());
    db.start(a).await;
    let drains = db.drains();
    assert_eq!(drains.order(a, OPERATOR).await.unwrap(), DrainAct::LastNode);
    assert_eq!(
        drains.order(NodeId::new(), OPERATOR).await.unwrap(),
        DrainAct::UnknownNode
    );
    assert!(db.acts().await.is_empty(), "a refused order left a row");

    db.start(b).await;
    let (one, two) = tokio::join!(drains.order(a, OPERATOR), drains.order(b, OPERATOR));
    let mut acts = [one.unwrap(), two.unwrap()];
    acts.sort_by_key(|act| *act == DrainAct::LastNode);
    assert_eq!(acts, [DrainAct::Changed, DrainAct::LastNode]);
    assert_eq!(db.acts().await.len(), 1);
    db.drop().await;
}

#[tokio::test]
async fn an_act_whose_audit_row_fails_is_undone() {
    let Some(db) = Db::new().await else { return };
    let (node, peer) = (NodeId::new(), NodeId::new());
    db.start(node).await;
    db.start(peer).await;
    let drains = db.drains();
    let refuse = "ALTER TABLE admin_audit_log ADD CONSTRAINT no_rows CHECK (false) NOT VALID";
    let allow = "ALTER TABLE admin_audit_log DROP CONSTRAINT no_rows";
    sqlx::query(refuse).execute(&db.pool).await.unwrap();
    assert!(drains.order(node, OPERATOR).await.is_err());
    assert!(drains.view(node).await.unwrap().unwrap().order.is_none());
    assert_eq!(db.status(node).await, "active");

    sqlx::query(allow).execute(&db.pool).await.unwrap();
    drains.order(node, OPERATOR).await.unwrap();
    sqlx::query(refuse).execute(&db.pool).await.unwrap();
    assert!(drains.end(node, OPERATOR).await.is_err());
    assert!(drains.view(node).await.unwrap().unwrap().order.is_some());
    db.drop().await;
}

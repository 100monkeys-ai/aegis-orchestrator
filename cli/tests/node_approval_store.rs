// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A new node waits until an operator approves it (AEGIS ADR-061, Update of
//! 2027-01-01, DEC-61 clause 6), against a real PostgreSQL holding the
//! migrated schema:
//!
//! - the first member of an installation is admitted at once, and of two that
//!   start together only one is the first;
//! - a waiting node keeps its lease and is given no execution, no workflow
//!   state and no duty, until it is approved, without a restart;
//! - a rejected node is refused on each way in, and its unused enrolment
//!   tokens admit nobody;
//! - a renewed lease brings back no node that the registry does not admit;
//! - the nodes from before the rule stay admitted.
//!
//! CI sets `AEGIS_TEST_POSTGRES_URL`; elsewhere the tests say they were
//! skipped and pass.

use std::sync::Arc;
use std::time::Duration;

use aegis_orchestrator::daemon::migrations::{apply_migrations, MIGRATOR};
use aegis_orchestrator_core::application::cluster::{
    LeaseTiming, NodeMembership, RegisterNodeRequest, RegisterNodeUseCase,
};
use aegis_orchestrator_core::domain::cluster::{
    ClusterEnrolmentTokenRepository, NodeCapabilityAdvertisement, NodeClusterRepository, NodeId,
    NodePeer, NodePeerStatus, NodeRegistryRepository, NodeRole, RegistryStatus,
};
use aegis_orchestrator_core::domain::cluster_membership::{
    AdmissionAct, ClusterDutyName, ClusterDutyRepository, MemberState, NodeAdmissionRepository,
    NodeJoin, PlacementRepository,
};
use aegis_orchestrator_core::domain::step_room::{Choice, Room, StepAsk, StepRoomRepository};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::cluster::node_admission_repo::STATEMENTS;
use aegis_orchestrator_core::infrastructure::cluster::step_room_repo::PgStepRoomRepository;
use aegis_orchestrator_core::infrastructure::cluster::{
    PgClusterDutyRepository, PgClusterEnrolmentTokenRepository, PgNodeAdmissionRepository,
    PgNodeClusterRepository, PgNodeLeaseRepository, PgNodeRegistryRepository,
    PgPlacementRepository,
};
use chrono::Utc;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use uuid::Uuid;

const OPERATOR: &str = "op-ada";
const TTL: Duration = Duration::from_secs(60);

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
        let name = format!("aegis_node_approval_{}", Uuid::new_v4().simple());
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

    fn admission(&self) -> PgNodeAdmissionRepository {
        PgNodeAdmissionRepository::new(self.pool.clone())
    }

    fn registry(&self) -> PgNodeRegistryRepository {
        PgNodeRegistryRepository::new(self.pool.clone())
    }

    /// `node` as a member's process that starts now.
    async fn start(&self, node_id: NodeId) -> anyhow::Result<Arc<NodeMembership>> {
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
                display_name: Some("node-eleven".to_string()),
            },
            LeaseTiming::new(Duration::from_secs(3), TTL).unwrap(),
        )
        .await
    }

    async fn standing(&self, node: NodeId) -> RegistryStatus {
        self.registry()
            .find_registered_node(&node)
            .await
            .unwrap()
            .expect("the registry knows the node")
            .registry_status
    }

    async fn acts(&self) -> Vec<(String, String, String)> {
        sqlx::query_as(
            "SELECT actor_id, action, target_resource FROM admin_audit_log ORDER BY created_at, id",
        )
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    /// A workflow state of a running run of `u-1` that asks for room.
    async fn ask(&self) -> StepAsk {
        let run = Uuid::new_v4();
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
        .bind(run)
        .bind(Uuid::new_v4())
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        StepAsk {
            tenant_id: TenantId::new("u-1").unwrap(),
            run,
            state: "TEST".to_string(),
            room: gib(2, 1),
            only: None,
        }
    }
}

fn gib(memory: u64, cpus: u64) -> Room {
    Room {
        cpu_millis: cpus * 1_000,
        memory_bytes: memory * 1_073_741_824,
    }
}

fn target(node: NodeId) -> String {
    format!("node/{}", node.0)
}

fn worker(node_id: NodeId) -> NodePeer {
    NodePeer {
        node_id,
        role: NodeRole::Worker,
        public_key: vec![1; 32],
        capabilities: NodeCapabilityAdvertisement::default(),
        grpc_address: "10.0.0.7:50056".to_string(),
        status: NodePeerStatus::Active,
        last_heartbeat_at: Utc::now(),
        registered_at: Utc::now(),
    }
}

#[test]
fn every_write_of_an_approval_is_bounded() {
    for (name, sql) in STATEMENTS {
        let words = sql.to_ascii_lowercase();
        let words: Vec<_> = words.split_whitespace().collect();
        if matches!(words.first(), Some(&"update") | Some(&"delete")) {
            assert!(words.contains(&"where"), "{name}: {sql}");
        }
    }
}

#[tokio::test]
async fn a_new_member_is_given_nothing_until_it_is_approved_and_then_without_a_restart() {
    let Some(db) = Db::new().await else { return };
    let (first, new) = (NodeId::new(), NodeId::new());
    let one = db.start(first).await.expect("the first node joins");
    assert_eq!(
        one.state(),
        MemberState::Active,
        "nobody is there to approve it"
    );
    assert_eq!(db.standing(first).await, RegistryStatus::Active);
    assert_eq!(
        db.acts().await,
        [(
            target(first),
            "cluster.node.approve".to_string(),
            target(first)
        )],
        "an audit row says why"
    );

    let me = db.start(new).await.expect("a waiting node keeps its lease");
    let duties = PgClusterDutyRepository::new(db.pool.clone());
    let duty = ClusterDutyName::GOAL_EXPIRY;
    duties.ensure(duty).await.unwrap();
    let placement = PgPlacementRepository::new(db.pool.clone());
    let rooms = PgStepRoomRepository::new(db.pool.clone(), None);
    // The first node is too small for the states that ask.
    rooms.lend(first, gib(1, 1)).await.unwrap();
    rooms.lend(new, gib(16, 8)).await.unwrap();
    let peers = PgNodeClusterRepository::new(db.pool.clone());
    for round in ["as it starts", "after a renewal", "after a restart"] {
        match round {
            "after a renewal" => {
                me.renew_once().await;
                assert_eq!(me.state(), MemberState::Draining, "{round}");
            }
            "after a restart" => {
                let again = db.start(new).await.unwrap();
                assert_eq!(again.state(), MemberState::Draining, "{round}");
            }
            _ => assert_eq!(me.state(), MemberState::Draining, "{round}"),
        }
        assert_eq!(db.standing(new).await, RegistryStatus::Pending, "{round}");
        let candidates = placement.candidates(first).await.unwrap();
        assert!(candidates.is_empty(), "{round}: it was offered a run");
        let routable = peers
            .list_peers_by_status(NodePeerStatus::Active)
            .await
            .unwrap();
        assert!(routable.iter().all(|peer| peer.node_id == first), "{round}");
        let taken = duties.try_acquire(duty, me.process(), TTL).await.unwrap();
        assert_eq!(taken, None, "{round}: it took a duty");
        let asked = db.ask().await;
        let choice = rooms.take(&asked).await.unwrap().choice;
        assert_ne!(choice, Choice::On(new), "{round}: it was given a state");
        rooms
            .give_back(&asked.tenant_id, asked.run, &asked.state)
            .await
            .unwrap();
        assert!(!db.admission().is_admitted(&new).await.unwrap(), "{round}");
    }

    let waiting = db.admission().waiting().await.unwrap();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].node.node_id, new);
    assert_eq!(waiting[0].display_name.as_deref(), Some("node-eleven"));
    assert_eq!(waiting[0].grpc_address.as_deref(), Some("10.0.0.11:50056"));
    assert!(waiting[0].last_heartbeat_at.is_some());

    let running = db.start(new).await.unwrap();
    let act = db.admission().approve(&new, OPERATOR).await.unwrap();
    assert_eq!(act, AdmissionAct::Changed);
    assert_eq!(placement.candidates(first).await.unwrap().len(), 1);
    running.renew_once().await;
    assert_eq!(running.state(), MemberState::Active);
    assert!(duties
        .try_acquire(duty, running.process(), TTL)
        .await
        .unwrap()
        .is_some());
    let choice = rooms.take(&db.ask().await).await.unwrap().choice;
    assert_eq!(choice, Choice::On(new));
    assert!(db.admission().is_admitted(&new).await.unwrap());
    assert!(db.admission().waiting().await.unwrap().is_empty());

    // Approving it again changes nothing and is not audited again.
    let act = db.admission().approve(&new, "op-bob").await.unwrap();
    assert_eq!(act, AdmissionAct::Unchanged);
    let approved = (
        OPERATOR.to_string(),
        "cluster.node.approve".to_string(),
        target(new),
    );
    assert_eq!(db.acts().await[1..], [approved]);
    db.drop().await;
}

#[tokio::test]
async fn of_two_nodes_that_start_together_one_is_the_first() {
    let Some(db) = Db::new().await else { return };
    let (a, b) = (NodeId::new(), NodeId::new());
    let (one, two) = tokio::join!(db.start(a), db.start(b));
    let mut states = [one.unwrap().state(), two.unwrap().state()];
    states.sort_by_key(|state| *state == MemberState::Draining);
    assert_eq!(states, [MemberState::Active, MemberState::Draining]);
    assert_eq!(db.acts().await.len(), 1);
    db.drop().await;
}

#[tokio::test]
async fn a_rejected_node_is_refused_on_each_way_in_until_an_operator_undoes_it() {
    let Some(db) = Db::new().await else { return };
    db.start(NodeId::new()).await.unwrap();
    let node = NodeId::new();
    let me = db.start(node).await.unwrap();
    let tokens = PgClusterEnrolmentTokenRepository::new(db.pool.clone());
    let day = chrono::Duration::days(1);
    let issued = tokens.issue(&node, NodeRole::Hybrid, day).await.unwrap();
    let other = NodeId::new();
    let kept = tokens.issue(&other, NodeRole::Worker, day).await.unwrap();

    let act = db.admission().reject(&node, OPERATOR).await.unwrap();
    assert_eq!(act, AdmissionAct::Changed);
    assert_eq!(db.standing(node).await, RegistryStatus::Rejected);
    me.renew_once().await;
    assert_eq!(
        me.state(),
        MemberState::Draining,
        "it runs on, without work"
    );

    let refused = db.start(node).await.err().expect("a rejected node joined");
    assert!(format!("{refused:#}").contains("rejected"), "{refused:#}");
    let peers = Arc::new(PgNodeClusterRepository::new(db.pool.clone()));
    let register = RegisterNodeUseCase::new(peers, Arc::new(db.registry()), NodeId::new());
    let refused = register
        .execute(RegisterNodeRequest {
            node_id: node,
            capabilities: NodeCapabilityAdvertisement::default(),
            grpc_address: "10.0.0.11:50056".to_string(),
        })
        .await
        .err()
        .expect("a rejected node registered");
    assert!(refused.to_string().contains("rejected"), "{refused}");
    assert!(tokens
        .redeem(&issued.token, &node, NodeRole::Hybrid)
        .await
        .is_err());
    tokens
        .redeem(&kept.token, &other, NodeRole::Worker)
        .await
        .expect("another node's token still admits it");

    // Only a node that waits is approved; a rejection is undone first.
    let act = db.admission().approve(&node, OPERATOR).await.unwrap();
    assert_eq!(act, AdmissionAct::NotWaiting(RegistryStatus::Rejected));
    let back = db
        .registry()
        .set_decommissioned(&node, false, OPERATOR)
        .await
        .unwrap()
        .expect("the node is registered");
    assert_eq!(back.registry_status, RegistryStatus::Pending);
    let again = db.start(node).await.expect("it may ask again");
    assert_eq!(again.state(), MemberState::Draining, "and waits again");
    db.admission().approve(&node, OPERATOR).await.unwrap();
    let act = db.admission().reject(&node, OPERATOR).await.unwrap();
    assert_eq!(act, AdmissionAct::NotWaiting(RegistryStatus::Active));
    let act = db.admission().reject(&NodeId::new(), OPERATOR).await;
    assert_eq!(act.unwrap(), AdmissionAct::UnknownNode);
    let acts: Vec<String> = db.acts().await.into_iter().map(|act| act.1).collect();
    assert_eq!(
        acts,
        [
            "cluster.node.approve",
            "cluster.node.reject",
            "cluster.node.recommission",
            "cluster.node.approve"
        ]
    );
    db.drop().await;
}

#[tokio::test]
async fn a_renewed_lease_brings_back_no_decommissioned_member() {
    let Some(db) = Db::new().await else { return };
    let (first, node) = (NodeId::new(), NodeId::new());
    db.start(first).await.unwrap();
    let me = db.start(node).await.unwrap();
    db.admission().approve(&node, OPERATOR).await.unwrap();
    me.renew_once().await;
    assert_eq!(me.state(), MemberState::Active);

    db.registry()
        .set_decommissioned(&node, true, OPERATOR)
        .await
        .unwrap()
        .expect("the node is registered");
    me.renew_once().await;
    assert_eq!(me.state(), MemberState::Draining);
    let placement = PgPlacementRepository::new(db.pool.clone());
    assert!(placement.candidates(first).await.unwrap().is_empty());
    let refused = db.start(node).await.err().expect("it joined again");
    assert!(
        format!("{refused:#}").contains("decommissioned"),
        "{refused:#}"
    );
    db.drop().await;
}

/// A worker that joins through a controller has no lease: the approval itself
/// puts it among the peers that are given work.
#[tokio::test]
async fn a_worker_that_registers_waits_and_works_once_it_is_approved() {
    let Some(db) = Db::new().await else { return };
    db.start(NodeId::new()).await.unwrap();
    let peers = Arc::new(PgNodeClusterRepository::new(db.pool.clone()));
    let node = NodeId::new();
    peers.upsert_peer(&worker(node)).await.unwrap();
    let register = RegisterNodeUseCase::new(peers.clone(), Arc::new(db.registry()), NodeId::new());
    register
        .execute(RegisterNodeRequest {
            node_id: node,
            capabilities: NodeCapabilityAdvertisement::default(),
            grpc_address: "10.0.0.7:50056".to_string(),
        })
        .await
        .expect("a waiting node registers");
    assert_eq!(db.standing(node).await, RegistryStatus::Pending);
    let status = || async { peers.find_peer(&node).await.unwrap().unwrap().status };
    assert_eq!(status().await, NodePeerStatus::Unhealthy);

    db.admission().approve(&node, OPERATOR).await.unwrap();
    assert_eq!(status().await, NodePeerStatus::Active);
    let routable = peers
        .list_peers_by_status(NodePeerStatus::Active)
        .await
        .unwrap();
    assert!(routable.iter().any(|peer| peer.node_id == node));
    db.drop().await;
}

/// The nodes that run when the rule arrives are admitted, whether or not the
/// registry had a record of them; a decommissioned one stays out.
#[tokio::test]
async fn the_migration_admits_the_nodes_that_were_there() {
    let Some(db) = Db::new().await else { return };
    let (unrecorded, pending, out) = (NodeId::new(), NodeId::new(), NodeId::new());
    sqlx::query(
        "INSERT INTO cluster_nodes (node_id, role, public_key, grpc_address) \
         VALUES ($1, 'hybrid', $2, '10.0.0.9:50056')",
    )
    .bind(unrecorded.0)
    .bind(vec![1u8; 32])
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO registered_nodes (node_id, role, registry_status) \
         VALUES ($1, 'worker', 'pending'), ($2, 'worker', 'decommissioned')",
    )
    .bind(pending.0)
    .bind(out.0)
    .execute(&db.pool)
    .await
    .unwrap();
    let migration = MIGRATOR
        .iter()
        .find(|m| m.sql.contains("'rejected'"))
        .expect("the migration ships");
    sqlx::raw_sql(&migration.sql)
        .execute(&db.pool)
        .await
        .expect("applying it again is accepted");
    assert_eq!(db.standing(unrecorded).await, RegistryStatus::Active);
    assert_eq!(db.standing(pending).await, RegistryStatus::Active);
    assert_eq!(db.standing(out).await, RegistryStatus::Decommissioned);
    db.drop().await;
}

#[tokio::test]
async fn an_approval_whose_audit_row_fails_is_undone() {
    let Some(db) = Db::new().await else { return };
    db.start(NodeId::new()).await.unwrap();
    let node = NodeId::new();
    db.start(node).await.unwrap();
    sqlx::query("ALTER TABLE admin_audit_log ADD CONSTRAINT no_rows CHECK (false) NOT VALID")
        .execute(&db.pool)
        .await
        .unwrap();
    assert!(db.admission().approve(&node, OPERATOR).await.is_err());
    assert!(db.admission().reject(&node, OPERATOR).await.is_err());
    assert_eq!(db.standing(node).await, RegistryStatus::Pending);
    db.drop().await;
}

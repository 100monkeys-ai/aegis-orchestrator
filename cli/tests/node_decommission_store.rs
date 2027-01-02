// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What decommissioning a node does (AEGIS ADR-061, Update of 2026-12-23,
//! DEC-61; zaru ITEM-1839), against a real PostgreSQL holding the migrated
//! schema:
//!
//! - the node gets no work from that moment, and neither a heartbeat nor a
//!   renewed lease nor registering again brings it back;
//! - recommissioning returns it to `Pending` with what the registry knew, and
//!   it is given work once an operator approves it again;
//! - each act is one row of `admin_audit_log`, naming the operator.
//!
//! CI sets `AEGIS_TEST_POSTGRES_URL`; elsewhere the tests say they were
//! skipped and pass.

use std::collections::HashMap;
use std::sync::Arc;

use aegis_orchestrator_core::application::cluster::{RegisterNodeRequest, RegisterNodeUseCase};
use aegis_orchestrator_core::domain::cluster::{
    NodeCapabilityAdvertisement, NodeClusterRepository, NodeId, NodePeer, NodePeerStatus,
    NodeRegistryRepository, NodeRole, RegisteredNode, RegistryStatus, ResourceSnapshot,
};
use aegis_orchestrator_core::domain::cluster_membership::NodeAdmissionRepository;
use aegis_orchestrator_core::infrastructure::cluster::{
    PgNodeAdmissionRepository, PgNodeClusterRepository, PgNodeRegistryRepository,
};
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
        let name = format!("aegis_node_decommission_{}", Uuid::new_v4().simple());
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

/// Whether the router may pick `node_id`.
async fn is_routable(peers: &PgNodeClusterRepository, node_id: &NodeId) -> bool {
    peers
        .list_peers_by_status(NodePeerStatus::Active)
        .await
        .expect("the active peers are listed")
        .iter()
        .any(|peer| peer.node_id == *node_id)
}

#[tokio::test]
async fn a_decommissioned_node_gets_no_work_until_it_is_recommissioned_and_registers() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let peers = Arc::new(PgNodeClusterRepository::new(db.pool.clone()));
    let registry = Arc::new(PgNodeRegistryRepository::new(db.pool.clone()));
    let node_id = NodeId(Uuid::new_v4());
    let peer = NodePeer {
        node_id,
        role: NodeRole::Worker,
        public_key: vec![1; 32],
        capabilities: NodeCapabilityAdvertisement::default(),
        grpc_address: "10.0.0.7:50056".to_string(),
        status: NodePeerStatus::Active,
        last_heartbeat_at: Utc::now(),
        registered_at: Utc::now(),
    };
    peers.upsert_peer(&peer).await.expect("the peer is stored");
    registry
        .upsert_registered_node(&RegisteredNode::from_peer(
            &peer,
            "worker-7".to_string(),
            "0.31.0".to_string(),
            HashMap::from([("rack".to_string(), "r2".to_string())]),
            Some("cfg-9".to_string()),
        ))
        .await
        .expect("the node is recorded");
    assert!(!is_routable(&peers, &node_id).await, "nobody approved it");
    PgNodeAdmissionRepository::new(db.pool.clone())
        .approve(&node_id, "op-ada")
        .await
        .expect("the node is approved");
    assert!(is_routable(&peers, &node_id).await);

    let out = registry
        .set_decommissioned(&node_id, true, "op-ada")
        .await
        .expect("the node is decommissioned")
        .expect("the node is registered");
    assert_eq!(out.registry_status, RegistryStatus::Decommissioned);
    assert!(out.decommissioned_at.is_some());
    assert!(!is_routable(&peers, &node_id).await, "decommissioned");

    let snapshot = ResourceSnapshot {
        cpu_utilization: 0.0,
        gpu_utilization: 0.0,
        active_executions: 0,
    };
    peers.record_heartbeat(&node_id, snapshot).await.unwrap();
    sqlx::query("UPDATE cluster_nodes SET status = 'active' WHERE node_id = $1")
        .bind(node_id.0)
        .execute(&db.pool)
        .await
        .expect("a lease renewal marks the node active");
    assert!(
        !is_routable(&peers, &node_id).await,
        "a heartbeat and a renewed lease brought it back"
    );
    let register = RegisterNodeUseCase::new(peers.clone(), registry.clone(), NodeId::new());
    let request = || RegisterNodeRequest {
        node_id,
        capabilities: NodeCapabilityAdvertisement::default(),
        grpc_address: "10.0.0.7:50056".to_string(),
    };
    let refused = register
        .execute(request())
        .await
        .err()
        .expect("a decommissioned node registered")
        .to_string();
    assert!(refused.contains("decommissioned"), "{refused}");

    // A second decommission changes nothing and is not audited again.
    registry
        .set_decommissioned(&node_id, true, "op-bob")
        .await
        .expect("nothing to do");
    let back = registry
        .set_decommissioned(&node_id, false, "op-ada")
        .await
        .expect("the node is recommissioned")
        .expect("the node is registered");
    assert_eq!(back.registry_status, RegistryStatus::Pending);
    assert_eq!(back.decommissioned_at, None);
    assert_eq!(back.hostname, "worker-7");
    assert_eq!(back.metadata["rack"], "r2");
    assert_eq!(back.config_version.as_deref(), Some("cfg-9"));
    assert!(
        !is_routable(&peers, &node_id).await,
        "recommissioned, and not approved yet"
    );

    let acts: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT actor_id, action, target_resource FROM admin_audit_log ORDER BY created_at",
    )
    .fetch_all(&db.pool)
    .await
    .expect("the audit log is read");
    let target = format!("node/{}", node_id.0);
    let act = |action: &str| ("op-ada".to_string(), action.to_string(), target.clone());
    assert_eq!(
        acts,
        vec![
            act("cluster.node.approve"),
            act("cluster.node.decommission"),
            act("cluster.node.recommission")
        ]
    );
    assert!(registry
        .set_decommissioned(&NodeId(Uuid::new_v4()), true, "op-ada")
        .await
        .expect("an unknown node is no error")
        .is_none());
    db.remove().await;
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The node registry and `RegisterNode` (ADR-061, DEC-61 clauses 1 and 4;
//! zaru ITEM-1469), against a real PostgreSQL holding the migrated schema:
//!
//! - assigning a node its config layer works, and keeps a layer it has;
//! - assigning it a runtime registry leaves its runtime-registry layer alone;
//! - an attested node registers, and registering again keeps the runtime
//!   registry it was given;
//! - a node the registry cannot record is refused and is not left `Active`;
//! - a node whose assignments cannot be written joins the cluster anyway.
//!
//! CI sets `AEGIS_TEST_POSTGRES_URL`; elsewhere the tests say they were
//! skipped and pass.

use std::sync::Arc;

use aegis_orchestrator_core::application::cluster::{RegisterNodeRequest, RegisterNodeUseCase};
use aegis_orchestrator_core::domain::cluster::{
    ConfigLayerRepository, ConfigScope, ConfigType, NodeCapabilityAdvertisement,
    NodeClusterRepository, NodeConfigAssignment, NodeId, NodePeer, NodePeerStatus,
    NodeRegistryRepository, NodeRole, RuntimeRegistryAssignment,
};
use aegis_orchestrator_core::infrastructure::cluster::{
    PgConfigLayerRepository, PgNodeClusterRepository, PgNodeRegistryRepository,
};
use chrono::Utc;
use serde_json::json;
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
        let name = format!("aegis_node_registry_{}", Uuid::new_v4().simple());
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

fn capabilities() -> NodeCapabilityAdvertisement {
    NodeCapabilityAdvertisement {
        gpu_count: 0,
        vram_gb: 0,
        cpu_cores: 4,
        available_memory_gb: 16,
        supported_runtimes: vec!["docker".to_string()],
        tags: vec![],
    }
}

/// An approved node as `ChallengeNode` leaves it: attested, its key pinned,
/// `Active`.
async fn attested(pool: &PgPool) -> NodeId {
    let node_id = NodeId(Uuid::new_v4());
    sqlx::query(
        "INSERT INTO registered_nodes (node_id, role, registry_status) \
         VALUES ($1, 'worker', 'active')",
    )
    .bind(node_id.0)
    .execute(pool)
    .await
    .expect("the approved node is recorded");
    PgNodeClusterRepository::new(pool.clone())
        .upsert_peer(&NodePeer {
            node_id,
            role: NodeRole::Worker,
            public_key: vec![7; 32],
            capabilities: capabilities(),
            grpc_address: "10.0.0.7:50056".to_string(),
            status: NodePeerStatus::Active,
            last_heartbeat_at: Utc::now(),
            registered_at: Utc::now(),
        })
        .await
        .expect("the attested peer is stored");
    node_id
}

fn use_case(pool: &PgPool) -> RegisterNodeUseCase {
    RegisterNodeUseCase::new(
        Arc::new(PgNodeClusterRepository::new(pool.clone())),
        Arc::new(PgNodeRegistryRepository::new(pool.clone())),
        NodeId(Uuid::new_v4()),
    )
}

fn request(node_id: NodeId) -> RegisterNodeRequest {
    RegisterNodeRequest {
        node_id,
        capabilities: capabilities(),
        grpc_address: "10.0.0.7:50056".to_string(),
    }
}

async fn peer(pool: &PgPool, node_id: &NodeId) -> NodePeer {
    PgNodeClusterRepository::new(pool.clone())
        .find_peer(node_id)
        .await
        .expect("read the peer")
        .expect("the peer row is kept, with its pinned key")
}

async fn runtime_registries(pool: &PgPool, node_id: &NodeId) -> Vec<String> {
    PgNodeRegistryRepository::new(pool.clone())
        .get_runtime_registry_assignments(node_id)
        .await
        .expect("read the runtime registry assignments")
        .into_iter()
        .map(|a| a.registry_name)
        .collect()
}

#[tokio::test]
async fn assigning_a_config_layer_creates_it_and_keeps_one_that_is_there() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let registry = PgNodeRegistryRepository::new(db.pool.clone());
    let layers = PgConfigLayerRepository::new(Arc::new(db.pool.clone()));
    let node_id = attested(&db.pool).await;
    let assignment = NodeConfigAssignment {
        node_id,
        config_type: ConfigType::AegisConfig,
        scope: ConfigScope::Node,
        assigned_at: Utc::now(),
    };

    registry
        .assign_config(&assignment)
        .await
        .expect("the node is assigned its config layer");
    let assigned = registry
        .get_config_assignments(&node_id)
        .await
        .expect("read the config assignments");
    assert_eq!(assigned.len(), 1);
    assert_eq!(assigned[0].config_type, ConfigType::AegisConfig);

    let written = json!({ "spec": { "region": "eu" } });
    layers
        .upsert_layer(
            &ConfigScope::Node,
            &node_id.to_string(),
            &ConfigType::AegisConfig,
            written.clone(),
        )
        .await
        .expect("an operator writes the node's layer");
    registry
        .assign_config(&assignment)
        .await
        .expect("assigning again is accepted");
    let kept = layers
        .get_layer(
            &ConfigScope::Node,
            &node_id.to_string(),
            &ConfigType::AegisConfig,
        )
        .await
        .expect("read the layer")
        .expect("the layer is there");
    assert_eq!(kept.payload, written);
    db.remove().await;
}

#[tokio::test]
async fn assigning_a_runtime_registry_leaves_the_nodes_layer_alone() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let registry = PgNodeRegistryRepository::new(db.pool.clone());
    let layers = PgConfigLayerRepository::new(Arc::new(db.pool.clone()));
    let node_id = attested(&db.pool).await;
    use_case(&db.pool)
        .execute(request(node_id))
        .await
        .expect("the node registers");
    let written = json!({ "runtimes": { "python": { "3.12": "python:3.12-slim" } } });
    let before = layers
        .upsert_layer(
            &ConfigScope::Node,
            &node_id.to_string(),
            &ConfigType::RuntimeRegistry,
            written.clone(),
        )
        .await
        .expect("an operator writes the node's runtime-registry layer");

    registry
        .assign_runtime_registry(&RuntimeRegistryAssignment {
            node_id,
            registry_name: "gpu".to_string(),
            assigned_at: Utc::now(),
        })
        .await
        .expect("the node is assigned a runtime registry");

    assert_eq!(runtime_registries(&db.pool, &node_id).await, ["gpu"]);
    let after = layers
        .get_layer(
            &ConfigScope::Node,
            &node_id.to_string(),
            &ConfigType::RuntimeRegistry,
        )
        .await
        .expect("read the layer")
        .expect("the layer is there");
    assert_eq!(after.payload, written);
    assert_eq!(after.version, before.version);
    db.remove().await;
}

#[tokio::test]
async fn an_attested_node_registers_and_registering_again_keeps_its_runtime_registry() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let registry = PgNodeRegistryRepository::new(db.pool.clone());
    let node_id = attested(&db.pool).await;
    let register = use_case(&db.pool);

    let answer = register
        .execute(request(node_id))
        .await
        .expect("the node registers");
    assert!(answer.accepted);
    assert_eq!(
        peer(&db.pool, &node_id).await.status,
        NodePeerStatus::Active
    );
    let recorded = registry
        .find_registered_node(&node_id)
        .await
        .expect("read the registry")
        .expect("the node is recorded");
    let hardware = recorded.hardware.expect("the hardware it advertised");
    assert_eq!((hardware.cpu_cores, hardware.memory_gb), (4, 16));
    assert_eq!(
        recorded.region, None,
        "a node that names no region has none"
    );
    assert_eq!(runtime_registries(&db.pool, &node_id).await, ["default"]);

    registry
        .assign_runtime_registry(&RuntimeRegistryAssignment {
            node_id,
            registry_name: "gpu".to_string(),
            assigned_at: Utc::now(),
        })
        .await
        .expect("an operator assigns another runtime registry");
    register
        .execute(request(node_id))
        .await
        .expect("the node registers again");
    assert_eq!(runtime_registries(&db.pool, &node_id).await, ["gpu"]);
    db.remove().await;
}

#[tokio::test]
async fn a_node_the_registry_cannot_record_is_refused_and_not_left_active() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let node_id = attested(&db.pool).await;
    sqlx::query("ALTER TABLE registered_nodes RENAME TO registered_nodes_gone")
        .execute(&db.pool)
        .await
        .expect("take the registry away");

    assert!(use_case(&db.pool).execute(request(node_id)).await.is_err());

    let peer = peer(&db.pool, &node_id).await;
    assert_eq!(
        peer.status,
        NodePeerStatus::Unhealthy,
        "a node that is not registered would be routed work"
    );
    assert_eq!(peer.public_key, vec![7; 32]);
    db.remove().await;
}

#[tokio::test]
async fn a_node_whose_assignments_cannot_be_written_joins_the_cluster_anyway() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let node_id = attested(&db.pool).await;
    sqlx::query("ALTER TABLE config_layers RENAME TO config_layers_gone")
        .execute(&db.pool)
        .await
        .expect("take the config layers away");

    let answer = use_case(&db.pool)
        .execute(request(node_id))
        .await
        .expect("the node joins independently of its config assignment");
    assert!(answer.accepted);
    assert_eq!(
        peer(&db.pool, &node_id).await.status,
        NodePeerStatus::Active
    );
    db.remove().await;
}

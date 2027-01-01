// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What the node registry keeps when a node registers again (ADR-061, DEC-61
//! clause 1; zaru ITEM-1839), against a real PostgreSQL holding the migrated
//! schema. A worker registers each time it starts, so a restart must not lose
//! its hostname, version, metadata, config version, status or decommission;
//! what it does report replaces what was there.
//!
//! CI sets `AEGIS_TEST_POSTGRES_URL`; elsewhere the tests say they were
//! skipped and pass.

use std::collections::HashMap;

use aegis_orchestrator_core::domain::cluster::{
    NodeHardware, NodeId, NodeRegistryRepository, NodeRole, RegisteredNode, RegistryStatus,
};
use aegis_orchestrator_core::infrastructure::cluster::PgNodeRegistryRepository;
use chrono::{Duration, Utc};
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
        let name = format!("aegis_node_restart_{}", Uuid::new_v4().simple());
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

/// A node as `RegisterNode` writes it: it reports its role and nothing else.
fn registering(node_id: NodeId) -> RegisteredNode {
    RegisteredNode {
        node_id,
        hostname: String::new(),
        role: NodeRole::Worker,
        registry_status: RegistryStatus::Pending,
        software_version: String::new(),
        metadata: HashMap::new(),
        config_version: None,
        registered_at: Utc::now(),
        decommissioned_at: None,
        region: None,
        hardware: None,
        tags: vec![],
    }
}

const FOUR_CORES: NodeHardware = NodeHardware {
    cpu_cores: 4,
    memory_gb: 16,
    gpu_count: 0,
    vram_gb: 0,
};

/// The same node as the registry knows it after a day.
fn known(node_id: NodeId, registry_status: RegistryStatus) -> RegisteredNode {
    RegisteredNode {
        hostname: "worker-7".to_string(),
        registry_status,
        software_version: "0.31.0".to_string(),
        metadata: HashMap::from([("region".to_string(), "eu".to_string())]),
        config_version: Some("c0ffee".to_string()),
        registered_at: Utc::now() - Duration::days(1),
        region: Some("eu-west".to_string()),
        hardware: Some(FOUR_CORES),
        tags: vec!["ssd".to_string()],
        ..registering(node_id)
    }
}

async fn read(repo: &PgNodeRegistryRepository, node_id: &NodeId) -> RegisteredNode {
    repo.find_registered_node(node_id)
        .await
        .expect("read the registry")
        .expect("the node is in the registry")
}

#[tokio::test]
async fn a_node_that_registers_again_keeps_what_the_registry_knew() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = PgNodeRegistryRepository::new(db.pool.clone());
    let node_id = NodeId(Uuid::new_v4());
    repo.upsert_registered_node(&known(node_id, RegistryStatus::Active))
        .await
        .expect("the node is recorded");
    let before = read(&repo, &node_id).await;

    repo.upsert_registered_node(&registering(node_id))
        .await
        .expect("the node registers again");

    let after = read(&repo, &node_id).await;
    assert_eq!(after.hostname, "worker-7");
    assert_eq!(after.software_version, "0.31.0");
    assert_eq!(after.metadata.get("region").map(String::as_str), Some("eu"));
    assert_eq!(after.config_version.as_deref(), Some("c0ffee"));
    assert_eq!(after.region.as_deref(), Some("eu-west"));
    assert_eq!(after.hardware, Some(FOUR_CORES));
    assert_eq!(after.tags, ["ssd"]);
    assert_eq!(after.registry_status, RegistryStatus::Active);
    assert_eq!(after.registered_at, before.registered_at);
    db.remove().await;
}

#[tokio::test]
async fn a_restart_does_not_undo_a_decommission() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = PgNodeRegistryRepository::new(db.pool.clone());
    let node_id = NodeId(Uuid::new_v4());
    let mut node = known(node_id, RegistryStatus::Active);
    node.decommission().expect("decommission an active node");
    repo.upsert_registered_node(&node)
        .await
        .expect("the decommissioned node is recorded");

    repo.upsert_registered_node(&registering(node_id))
        .await
        .expect("its registration is written");

    let after = read(&repo, &node_id).await;
    assert_eq!(after.registry_status, RegistryStatus::Decommissioned);
    assert!(after.decommissioned_at.is_some());
    db.remove().await;
}

#[tokio::test]
async fn what_a_registration_reports_replaces_what_was_there() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = PgNodeRegistryRepository::new(db.pool.clone());
    let node_id = NodeId(Uuid::new_v4());
    repo.upsert_registered_node(&known(node_id, RegistryStatus::Active))
        .await
        .expect("the node is recorded");

    let mut upgraded = registering(node_id);
    upgraded.role = NodeRole::Hybrid;
    upgraded.software_version = "0.32.0".to_string();
    upgraded.metadata = HashMap::from([("gpu".to_string(), "a100".to_string())]);
    let hardware = NodeHardware {
        gpu_count: 2,
        vram_gb: 80,
        ..FOUR_CORES
    };
    upgraded.region = Some("us-east".to_string());
    upgraded.hardware = Some(hardware.clone());
    upgraded.tags = vec!["gpu".to_string()];
    repo.upsert_registered_node(&upgraded)
        .await
        .expect("the upgraded node registers");

    let after = read(&repo, &node_id).await;
    assert_eq!(after.role, NodeRole::Hybrid);
    assert_eq!(after.software_version, "0.32.0");
    assert_eq!(after.hostname, "worker-7");
    assert_eq!(after.metadata.len(), 2);
    assert_eq!(after.region.as_deref(), Some("us-east"));
    assert_eq!(after.hardware, Some(hardware));
    assert_eq!(after.tags, ["gpu"]);
    db.remove().await;
}

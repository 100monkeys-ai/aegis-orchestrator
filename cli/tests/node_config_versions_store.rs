// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The versions of a node's configuration (ADR-061, DEC-61 clauses 2 and 3),
//! against a real PostgreSQL holding the migrated schema:
//!
//! - a node goes from assigned to acknowledged, and to stale once a layer that
//!   applies to it changes, whichever layer and whichever kind;
//! - its number only grows, and only when its content changes;
//! - a node that is behind is sent the current snapshot;
//! - only the newest version and the one the node runs are kept;
//! - two readers at once make one version.
//!
//! CI sets `AEGIS_TEST_POSTGRES_URL`; elsewhere the tests say they were
//! skipped and pass.

use std::sync::Arc;

use aegis_orchestrator_core::application::cluster::{SyncConfigResult, SyncConfigUseCase};
use aegis_orchestrator_core::domain::cluster::{
    ConfigLayerRepository, ConfigScope, ConfigType, NodeId, NodeRegistryRepository, NodeRole,
    RegisteredNode, RegistryStatus,
};
use aegis_orchestrator_core::domain::node_config_versions::{
    AssignmentState, ConfigVersion, NodeConfigStanding, NodeConfigVersions,
};
use aegis_orchestrator_core::infrastructure::cluster::{
    PgConfigLayerRepository, PgNodeConfigVersions, PgNodeRegistryRepository,
};
use chrono::Utc;
use serde_json::{json, Value};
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
        let name = format!("aegis_node_config_{}", Uuid::new_v4().simple());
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

async fn registered(pool: &PgPool) -> NodeId {
    let node_id = NodeId(Uuid::new_v4());
    PgNodeRegistryRepository::new(pool.clone())
        .upsert_registered_node(&RegisteredNode {
            node_id,
            hostname: "member-1".to_string(),
            role: NodeRole::Hybrid,
            registry_status: RegistryStatus::Active,
            software_version: "1.0.0".to_string(),
            metadata: Default::default(),
            config_version: None,
            registered_at: Utc::now(),
            decommissioned_at: None,
            region: None,
            hardware: None,
            tags: vec![],
        })
        .await
        .expect("the node is recorded");
    node_id
}

async fn store(pool: &PgPool, scope: ConfigScope, key: &str, kind: ConfigType, payload: Value) {
    PgConfigLayerRepository::new(Arc::new(pool.clone()))
        .upsert_layer(&scope, key, &kind, payload)
        .await
        .expect("the layer is stored");
}

async fn standing(versions: &PgNodeConfigVersions, node_id: &NodeId) -> NodeConfigStanding {
    versions
        .standing(node_id)
        .await
        .expect("read the node's versions")
        .expect("the registry holds the node")
}

async fn numbers(pool: &PgPool, node_id: &NodeId) -> Vec<i64> {
    sqlx::query_scalar(
        "SELECT version FROM node_config_versions WHERE node_id = $1 ORDER BY version",
    )
    .bind(node_id.0)
    .fetch_all(pool)
    .await
    .expect("read the kept versions")
}

fn version(number: i64) -> ConfigVersion {
    ConfigVersion::new(number).unwrap()
}

#[tokio::test]
async fn a_node_goes_from_assigned_to_acknowledged_to_stale() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let versions = PgNodeConfigVersions::new(db.pool.clone());
    let node_id = registered(&db.pool).await;
    let key = node_id.to_string();
    store(
        &db.pool,
        ConfigScope::Global,
        "",
        ConfigType::AegisConfig,
        json!({ "a": { "x": 1, "y": 1 } }),
    )
    .await;
    store(
        &db.pool,
        ConfigScope::Node,
        &key,
        ConfigType::AegisConfig,
        json!({ "a": { "y": 2 } }),
    )
    .await;

    let first = standing(&versions, &node_id).await;
    assert_eq!(first.assigned.version, version(1));
    assert_eq!(
        first.assigned.aegis_config,
        json!({ "a": { "x": 1, "y": 2 } })
    );
    assert_eq!(first.assigned.runtime_registry, json!({}));
    assert_eq!(first.state(), AssignmentState::Assigned);
    assert_eq!(
        standing(&versions, &node_id).await.assigned.version,
        version(1),
        "reading again makes no version"
    );

    assert!(versions.acknowledge(&node_id, version(1)).await.unwrap());
    let confirmed = standing(&versions, &node_id).await;
    assert_eq!(confirmed.state(), AssignmentState::Acknowledged);
    let recorded = PgNodeRegistryRepository::new(db.pool.clone())
        .find_registered_node(&node_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recorded.config_version.as_deref(), Some("1"));

    // Each change is one more version: of the other kind, and of the layer
    // every node shares.
    store(
        &db.pool,
        ConfigScope::Node,
        &key,
        ConfigType::RuntimeRegistry,
        json!({ "runtime": {} }),
    )
    .await;
    let behind = standing(&versions, &node_id).await;
    assert_eq!(behind.assigned.version, version(2));
    assert_eq!(behind.acknowledged, Some(version(1)));
    assert_eq!(behind.state(), AssignmentState::Stale);
    store(
        &db.pool,
        ConfigScope::Global,
        "",
        ConfigType::AegisConfig,
        json!({ "a": { "x": 9 } }),
    )
    .await;
    assert_eq!(
        standing(&versions, &node_id).await.assigned.version,
        version(3)
    );
    assert_eq!(
        numbers(&db.pool, &node_id).await,
        [1, 3],
        "the version the node runs and the newest"
    );

    assert!(versions.acknowledge(&node_id, version(3)).await.unwrap());
    assert_eq!(numbers(&db.pool, &node_id).await, [3]);
    db.remove().await;
}

#[tokio::test]
async fn a_layer_of_another_node_or_a_tenant_changes_nothing() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let versions = PgNodeConfigVersions::new(db.pool.clone());
    let node_id = registered(&db.pool).await;
    let other = registered(&db.pool).await.to_string();
    let before = standing(&versions, &node_id).await;
    for (scope, key) in [
        (ConfigScope::Node, other.as_str()),
        (ConfigScope::Tenant, "acme"),
    ] {
        let layer = json!({ "a": 1 });
        store(&db.pool, scope, key, ConfigType::AegisConfig, layer).await;
    }
    let after = standing(&versions, &node_id).await;
    assert_eq!(after.assigned.version, before.assigned.version);
    assert!(versions
        .standing(&NodeId(Uuid::new_v4()))
        .await
        .unwrap()
        .is_none());
    db.remove().await;
}

#[tokio::test]
async fn a_node_that_is_behind_is_sent_the_current_snapshot() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let versions = Arc::new(PgNodeConfigVersions::new(db.pool.clone()));
    let sync = SyncConfigUseCase::new(versions.clone());
    let node_id = registered(&db.pool).await;
    let first = sync.execute(&node_id, "").await.unwrap();
    assert!(matches!(first, SyncConfigResult::Updated { .. }));
    assert_eq!(
        standing(&versions, &node_id).await.state(),
        AssignmentState::Distributed
    );
    assert!(matches!(
        sync.execute(&node_id, "1").await.unwrap(),
        SyncConfigResult::UpToDate
    ));

    let layer = json!({ "deploy_builtins": true });
    store(
        &db.pool,
        ConfigScope::Global,
        "",
        ConfigType::AegisConfig,
        layer.clone(),
    )
    .await;
    assert_eq!(
        standing(&versions, &node_id).await.state(),
        AssignmentState::Stale
    );
    let SyncConfigResult::Updated {
        latest_version,
        config_delta,
    } = sync.execute(&node_id, "1").await.unwrap()
    else {
        panic!("the node is behind");
    };
    assert_eq!(latest_version, "2");
    assert_eq!(
        serde_json::from_str::<Value>(&config_delta).unwrap(),
        json!({ "aegis-config": layer, "runtime-registry": {} })
    );
    let sent = standing(&versions, &node_id).await;
    assert_eq!(sent.state(), AssignmentState::Distributed);
    assert_eq!(sent.acknowledged, Some(version(1)), "sent is not confirmed");
    assert!(
        !versions.acknowledge(&node_id, version(7)).await.unwrap(),
        "a version the node was never given"
    );
    db.remove().await;
}

#[tokio::test]
async fn two_readers_at_once_make_one_version() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let versions = PgNodeConfigVersions::new(db.pool.clone());
    let node_id = registered(&db.pool).await;
    let (one, two) = tokio::join!(standing(&versions, &node_id), standing(&versions, &node_id));
    assert_eq!(one.assigned.version, version(1));
    assert_eq!(two.assigned.version, version(1));
    assert_eq!(numbers(&db.pool, &node_id).await, [1]);
    db.remove().await;
}

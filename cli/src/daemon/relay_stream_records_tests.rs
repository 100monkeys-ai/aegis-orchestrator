// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! An edge counts as connected only while a running relay holds its stream:
//! a relay that was killed and starts again forgets the streams its earlier
//! process held, and no other relay's; a member that is gone holds none.
//!
//! CI sets `AEGIS_TEST_POSTGRES_URL`; elsewhere the tests say they were
//! skipped and pass.

use std::collections::HashSet;

use aegis_orchestrator_core::domain::node_config::NodeConfigManifest;
use aegis_orchestrator_core::domain::shared_kernel::NodeId;
use aegis_orchestrator_core::infrastructure::edge::{EdgeStreamOwners, PgEdgeStreamOwners};
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use uuid::Uuid;

use super::forget_own_streams;
use crate::daemon::migrations::MIGRATOR;

struct TestDb {
    server: PgPool,
    name: String,
    pool: PgPool,
}

impl TestDb {
    async fn create() -> Option<Self> {
        let url = match std::env::var("AEGIS_TEST_POSTGRES_URL") {
            Ok(url) if !url.is_empty() => url,
            _ if std::env::var_os("CI").is_some() => {
                panic!(
                    "AEGIS_TEST_POSTGRES_URL is not set; in CI these tests must reach PostgreSQL"
                )
            }
            _ => {
                eprintln!("skipped: AEGIS_TEST_POSTGRES_URL is not set");
                return None;
            }
        };
        let server = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("connect to the test PostgreSQL");
        let name = format!("aegis_relay_streams_{}", Uuid::new_v4().simple());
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

fn n(i: u128) -> NodeId {
    NodeId(Uuid::from_u128(i))
}

/// A cluster member whose lease runs for `lease_secs` more.
async fn member(pool: &PgPool, node: NodeId, lease_secs: f64) {
    sqlx::query(
        "INSERT INTO cluster_nodes (node_id, role, public_key, grpc_address, status, lease_expires_at) \
         VALUES ($1, 'controller', '\\x00', 'x:1', 'active', now() + make_interval(secs => $2))",
    )
    .bind(node.0)
    .bind(lease_secs)
    .execute(pool)
    .await
    .expect("insert a member");
}

/// The settings of the relay that records its streams as `member`'s.
fn relay_of(member: NodeId) -> NodeConfigManifest {
    serde_yaml::from_str(&format!(
        r#"
apiVersion: 100monkeys.ai/v1
kind: NodeConfig
metadata:
  name: "relay"
  version: "1.0.0"
spec:
  node:
    id: "relay"
    type: "orchestrator"
  cluster:
    role: "relay-coordinator"
    membership:
      member_node_id: "{member}"
"#
    ))
    .expect("the relay's settings parse")
}

async fn connected(owners: &PgEdgeStreamOwners) -> HashSet<NodeId> {
    let edges = owners.connected_edges().await.expect("the connected edges");
    edges.into_iter().collect()
}

#[tokio::test]
async fn a_relay_that_starts_again_forgets_its_own_streams_and_no_other_relays() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let owners = PgEdgeStreamOwners::new(db.pool.clone());
    for m in [1, 2, 3] {
        member(&db.pool, n(m), 60.0).await;
    }
    // Relays 1 and 2 are killed: nothing releases their streams. Edge 14 had
    // already moved from relay 1 to relay 3.
    for (edge, relay) in [(11, 1), (12, 2), (13, 3), (14, 1), (14, 3)] {
        owners
            .record(n(edge), n(relay), Uuid::new_v4())
            .await
            .expect("record a stream");
    }

    // One of them starts again.
    forget_own_streams(&relay_of(n(1)), &db.pool)
        .await
        .expect("relay 1 starts");
    assert_eq!(
        connected(&owners).await,
        HashSet::from([n(12), n(13), n(14)]),
        "relay 1 forgets its own streams alone"
    );

    // Both start at once, and edge 11 comes back through relay 3 meanwhile.
    owners
        .record(n(11), n(3), Uuid::new_v4())
        .await
        .expect("edge 11 is back");
    let (one, two) = (relay_of(n(1)), relay_of(n(2)));
    let (a, b) = tokio::join!(
        forget_own_streams(&one, &db.pool),
        forget_own_streams(&two, &db.pool)
    );
    a.expect("relay 1 starts");
    b.expect("relay 2 starts");
    assert_eq!(
        connected(&owners).await,
        HashSet::from([n(11), n(13), n(14)]),
        "a relay never forgets another's stream"
    );
    db.remove().await;
}

/// A relay whose settings name no member records no streams, and forgets
/// none.
#[tokio::test]
async fn a_relay_of_no_member_forgets_nothing() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let owners = PgEdgeStreamOwners::new(db.pool.clone());
    member(&db.pool, n(1), 60.0).await;
    owners
        .record(n(11), n(1), Uuid::new_v4())
        .await
        .expect("record a stream");
    forget_own_streams(&NodeConfigManifest::default(), &db.pool)
        .await
        .expect("a relay of no member starts");
    assert_eq!(connected(&owners).await, HashSet::from([n(11)]));
    db.remove().await;
}

/// A host that is gone never starts its relay again: its member's lease runs
/// out, and its streams with it.
#[tokio::test]
async fn an_edge_held_by_a_member_that_is_gone_is_not_connected() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let owners = PgEdgeStreamOwners::new(db.pool.clone());
    member(&db.pool, n(1), 60.0).await;
    member(&db.pool, n(2), -60.0).await;
    for (edge, relay) in [(11, 1), (12, 2)] {
        owners
            .record(n(edge), n(relay), Uuid::new_v4())
            .await
            .expect("record a stream");
    }
    assert_eq!(connected(&owners).await, HashSet::from([n(11)]));
    db.remove().await;
}

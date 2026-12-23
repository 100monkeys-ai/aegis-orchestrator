// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The enrolment-token issuing path (aegis-architecture ITEM-76, DEC-59
//! clause 8), against a real PostgreSQL:
//!
//! - an issued token is `<token_id>.<secret>`, bound to its node, and only the
//!   SHA-256 of its secret is stored, with its expiry;
//! - it redeems once for its node, and a second redemption is refused;
//! - presented for another node it is refused and stays redeemable by its own;
//! - a lifetime that is not positive issues nothing.
//!
//! CI sets `AEGIS_TEST_POSTGRES_URL`; elsewhere the tests say they were
//! skipped and pass.

use aegis_orchestrator_core::domain::cluster::{
    ClusterEnrolmentTokenError, ClusterEnrolmentTokenRepository, NodeId,
};
use aegis_orchestrator_core::infrastructure::cluster::PgClusterEnrolmentTokenRepository;
use chrono::{DateTime, Duration, Utc};
use sha2::{Digest, Sha256};
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use sqlx::Row;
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
        let name = format!("aegis_enrolment_token_issue_{}", Uuid::new_v4().simple());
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

#[tokio::test]
async fn an_issued_token_is_bound_to_its_node_stored_as_a_hash_and_redeems_once() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = PgClusterEnrolmentTokenRepository::new(db.pool.clone());
    let node = NodeId(Uuid::new_v4());

    let before = Utc::now();
    let issued = repo
        .issue(&node, Duration::hours(24))
        .await
        .expect("a token is issued for the node");
    let (id_part, secret) = issued
        .token
        .split_once('.')
        .expect("the token is <token_id>.<secret>");
    assert_eq!(id_part, issued.token_id.to_string());
    assert!(
        secret.len() >= 32,
        "the secret is too short to be one: {}",
        secret.len()
    );
    assert_eq!(issued.node_id, node);

    let row = sqlx::query(
        "SELECT node_id, secret_hash, exp, redeemed_at FROM cluster_enrolment_tokens WHERE token_id = $1",
    )
    .bind(issued.token_id)
    .fetch_one(&db.pool)
    .await
    .expect("one row is stored for the token");
    let bound: Uuid = row.get("node_id");
    let stored_hash: Vec<u8> = row.get("secret_hash");
    let exp: DateTime<Utc> = row.get("exp");
    let redeemed_at: Option<DateTime<Utc>> = row.get("redeemed_at");
    assert_eq!(bound, node.0);
    assert_eq!(stored_hash, Sha256::digest(secret.as_bytes()).to_vec());
    assert_ne!(
        stored_hash,
        secret.as_bytes().to_vec(),
        "the bare secret is stored"
    );
    assert!(exp > before + Duration::hours(23) && exp <= Utc::now() + Duration::hours(24));
    assert!(redeemed_at.is_none());

    assert_eq!(
        repo.redeem(&issued.token, &node)
            .await
            .expect("it redeems for its node"),
        node
    );
    assert!(
        matches!(
            repo.redeem(&issued.token, &node).await,
            Err(ClusterEnrolmentTokenError::NotFound)
        ),
        "a second redemption is refused"
    );
    db.remove().await;
}

#[tokio::test]
async fn a_token_presented_for_another_node_is_refused_and_stays_its_nodes() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = PgClusterEnrolmentTokenRepository::new(db.pool.clone());
    let node = NodeId(Uuid::new_v4());
    let other = NodeId(Uuid::new_v4());
    let issued = repo
        .issue(&node, Duration::hours(1))
        .await
        .expect("a token is issued for the node");

    assert!(matches!(
        repo.redeem(&issued.token, &other).await,
        Err(ClusterEnrolmentTokenError::NodeIdMismatch { .. })
    ));
    assert_eq!(
        repo.redeem(&issued.token, &node)
            .await
            .expect("still redeemable by its own node"),
        node
    );
    db.remove().await;
}

#[tokio::test]
async fn a_lifetime_that_is_not_positive_issues_nothing() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = PgClusterEnrolmentTokenRepository::new(db.pool.clone());
    let node = NodeId(Uuid::new_v4());
    assert!(repo.issue(&node, Duration::zero()).await.is_err());
    let count: i64 = sqlx::query("SELECT COUNT(*) AS n FROM cluster_enrolment_tokens")
        .fetch_one(&db.pool)
        .await
        .expect("count")
        .get("n");
    assert_eq!(count, 0, "a refused issue wrote a row");
    db.remove().await;
}

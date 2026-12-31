// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A start brings the database up to date by each migration's version and
//! content, not by how many are recorded (zaru ITEM-1865). The tests need a
//! PostgreSQL (`AEGIS_TEST_POSTGRES_URL`); without one they do nothing and
//! say so, and in CI they fail instead.

use aegis_orchestrator_core::domain::node_config::NodeConfigManifest;
use sqlx::postgres::{PgPool, PgPoolOptions};

/// A migration no release ships: one of a later release, to this one.
const OF_A_LATER_RELEASE: i64 = 9_000_000;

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

/// A database of its own on the test PostgreSQL, dropped at the end.
struct TestDb {
    server: PgPool,
    name: String,
    config: NodeConfigManifest,
}

impl TestDb {
    async fn create() -> Option<Self> {
        let url = postgres_url()?;
        let server = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("connect to the test PostgreSQL");
        let name = format!("aegis_start_{}", uuid::Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&server)
            .await
            .expect("create the test database");
        let (address, query) = url.split_once('?').unwrap_or((url.as_str(), ""));
        let (host, _) = address.rsplit_once('/').expect("the URL names a database");
        let own = format!("{host}/{name}?{query}");
        let mut config = NodeConfigManifest::default();
        config.spec.database = Some(
            serde_json::from_value(serde_json::json!({ "url": own }))
                .expect("a database section with only a url deserialises"),
        );
        Some(Self {
            server,
            name,
            config,
        })
    }

    /// The database part of a start.
    async fn start(&self) -> anyhow::Result<PgPool> {
        let pool = super::server::connect_postgres(&self.config).await?;
        Ok(pool.expect("the test database answers"))
    }

    async fn remove(self) {
        sqlx::query(&format!("DROP DATABASE {} WITH (FORCE)", self.name))
            .execute(&self.server)
            .await
            .expect("drop the test database");
    }
}

/// Record a migration of a later release, as its start leaves it.
async fn record_a_later_release(pool: &PgPool) {
    sqlx::query(
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
         VALUES ($1, 'of a later release', TRUE, '\\x00', 0)",
    )
    .bind(OF_A_LATER_RELEASE)
    .execute(pool)
    .await
    .expect("record a later release's migration");
}

/// As many migrations are recorded as this release ships, but one of its own
/// is not among them: it is applied.
#[tokio::test]
async fn a_migration_the_database_lacks_is_applied_whatever_the_count() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let pool = db.start().await.expect("the first start");
    record_a_later_release(&pool).await;
    sqlx::query("DROP TABLE step_room")
        .execute(&pool)
        .await
        .unwrap();
    let forgotten = sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 128")
        .execute(&pool)
        .await
        .unwrap()
        .rows_affected();
    pool.close().await;

    let pool = db.start().await.expect("the next start");
    let made: bool = sqlx::query_scalar("SELECT to_regclass('step_room') IS NOT NULL")
        .fetch_one(&pool)
        .await
        .unwrap();
    let recorded: Vec<i64> = sqlx::query_scalar(
        "SELECT version FROM _sqlx_migrations WHERE version IN (128, $1) ORDER BY version",
    )
    .bind(OF_A_LATER_RELEASE)
    .fetch_all(&pool)
    .await
    .unwrap();
    pool.close().await;
    db.remove().await;

    assert_eq!(forgotten, 1, "migration 128 was recorded");
    assert!(made, "the missing migration was not applied");
    assert_eq!(recorded, [128, OF_A_LATER_RELEASE]);
}

/// A database a later release has migrated: this one starts, and names what
/// it does not know. So one server can be updated after another, and a
/// release can be taken back.
#[tokio::test]
async fn a_later_releases_migration_is_named_and_does_not_stop_the_start() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let pool = db.start().await.expect("the first start");
    record_a_later_release(&pool).await;
    pool.close().await;

    let logs = crate::daemon::test_log_capture::capture();
    let started = db.start().await.map(|_| ()).map_err(|e| e.to_string());
    let text = logs.text();
    db.remove().await;

    assert_eq!(started, Ok(()));
    let version = OF_A_LATER_RELEASE.to_string();
    assert!(
        text.lines()
            .any(|line| line.contains("WARN") && line.contains(&version)),
        "no warning names migration {version}"
    );
}

/// An applied migration whose text differs from the shipped one stops the
/// start, which names it, also when nothing is left to apply.
#[tokio::test]
async fn a_migration_applied_with_another_text_stops_the_start() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let pool = db.start().await.expect("the first start");
    sqlx::query("UPDATE _sqlx_migrations SET checksum = '\\x00' WHERE version = 128")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    let started = db.start().await.map(|_| ()).map_err(|e| e.to_string());
    db.remove().await;

    assert!(
        matches!(&started, Err(e) if e.contains("[128]") && e.contains("another text")),
        "the start does not name the migration: {started:?}"
    );
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `aegis node enrol-token`, `aegis node take-storage-root` and `aegis daemon
//! vault-orphans` on a database whose schema is not the one this program
//! ships: each stops, says which of the two is behind, and changes nothing. `vault-orphans` matters most: with
//! `--apply` it removes what has no owner, and it cannot tell that from a
//! schema it does not know. The server's own start does apply what is missing.

use aegis_orchestrator_core::domain::node_config::NodeConfigManifest;
use sqlx::postgres::{PgPool, PgPoolOptions};

use crate::daemon::migrations::MIGRATOR;
use crate::output::OutputFormat;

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
    url: String,
    pool: PgPool,
}

impl TestDb {
    /// With every migration this program ships.
    async fn create() -> Option<Self> {
        let db = Self::create_empty().await?;
        MIGRATOR.run(&db.pool).await.expect("apply every migration");
        Some(db)
    }

    async fn create_empty() -> Option<Self> {
        let server_url = postgres_url()?;
        let server = PgPoolOptions::new()
            .max_connections(1)
            .connect(&server_url)
            .await
            .expect("connect to the test PostgreSQL");
        let name = format!("aegis_command_schema_{}", uuid::Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&server)
            .await
            .expect("create the test database");
        let (address, _) = server_url
            .rsplit_once('/')
            .expect("the URL names a database");
        let url = format!("{address}/{name}");
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .expect("connect to the test database");
        Some(Self {
            server,
            name,
            url,
            pool,
        })
    }

    async fn versions(&self) -> Vec<i64> {
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&self.pool)
            .await
            .unwrap()
    }

    async fn remove(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP DATABASE {} WITH (FORCE)", self.name))
            .execute(&self.server)
            .await
            .expect("drop the test database");
    }

    /// Each command stops with `sentence`, and the schema's record is as it was.
    async fn each_command_stops_with(&self, sentence: &str) {
        let before = self.versions().await;
        let mut manifest = serde_json::to_value(NodeConfigManifest::default()).unwrap();
        manifest["spec"]["node"]["id"] = "schema-test".into();
        manifest["spec"]["database"] = serde_json::json!({ "url": self.url });
        // Nothing listens there: a command that goes on fails with another
        // sentence.
        manifest["spec"]["secrets"] = serde_json::json!({
            "backend": {
                "address": "http://127.0.0.1:1",
                "approle": { "role_id": "none" },
            },
        });
        let dir = tempfile::tempdir().unwrap();
        let storage = dir.path().join("storage");
        manifest["spec"]["storage"] = serde_json::json!({
            "backend": "local_host",
            "local_host": { "mount_point": storage },
        });
        let path = dir.path().join("aegis-config.yaml");
        std::fs::write(&path, serde_yaml::to_string(&manifest).unwrap()).unwrap();

        for apply in [false, true] {
            let refused =
                super::daemon::vault_orphans(Some(path.clone()), apply, OutputFormat::Json)
                    .await
                    .unwrap_err();
            assert!(format!("{refused:#}").contains(sentence), "{refused:#}");
        }
        let config = NodeConfigManifest::load_or_default(Some(path)).unwrap();
        let refused = super::node::issue_enrolment_token(
            &config,
            uuid::Uuid::new_v4(),
            super::node::EnrolRole::Worker,
            1,
            OutputFormat::Json,
        )
        .await
        .unwrap_err();
        assert!(format!("{refused:#}").contains(sentence), "{refused:#}");
        let refused = super::node::take_storage_root(&config, OutputFormat::Json)
            .await
            .unwrap_err();
        assert!(format!("{refused:#}").contains(sentence), "{refused:#}");
        assert!(!storage.exists(), "no volumes' root was made");

        let issued: i64 = sqlx::query_scalar("SELECT count(*) FROM cluster_enrolment_tokens")
            .fetch_one(&self.pool)
            .await
            .unwrap();
        assert_eq!(issued, 0, "no token was issued");
        assert_eq!(self.versions().await, before, "no migration was applied");
    }
}

fn newest() -> i64 {
    MIGRATOR.iter().map(|m| m.version).max().unwrap()
}

/// The server's own start is the one that applies migrations.
#[tokio::test]
async fn the_servers_start_applies_every_migration_the_database_lacks() {
    let Some(db) = TestDb::create_empty().await else {
        return;
    };
    let mut config = NodeConfigManifest::default();
    config.spec.database =
        Some(serde_json::from_value(serde_json::json!({ "url": db.url })).unwrap());
    let pool = crate::daemon::server::connect_postgres(&config)
        .await
        .unwrap()
        .expect("the database answers");
    let mut shipped: Vec<i64> = MIGRATOR.iter().map(|m| m.version).collect();
    shipped.sort_unstable();
    assert_eq!(db.versions().await, shipped);
    pool.close().await;
    db.remove().await;
}

#[tokio::test]
async fn each_command_stops_at_a_newer_database_and_changes_nothing() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    sqlx::query(
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
         VALUES ($1, 'of a later release', true, ''::bytea, 0)",
    )
    .bind(newest() + 1)
    .execute(&db.pool)
    .await
    .unwrap();
    db.each_command_stops_with("newer than this aegis").await;
    db.remove().await;
}

#[tokio::test]
async fn each_command_stops_at_an_older_database_and_changes_nothing() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version = $1")
        .bind(newest())
        .execute(&db.pool)
        .await
        .unwrap();
    db.each_command_stops_with("older than this aegis").await;
    db.remove().await;
}

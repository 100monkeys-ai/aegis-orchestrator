// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Reading `admin_audit_log` (AEGIS ADR-073, clauses 10 and 13) from a real
//! PostgreSQL, with the migrations this binary ships.
//!
//! CI starts a PostgreSQL and sets `AEGIS_TEST_POSTGRES_URL` to a database a
//! superuser can connect to. Each test creates its own database there and
//! drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere the tests say they were skipped and pass.

use aegis_orchestrator_core::domain::admin_audit_log::{
    AuditLogEntry, AuditLogQuery, AuditLogReader, HIDDEN_SECRET_PATH,
};
use aegis_orchestrator_core::infrastructure::repositories::postgres_admin_audit_log::PostgresAuditLogReader;
use chrono::{DateTime, Utc};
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
    /// A database whose log holds only the rows a test writes.
    async fn create() -> Option<Self> {
        let url = postgres_url()?;
        let server = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("connect to the test PostgreSQL");
        let name = format!("aegis_audit_log_{}", Uuid::new_v4().simple());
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
        sqlx::query("DELETE FROM admin_audit_log")
            .execute(&pool)
            .await
            .expect("empty the log");
        Some(Self { server, name, pool })
    }

    async fn remove(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP DATABASE {} WITH (FORCE)", self.name))
            .execute(&self.server)
            .await
            .expect("drop the test database");
    }

    async fn write(&self, actor: &str, action: &str, target: &str, at: &str) {
        sqlx::query(
            "INSERT INTO admin_audit_log (actor_id, action, target_resource, before_state, \
             after_state, created_at) VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(actor)
        .bind(action)
        .bind(target)
        .bind(serde_json::json!({ "limit": 1 }))
        .bind(serde_json::json!({ "limit": 2 }))
        .bind(at.parse::<DateTime<Utc>>().unwrap())
        .execute(&self.pool)
        .await
        .expect("write a row");
    }

    async fn read(&self, query: &AuditLogQuery) -> Vec<AuditLogEntry> {
        PostgresAuditLogReader::new(self.pool.clone())
            .read(query)
            .await
            .expect("read the log")
    }
}

fn everything() -> AuditLogQuery {
    AuditLogQuery {
        actor: None,
        action: None,
        target: None,
        from: None,
        before: None,
        limit: 50,
        offset: 0,
        hide_secret_paths: false,
    }
}

fn some(text: &str) -> Option<String> {
    Some(text.to_string())
}

fn targets(entries: &[AuditLogEntry]) -> Vec<&str> {
    entries.iter().map(|e| e.target_resource.as_str()).collect()
}

#[tokio::test]
async fn the_log_reads_newest_first_by_page_and_by_filter() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    db.write("ada", "override.put", "o:1", "2026-12-01T10:00:00Z")
        .await;
    db.write("bob", "override.delete", "o:2", "2026-12-02T10:00:00Z")
        .await;
    db.write("ada", "grant.delete", "g_1", "2026-12-03T10:00:00Z")
        .await;

    let all = db.read(&everything()).await;
    assert_eq!(targets(&all), ["g_1", "o:2", "o:1"]);
    assert_eq!(all[0].actor_id, "ada");
    assert_eq!(all[0].action, "grant.delete");
    assert_eq!(all[0].before_state.as_ref().unwrap()["limit"], 1);
    assert_eq!(all[0].after_state.as_ref().unwrap()["limit"], 2);

    let read = |query: AuditLogQuery| {
        let db = &db;
        async move {
            let entries = db.read(&query).await;
            targets(&entries).join(" ")
        }
    };
    let page = AuditLogQuery {
        limit: 1,
        offset: 1,
        ..everything()
    };
    assert_eq!(read(page).await, "o:2");
    let by_actor = AuditLogQuery {
        actor: some("ada"),
        ..everything()
    };
    assert_eq!(read(by_actor).await, "g_1 o:1");
    let by_action = AuditLogQuery {
        action: some("delete"),
        ..everything()
    };
    assert_eq!(read(by_action).await, "g_1 o:2");
    // A filter is text, not a pattern: `_` and `%` are themselves.
    let by_target = AuditLogQuery {
        target: some("_"),
        ..everything()
    };
    assert_eq!(read(by_target).await, "g_1");
    let by_time = AuditLogQuery {
        from: Some("2026-12-02T10:00:00Z".parse().unwrap()),
        before: Some("2026-12-03T10:00:00Z".parse().unwrap()),
        ..everything()
    };
    assert_eq!(read(by_time).await, "o:2");
    db.remove().await;
}

/// AEGIS ADR-150 V8: where a reader may not see secret paths, no entry shows
/// one and no filter finds one, and the entry itself is still there.
#[tokio::test]
async fn a_hidden_secret_path_is_neither_shown_nor_found() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    db.write(
        "ada",
        "vault.secret_written",
        "secret:kv/billing/stripe",
        "2026-12-01T10:00:00Z",
    )
    .await;
    let hidden = AuditLogQuery {
        hide_secret_paths: true,
        ..everything()
    };
    assert_eq!(targets(&db.read(&hidden).await), [HIDDEN_SECRET_PATH]);
    let guess = AuditLogQuery {
        target: some("billing"),
        ..hidden
    };
    assert!(db.read(&guess).await.is_empty());
    let shown = AuditLogQuery {
        target: some("billing"),
        ..everything()
    };
    assert_eq!(
        targets(&db.read(&shown).await),
        ["secret:kv/billing/stripe"]
    );
    db.remove().await;
}

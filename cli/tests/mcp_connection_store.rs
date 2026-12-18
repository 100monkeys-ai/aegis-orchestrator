// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The MCP connection store (Zaru ADR-0088 O6; migration 075) against a
//! real PostgreSQL, with the migrations this binary ships.
//!
//! CI starts a PostgreSQL and sets `AEGIS_TEST_POSTGRES_URL`; each test
//! creates its own database there and drops it. In CI a missing URL fails
//! the test; elsewhere the tests say they were skipped and pass.
//!
//! They cover: one active connection per person and client (a second
//! record answers the first); a choice is stored on the active one only;
//! a revoke keeps the row, and a new connection may follow it; a client is
//! in use while an active connection holds it; a client's first sighting
//! is kept, and forgotten.

use aegis_orchestrator_core::infrastructure::repositories::postgres_mcp_connection::{
    ConnectionKind, McpConnectionRow, PostgresMcpConnectionRepository,
};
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
        let name = format!("aegis_mcp_conn_{}", Uuid::new_v4().simple());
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

fn row(user: &str, client: &str) -> McpConnectionRow {
    McpConnectionRow {
        id: Uuid::new_v4(),
        user_id: user.into(),
        realm: "zaru-consumer".into(),
        client_id: client.into(),
        client_name: "Gemini".into(),
        kind: ConnectionKind::Mcp,
        note: "Gemini, 2026-12-01".into(),
        session_id: None,
        workspace_tenant_id: Some(format!("u-{user}")),
        profile_id: None,
        created_at: Utc::now(),
        last_used_at: None,
        noticed_at: None,
        revoked_at: None,
    }
}

#[tokio::test]
async fn connections_are_recorded_chosen_revoked_and_renewed() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repo = PostgresMcpConnectionRepository::new(db.pool.clone());

    let first = repo.record(&row("alice", "c1")).await.unwrap();
    let again = repo.record(&row("alice", "c1")).await.unwrap();
    assert_eq!(
        again.id, first.id,
        "one active connection per person and client"
    );
    assert!(repo.client_in_use("c1").await.unwrap());

    let profile = Uuid::new_v4();
    assert!(repo
        .set_choice(first.id, "alice", "t-team", Some(profile))
        .await
        .unwrap());
    assert!(
        !repo
            .set_choice(first.id, "bob", "t-team", None)
            .await
            .unwrap(),
        "not bob's"
    );
    repo.touch(first.id).await.unwrap();
    let held = repo.latest("alice", "c1").await.unwrap().unwrap();
    assert_eq!(held.workspace_tenant_id.as_deref(), Some("t-team"));
    assert_eq!(held.profile_id, Some(profile));
    assert!(held.last_used_at.is_some());

    let revoked = repo.revoke(first.id, "alice").await.unwrap().unwrap();
    assert!(revoked.revoked_at.is_some());
    assert!(
        repo.revoke(first.id, "alice").await.unwrap().is_none(),
        "revoked once"
    );
    assert!(!repo
        .set_choice(first.id, "alice", "t-team", None)
        .await
        .unwrap());
    assert!(!repo.client_in_use("c1").await.unwrap());

    let mut next = row("alice", "c1");
    next.created_at = Utc::now() + Duration::seconds(1);
    let renewed = repo.record(&next).await.unwrap();
    assert_ne!(renewed.id, first.id, "a new connection after a revoke");
    assert_eq!(
        repo.latest("alice", "c1").await.unwrap().unwrap().id,
        renewed.id
    );
    assert_eq!(
        repo.list_for_user("alice").await.unwrap().len(),
        2,
        "the revoked row is kept"
    );

    let seen = repo.first_seen("zaru-consumer", "c9").await.unwrap();
    assert_eq!(
        repo.first_seen("zaru-consumer", "c9").await.unwrap(),
        seen,
        "kept"
    );
    repo.forget_client("zaru-consumer", "c9").await.unwrap();

    db.remove().await;
}

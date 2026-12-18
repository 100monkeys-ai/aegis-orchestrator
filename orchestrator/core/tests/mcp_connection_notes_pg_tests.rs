// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Migration 092 against Postgres (security-audits/018). A connection made
//! before it keeps its row and is given the note "<client name>, <date>";
//! a CLI connection is kept by its Keycloak session with no workspace, so
//! one person holds as many as they have signed-in sessions; and applied
//! again, 092 changes nothing. Skipped without `AEGIS_TEST_POSTGRES_URL`.

use aegis_orchestrator_core::infrastructure::repositories::postgres_mcp_connection::{
    ConnectionKind, McpConnectionRow, PostgresMcpConnectionRepository,
};
use chrono::Utc;
use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::{Executor, Row};
use uuid::Uuid;

const MIGRATION_076: &str = include_str!("../../../cli/migrations/076_mcp_connections.sql");
const MIGRATION_099: &str = include_str!("../../../cli/migrations/099_connection_notes.sql");

async fn pool_in_fresh_schema(url: &str) -> PgPool {
    let schema = format!("connnotes_{}", Uuid::new_v4().simple());
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(url)
        .await
        .expect("connect");
    admin
        .execute(format!("CREATE SCHEMA {schema}").as_str())
        .await
        .expect("create schema");
    let search_path = format!("SET search_path TO {schema}, public");
    PgPoolOptions::new()
        .max_connections(1)
        .after_connect(move |conn, _| {
            let sql = search_path.clone();
            Box::pin(async move {
                conn.execute(sql.as_str()).await?;
                Ok(())
            })
        })
        .connect(url)
        .await
        .expect("connect in schema")
}

fn cli_row(user: &str, sid: &str) -> McpConnectionRow {
    McpConnectionRow {
        id: Uuid::new_v4(),
        user_id: user.into(),
        realm: "zaru-consumer".into(),
        client_id: "aegis-cli".into(),
        client_name: "aegis CLI".into(),
        kind: ConnectionKind::Cli,
        note: format!("aegis CLI on {sid}"),
        session_id: Some(sid.into()),
        workspace_tenant_id: None,
        profile_id: None,
        created_at: Utc::now(),
        last_used_at: None,
        noticed_at: None,
        revoked_at: None,
    }
}

#[tokio::test]
async fn migration_092_notes_every_connection_and_keeps_cli_sessions_apart() {
    let Ok(url) = std::env::var("AEGIS_TEST_POSTGRES_URL") else {
        eprintln!("skipped: no AEGIS_TEST_POSTGRES_URL");
        return;
    };
    let pool = pool_in_fresh_schema(&url).await;
    pool.execute(MIGRATION_076).await.expect("076");
    let before = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO mcp_connections (id, user_id, realm, client_id, client_name, \
         workspace_tenant_id, created_at) \
         VALUES ($1, 'u-1', 'zaru-consumer', 'c-1', 'Gemini', 'u-1-tenant', '2026-11-03T08:00:00Z')",
    )
    .bind(before)
    .execute(&pool)
    .await
    .expect("a connection made before 092");

    pool.execute(MIGRATION_099).await.expect("099");
    pool.execute(MIGRATION_099).await.expect("099 again");

    let row =
        sqlx::query("SELECT note, kind, workspace_tenant_id FROM mcp_connections WHERE id = $1")
            .bind(before)
            .fetch_one(&pool)
            .await
            .expect("kept");
    assert_eq!(row.get::<String, _>("note"), "Gemini, 2026-11-03");
    assert_eq!(row.get::<String, _>("kind"), "mcp");
    assert_eq!(
        row.get::<Option<String>, _>("workspace_tenant_id")
            .as_deref(),
        Some("u-1-tenant")
    );

    let repo = PostgresMcpConnectionRepository::new(pool.clone());
    let a = repo
        .record_cli_session(&cli_row("u-1", "sid-a"))
        .await
        .expect("a");
    let b = repo
        .record_cli_session(&cli_row("u-1", "sid-b"))
        .await
        .expect("b");
    assert_ne!(a.id, b.id, "two sessions, two connections");
    let mut again = cli_row("u-1", "sid-a");
    again.note = "renamed".into();
    let a2 = repo.record_cli_session(&again).await.expect("a again");
    assert_eq!(a2.id, a.id, "one session is one connection");
    assert_eq!(a2.note, "renamed");
    let listed = repo.list_for_user("u-1").await.expect("list");
    assert_eq!(listed.len(), 3, "{listed:?}");
    assert!(listed
        .iter()
        .filter(|r| r.kind == ConnectionKind::Cli)
        .all(|r| r.workspace_tenant_id.is_none()));
}

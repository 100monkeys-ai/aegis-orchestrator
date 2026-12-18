// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The data step `profile_own_server_tools` (AEGIS ADR-158, Update of
//! 2026-12-11) against a real PostgreSQL: a narrowed profile naming an own
//! server gains its `<family>.*`, once; a profile with the empty list, one
//! naming only a registered remote server, and a deleted profile are left as
//! they were; a second run changes nothing.
//!
//! CI sets `AEGIS_TEST_POSTGRES_URL`; elsewhere the tests say they were
//! skipped and pass.

use aegis_orchestrator::daemon::profile_own_server_tools::run;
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
        let name = format!("aegis_profile_own_tools_{}", Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&server)
            .await
            .expect("create the test database");
        let options: PgConnectOptions = url.parse::<PgConnectOptions>().unwrap().database(&name);
        let pool = PgPoolOptions::new()
            .max_connections(6)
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

async fn binding(pool: &PgPool, provider: &str, url: Option<&str>) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO credential_bindings (id, owner_user_id, tenant_id, credential_type, provider, label, secret_path, service_url) \
         VALUES ($1, 'owner', 'u-owner', 'secret', $2, 'label', 'kv/x', $3)",
    )
    .bind(id)
    .bind(provider)
    .bind(url)
    .execute(pool)
    .await
    .expect("insert a binding");
    id
}

async fn profile(pool: &PgPool, tools: Value, bindings: &[Uuid], deleted: bool) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO profiles (id, tenant_id, user_sub, name, tools, deleted_at) \
         VALUES ($1, 'u-owner', 'owner', $2, $3, CASE WHEN $4 THEN now() END)",
    )
    .bind(id)
    .bind(id.to_string())
    .bind(&tools)
    .bind(deleted)
    .execute(pool)
    .await
    .expect("insert a profile");
    for (position, binding) in bindings.iter().enumerate() {
        sqlx::query(
            "INSERT INTO profile_bindings (profile_id, binding_id, position) VALUES ($1, $2, $3)",
        )
        .bind(id)
        .bind(binding)
        .bind(position as i32)
        .execute(pool)
        .await
        .expect("insert a profile binding");
    }
    id
}

async fn tools_of(pool: &PgPool, id: Uuid) -> Value {
    sqlx::query_scalar("SELECT tools FROM profiles WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("read a profile")
}

#[tokio::test]
async fn narrowed_profiles_naming_an_own_server_keep_it_whole_once() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let pool = &db.pool;
    let acme = binding(pool, "acme-1a2b3c4d", Some("https://mcp.example.com/mcp")).await;
    let remote = binding(pool, "carbon-forge", Some("https://forge.example.com/mcp")).await;
    let plain = binding(pool, "github", None).await;

    let narrowed = profile(pool, json!(["github.list"]), &[plain, acme], false).await;
    let every = profile(pool, json!([]), &[acme], false).await;
    let remote_only = profile(pool, json!(["carbon-forge.read"]), &[remote], false).await;
    let held = profile(pool, json!(["acme-1a2b3c4d.*"]), &[acme], false).await;
    let deleted = profile(pool, json!(["github.list"]), &[acme], true).await;

    let remote_servers = vec!["carbon-forge".to_string()];
    assert_eq!(
        run(pool, &remote_servers).await.expect("the step runs"),
        Some(1)
    );
    assert_eq!(
        tools_of(pool, narrowed).await,
        json!(["github.list", "acme-1a2b3c4d.*"])
    );
    assert_eq!(tools_of(pool, every).await, json!([]));
    assert_eq!(
        tools_of(pool, remote_only).await,
        json!(["carbon-forge.read"])
    );
    assert_eq!(tools_of(pool, held).await, json!(["acme-1a2b3c4d.*"]));
    assert_eq!(tools_of(pool, deleted).await, json!(["github.list"]));

    assert_eq!(
        run(pool, &remote_servers)
            .await
            .expect("the step runs again"),
        None
    );
    assert_eq!(
        tools_of(pool, narrowed).await,
        json!(["github.list", "acme-1a2b3c4d.*"])
    );
    db.remove().await;
}

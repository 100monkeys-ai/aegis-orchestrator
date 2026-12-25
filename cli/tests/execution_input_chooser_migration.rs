// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Migration 145 against a real PostgreSQL, with the migrations this binary
//! ships: an execution that is not finished when it is applied, and is no
//! workflow's agent state, says in its input that who chose it is not known
//! (AEGIS ADR-164, zaru Q-127).
//!
//! CI starts a PostgreSQL and sets `AEGIS_TEST_POSTGRES_URL` to a database a
//! superuser can connect to. The test creates its own database there and
//! drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere it says it was skipped and passes.

use aegis_orchestrator_core::domain::execution::INPUT_CHOOSER_UNKNOWN_KEY;
use serde_json::{json, Value};
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use sqlx::Row;
use uuid::Uuid;

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

/// The migration under test.
const VERSION: i64 = 145;

fn postgres_url() -> Option<String> {
    match std::env::var("AEGIS_TEST_POSTGRES_URL") {
        Ok(url) if !url.is_empty() => Some(url),
        _ if std::env::var_os("CI").is_some() => {
            panic!("AEGIS_TEST_POSTGRES_URL is not set; in CI this test must reach PostgreSQL")
        }
        _ => {
            eprintln!("skipped: AEGIS_TEST_POSTGRES_URL is not set");
            None
        }
    }
}

async fn apply(pool: &PgPool, wanted: impl Fn(i64) -> bool) {
    for migration in MIGRATOR.iter().filter(|m| wanted(m.version)) {
        sqlx::raw_sql(&migration.sql)
            .execute(pool)
            .await
            .unwrap_or_else(|e| panic!("migration {}: {e}", migration.version));
    }
}

async fn input_of(pool: &PgPool, id: Uuid) -> Value {
    sqlx::query("SELECT input FROM executions WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("the execution")
        .get("input")
}

#[tokio::test]
async fn an_unfinished_execution_outside_a_workflow_no_longer_says_who_chose_its_input() {
    let Some(url) = postgres_url() else {
        return;
    };
    let server = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .expect("connect to the test PostgreSQL");
    let name = format!("aegis_execution_chooser_{}", Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&server)
        .await
        .expect("create the test database");
    let options: PgConnectOptions = url.parse::<PgConnectOptions>().unwrap().database(&name);
    // One connection, so what is set on it below holds for every insert.
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .expect("connect to the test database");
    apply(&pool, |version| version < VERSION).await;

    let given = json!({ "topic": "delivery" });
    let marked = json!({ "topic": "delivery", INPUT_CHOOSER_UNKNOWN_KEY: true });
    let cases = [
        ("running", Value::Null, given.clone(), marked.clone()),
        ("pending", Value::Null, given.clone(), marked),
        (
            "running",
            Value::Null,
            json!("text"),
            json!({ "input": "text", INPUT_CHOOSER_UNKNOWN_KEY: true }),
        ),
        // A workflow's agent state: its run says who chose its input.
        (
            "running",
            json!(Uuid::new_v4()),
            given.clone(),
            given.clone(),
        ),
        ("completed", Value::Null, given.clone(), given.clone()),
        ("failed", Value::Null, given.clone(), given.clone()),
        ("cancelled", Value::Null, given.clone(), given),
    ];
    // The rows are read for their input only: no agent stands behind them.
    sqlx::query("SET session_replication_role = replica")
        .execute(&pool)
        .await
        .expect("no foreign keys");
    let mut ids = Vec::new();
    for (status, run, input, _) in &cases {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO executions (id, tenant_id, agent_id, input, status, \
             security_context_name) VALUES ($1, 'zaru-consumer', $2, $3, $4, 'test')",
        )
        .bind(id)
        .bind(Uuid::new_v4())
        .bind(json!({ "intent": null, "input": input, "workflow_execution_id": run }))
        .bind(status)
        .execute(&pool)
        .await
        .expect("an execution");
        ids.push(id);
    }

    // Applied twice, it says the same.
    for _ in 0..2 {
        apply(&pool, |version| version == VERSION).await;
        for (id, (status, run, input, kept)) in ids.iter().zip(&cases) {
            assert_eq!(
                input_of(&pool, *id).await,
                json!({ "intent": null, "input": kept, "workflow_execution_id": run }),
                "a {status} execution of run {run} given {input}"
            );
        }
    }

    pool.close().await;
    sqlx::query(&format!("DROP DATABASE {name} WITH (FORCE)"))
        .execute(&server)
        .await
        .expect("drop the test database");
}

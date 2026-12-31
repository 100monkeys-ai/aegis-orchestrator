// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Whose answer requests wait for, read from a real PostgreSQL with the
//! migrations this binary ships: gated tool calls and workflow gates.
//!
//! CI sets `AEGIS_TEST_POSTGRES_URL` to a database a superuser can connect
//! to; the test makes its own database there and drops it at the end. In CI a
//! missing URL fails the test; elsewhere it says it was skipped and passes.

use aegis_orchestrator_core::application::approval_notices::{PersonWaitedOn, WaitingApprovals};
use aegis_orchestrator_core::domain::repository::LOCAL_SEQUENCE_START;
use aegis_orchestrator_core::infrastructure::repositories::postgres_approval_notices::PostgresWaitingApprovals;
use chrono::{DateTime, Utc};
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use uuid::Uuid;

static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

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

/// 2026-12-31, `minute` past ten.
fn at(minute: u32) -> DateTime<Utc> {
    format!("2026-12-31T10:{minute:02}:00Z").parse().unwrap()
}

/// A gated tool call of `sub`; `workload` when no person made it.
async fn call(pool: &PgPool, sub: &str, status: &str, asked: DateTime<Utc>, workload: bool) {
    sqlx::query(
        "INSERT INTO tool_approval_requests (id, tenant_id, user_sub, execution_id, agent_id, \
         tool_name, arguments, summary, security_context_name, status, created_at, \
         workload_initiator) \
         VALUES ($1, 'zaru-consumer', $2, $3, $4, 'a.tool', '{}', 's', 'zaru-free', $5, $6, \
         CASE WHEN $7 THEN '{}'::jsonb END)",
    )
    .bind(Uuid::new_v4())
    .bind(sub)
    .bind(Uuid::new_v4())
    .bind(Uuid::new_v4())
    .bind(status)
    .bind(asked)
    .bind(workload)
    .execute(pool)
    .await
    .unwrap();
}

/// A workflow run of `sub` with these events, in order.
async fn run(
    pool: &PgPool,
    sub: Option<&str>,
    status: &str,
    events: &[(i64, &str, DateTime<Utc>)],
) {
    let id = Uuid::new_v4();
    let mut tx = pool.begin().await.unwrap();
    // No workflow and no tenant of its own.
    sqlx::query("SET LOCAL session_replication_role = replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO workflow_executions (id, tenant_id, workflow_id, temporal_workflow_id, \
         temporal_run_id, status, security_context_name, initiating_user_sub) \
         VALUES ($1, 'zaru-consumer', $2, 'w', 'r', $3, 'zaru-free', $4)",
    )
    .bind(id)
    .bind(Uuid::new_v4())
    .bind(status)
    .bind(sub)
    .execute(&mut *tx)
    .await
    .unwrap();
    for (sequence, event, posted) in events {
        sqlx::query(
            "INSERT INTO execution_events (execution_id, sequence_number, event_type, created_at) \
             VALUES ($1, $2, $3, $4)",
        )
        .bind(id)
        .bind(*sequence)
        .bind(*event)
        .bind(*posted)
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn a_person_is_waited_on_once_something_of_theirs_has_waited_long_enough() {
    let Some(url) = postgres_url() else { return };
    let server = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .expect("connect to the test PostgreSQL");
    let name = format!("aegis_waiting_{}", Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&server)
        .await
        .expect("create the test database");
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(url.parse::<PgConnectOptions>().unwrap().database(&name))
        .await
        .expect("connect to the test database");
    MIGRATOR.run(&pool).await.expect("apply the migrations");

    const GATE: &str = "HumanInputRequested";

    // Two calls and a gate, of which the newest has not waited long enough:
    // it counts, and only the due ones say when the person is told.
    call(&pool, "both", "pending", at(0), false).await;
    call(&pool, "both", "pending", at(15), false).await;
    run(
        &pool,
        Some("both"),
        "running",
        &[
            (1, "WorkflowExecutionStarted", at(1)),
            (2, GATE, at(5)),
            // Core's own rows, far above the worker's, answer no gate.
            (LOCAL_SEQUENCE_START, "IterationStarted", at(6)),
        ],
    )
    .await;
    // Exactly long enough.
    call(&pool, "edge", "pending", at(10), false).await;

    // Nobody else is waited on: asked too lately, answered, a workload's
    // call, a gate that was answered, a run that ended, a run of nobody.
    call(&pool, "late", "pending", at(11), false).await;
    call(&pool, "answered", "denied", at(0), false).await;
    call(&pool, "workload", "pending", at(0), true).await;
    let passed = [(1, GATE, at(0)), (2, "WorkflowStateEntered", at(2))];
    run(&pool, Some("passed"), "running", &passed).await;
    run(&pool, Some("ended"), "cancelled", &[(1, GATE, at(0))]).await;
    run(&pool, None, "running", &[(1, GATE, at(0))]).await;

    let mut people = PostgresWaitingApprovals::new(pool.clone())
        .waited_on(at(10))
        .await
        .unwrap();
    people.sort_by(|a, b| a.user_sub.cmp(&b.user_sub));
    assert_eq!(
        people,
        vec![
            PersonWaitedOn {
                user_sub: "both".to_string(),
                waiting: 3,
                newest_at: at(15),
                newest_due_at: at(5),
            },
            PersonWaitedOn {
                user_sub: "edge".to_string(),
                waiting: 1,
                newest_at: at(10),
                newest_due_at: at(10),
            },
        ]
    );

    pool.close().await;
    sqlx::query(&format!("DROP DATABASE {name} WITH (FORCE)"))
        .execute(&server)
        .await
        .expect("drop the test database");
}

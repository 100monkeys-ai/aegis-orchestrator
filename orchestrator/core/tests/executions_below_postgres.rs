// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The unfinished executions below one, read from a real PostgreSQL with the
//! migrations the daemon ships (`cli/migrations`, applied in order).
//!
//! CI starts a PostgreSQL and sets `AEGIS_TEST_POSTGRES_URL` to a database a
//! superuser can connect to. The test creates its own database there and
//! drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere it says it was skipped and passes.

use aegis_orchestrator_core::domain::agent::AgentId;
use aegis_orchestrator_core::domain::execution::{Execution, ExecutionId, ExecutionInput};
use aegis_orchestrator_core::domain::repository::ExecutionRepository;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::repositories::postgres_execution::PostgresExecutionRepository;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use uuid::Uuid;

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

/// A database of its own on the test server, migrated as the daemon
/// migrates its own.
async fn migrated_database(url: &str) -> (PgPool, String, PgPool) {
    let server = PgPoolOptions::new()
        .max_connections(1)
        .connect(url)
        .await
        .expect("connect to the test PostgreSQL");
    let name = format!("aegis_below_{}", Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&server)
        .await
        .expect("create the test database");
    let options: PgConnectOptions = url.parse::<PgConnectOptions>().unwrap().database(&name);
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await
        .expect("connect to the test database");
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../cli/migrations");
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .expect("read cli/migrations")
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "sql"))
        .collect();
    files.sort();
    for file in files {
        let sql = std::fs::read_to_string(&file).unwrap();
        sqlx::raw_sql(&sql)
            .execute(&pool)
            .await
            .unwrap_or_else(|e| panic!("apply {}: {e}", file.display()));
    }
    (server, name, pool)
}

fn work() -> ExecutionInput {
    ExecutionInput {
        intent: None,
        input: serde_json::json!({}),
        workspace_volume_id: None,
        workspace_volume_mount_path: None,
        workspace_remote_path: None,
        workflow_execution_id: None,
        attachments: Vec::new(),
    }
}

/// The execution of `tenant` below `parent`, started `offset` seconds later.
fn below(parent: &Execution, tenant: &TenantId, offset: i64) -> Execution {
    let mut child = Execution::new_child(parent.agent_id, work(), 1, parent).unwrap();
    child.tenant_id = tenant.clone();
    child.start();
    child.started_at = parent.started_at + chrono::Duration::seconds(offset);
    child
}

/// Those running or pending at any depth are answered, oldest first, also
/// below one that has ended; the ended ones, another tenant's and another
/// run's are not.
#[tokio::test]
async fn the_unfinished_executions_below_one_are_read_at_every_depth() {
    let Some(url) = postgres_url() else {
        return;
    };
    let (server, name, pool) = migrated_database(&url).await;
    let (tenant, elsewhere) = (TenantId::system(), TenantId::consumer());
    let agent = AgentId::new();
    sqlx::query(
        "INSERT INTO agents (id, tenant_id, name, manifest_yaml, manifest_json, runtime, \
         security_policy) VALUES ($1, $2, 'below-agent', '', '{}', 'python:3.11', '{}')",
    )
    .bind(agent.0)
    .bind(tenant.as_str())
    .execute(&pool)
    .await
    .expect("insert the executions' agent");
    let repo = PostgresExecutionRepository::new(pool.clone());

    let root = || {
        let mut run =
            Execution::new_with_id(ExecutionId::new(), agent, work(), 1, "default".into());
        run.tenant_id = tenant.clone();
        run.start();
        run
    };
    let (run, other) = (root(), root());
    let child = below(&run, &tenant, 1);
    let childs_child = below(&child, &tenant, 1);
    let mut finished = below(&run, &tenant, 3);
    finished.complete();
    let below_finished = below(&finished, &tenant, 1);
    let foreign = below(&run, &elsewhere, 5);
    let others_child = below(&other, &tenant, 6);
    // A parent is stored before what is below it.
    for execution in [
        &run,
        &other,
        &child,
        &childs_child,
        &finished,
        &below_finished,
        &foreign,
        &others_child,
    ] {
        repo.save_for_tenant(&execution.tenant_id, execution)
            .await
            .unwrap();
    }

    let read = repo.unfinished_below_for_tenant(&tenant, run.id).await;
    let of_tenant = repo.unfinished_for_tenant(&tenant).await;

    sqlx::query(&format!("DROP DATABASE {name} WITH (FORCE)"))
        .execute(&server)
        .await
        .expect("drop the test database");

    assert_eq!(
        read.expect("the executions below are read"),
        [child.id, childs_child.id, below_finished.id]
    );
    // Of the whole tenant: every unfinished one, and none of another's.
    let mut of_tenant: Vec<Uuid> = of_tenant
        .expect("the tenant's executions are read")
        .into_iter()
        .map(|id| id.0)
        .collect();
    of_tenant.sort();
    let mut expected = [
        run.id.0,
        other.id.0,
        child.id.0,
        childs_child.id.0,
        below_finished.id.0,
        others_child.id.0,
    ];
    expected.sort();
    assert_eq!(of_tenant, expected);
}

/// A delete leaves an execution that has not ended, and takes one that has.
#[tokio::test]
async fn an_execution_that_has_not_ended_is_not_deleted() {
    let Some(url) = postgres_url() else {
        return;
    };
    let (server, name, pool) = migrated_database(&url).await;
    let tenant = TenantId::system();
    let agent = AgentId::new();
    sqlx::query(
        "INSERT INTO agents (id, tenant_id, name, manifest_yaml, manifest_json, runtime, \
         security_policy) VALUES ($1, $2, 'delete-agent', '', '{}', 'python:3.11', '{}')",
    )
    .bind(agent.0)
    .bind(tenant.as_str())
    .execute(&pool)
    .await
    .expect("insert the execution's agent");
    let repo = PostgresExecutionRepository::new(pool.clone());
    let mut run = Execution::new_with_id(ExecutionId::new(), agent, work(), 1, "default".into());
    run.tenant_id = tenant.clone();

    let mut stayed = Vec::new();
    for step in 0..3 {
        match step {
            0 => {}
            1 => run.start(),
            _ => run.complete(),
        }
        repo.save_for_tenant(&tenant, &run).await.unwrap();
        repo.delete_for_tenant(&tenant, run.id).await.unwrap();
        let after = repo.find_by_id_for_tenant(&tenant, run.id).await.unwrap();
        stayed.push(after.is_some());
    }

    sqlx::query(&format!("DROP DATABASE {name} WITH (FORCE)"))
        .execute(&server)
        .await
        .expect("drop the test database");
    assert_eq!(stayed, [true, true, false], "pending, running, completed");
}

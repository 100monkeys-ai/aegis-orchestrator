// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The executions a person started in a tenant several people share
//! (aegis-architecture ITEM-616), against a real PostgreSQL with the
//! migrations this binary ships.
//!
//! CI starts a PostgreSQL and sets `AEGIS_TEST_POSTGRES_URL` to a database a
//! superuser can connect to. The test creates its own database there and
//! drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere it says it was skipped and passes.

use aegis_orchestrator::daemon::migrations::apply_migrations;
use aegis_orchestrator_core::domain::agent::AgentId;
use aegis_orchestrator_core::domain::execution::{Execution, ExecutionId, ExecutionInput};
use aegis_orchestrator_core::domain::repository::ExecutionRepository;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::WorkflowId;
use aegis_orchestrator_core::infrastructure::repositories::postgres_execution::PostgresExecutionRepository;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};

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

async fn an_agent(pool: &PgPool, tenant: &TenantId) -> AgentId {
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ($1, $1, 'zaru-consumer', $1) ON CONFLICT DO NOTHING",
    )
    .bind(tenant.as_str())
    .execute(pool)
    .await
    .expect("insert the tenant");
    let id = AgentId::new();
    sqlx::query(
        "INSERT INTO agents (id, tenant_id, name, manifest_yaml, manifest_json, runtime, security_policy) \
         VALUES ($1, $2, $3, '', '{}'::jsonb, 'python:3.11', '{}'::jsonb)",
    )
    .bind(id.0)
    .bind(tenant.as_str())
    .bind(format!("bystarter-agent-{}", &id.0.simple().to_string()[..8]))
    .execute(pool)
    .await
    .expect("insert an agent");
    id
}

/// A run of `agent` in `tenant`, started by `starter` `second` seconds after
/// a fixed instant.
async fn a_run(
    repo: &PostgresExecutionRepository,
    tenant: &TenantId,
    agent: AgentId,
    starter: Option<&str>,
    second: i64,
) -> ExecutionId {
    let input = ExecutionInput {
        intent: Some("work".to_string()),
        input: serde_json::json!({}),
        workspace_volume_id: None,
        workspace_volume_mount_path: None,
        workspace_remote_path: None,
        workflow_execution_id: None,
        attachments: Vec::new(),
    };
    let mut run = Execution::new(agent, input, 1, "zaru-free".to_string());
    run.tenant_id = tenant.clone();
    run.initiating_user_sub = starter.map(str::to_string);
    run.started_at =
        chrono::DateTime::from_timestamp(1_760_000_000 + second, 0).expect("an instant");
    repo.save_for_tenant(tenant, &run)
        .await
        .expect("the run is saved");
    run.id
}

#[tokio::test]
async fn a_persons_runs_are_listed_without_anybody_elses() {
    let Some(url) = postgres_url() else { return };
    let server = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .expect("connect to the test PostgreSQL");
    let name = format!("aegis_bystarter_{}", uuid::Uuid::new_v4().simple());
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
    apply_migrations(&pool).await.expect("migrations apply");

    let repo = PostgresExecutionRepository::new(pool.clone());
    let team = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
    let elsewhere = TenantId::new("bystarter-elsewhere").unwrap();
    let agent = an_agent(&pool, &team).await;
    let other_agent = an_agent(&pool, &team).await;
    let agent_elsewhere = an_agent(&pool, &elsewhere).await;

    let mut mine = Vec::new();
    for second in 0..5 {
        mine.push(a_run(&repo, &team, agent, Some("me"), 10 * second).await);
        a_run(&repo, &team, agent, Some("colleague"), 10 * second + 1).await;
        a_run(&repo, &team, agent, None, 10 * second + 2).await;
    }
    let with_other_agent = a_run(&repo, &team, other_agent, Some("me"), 100).await;
    a_run(&repo, &elsewhere, agent_elsewhere, Some("me"), 200).await;
    mine.reverse();

    let ids = |runs: Vec<Execution>| runs.iter().map(|run| run.id).collect::<Vec<_>>();
    let listed = repo
        .find_started_by_for_tenant(&team, "me", None, &[], 3, 0)
        .await
        .expect("the first page");
    assert_eq!(ids(listed), [with_other_agent, mine[0], mine[1]]);
    let listed = repo
        .find_started_by_for_tenant(&team, "me", None, &[], 3, 3)
        .await
        .expect("the second page");
    assert_eq!(ids(listed), mine[2..5]);
    let listed = repo
        .find_started_by_for_tenant(&team, "me", Some(agent), &[], 20, 0)
        .await
        .expect("one agent's");
    assert_eq!(ids(listed), mine);
    let listed = repo
        .find_started_by_for_tenant(&team, "me", None, &[WorkflowId::new()], 20, 0)
        .await
        .expect("one workflow's");
    assert!(listed.is_empty(), "none of them ran in that workflow");

    pool.close().await;
    sqlx::query(&format!("DROP DATABASE {name} WITH (FORCE)"))
        .execute(&server)
        .await
        .expect("drop the test database");
}

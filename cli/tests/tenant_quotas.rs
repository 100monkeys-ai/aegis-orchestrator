// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The tenant quotas as the daemon builds them (ADR-056, ADR-112, Update of
//! 2026-12-12, the switch-on), against a real PostgreSQL with the migrations
//! this binary ships.
//!
//! A Free person's own tenant may add five agents and run two executions at
//! once: a sixth new agent is refused with the quota error naming the plan's
//! limit, while an update or an overwrite of an agent it holds is not; a
//! third execution is refused. The platform's own tenants, `aegis-system`
//! and the consumer pool, pass both checks.
//!
//! CI sets `AEGIS_TEST_POSTGRES_URL`; each test makes its own database there
//! and drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere the tests say they were skipped and pass.

use std::sync::Arc;

use aegis_orchestrator::daemon::migrations::apply_migrations;
use aegis_orchestrator::daemon::server::{daemon_person_tiers, daemon_tenant_quota_service};
use aegis_orchestrator_core::application::agent::AgentLifecycleService;
use aegis_orchestrator_core::application::lifecycle::StandardAgentLifecycleService;
use aegis_orchestrator_core::domain::agent::{AgentId, AgentManifest, AgentScope};
use aegis_orchestrator_core::domain::execution::{Execution, ExecutionInput};
use aegis_orchestrator_core::domain::repository::{AgentRepository, ExecutionRepository};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::postgres_agent::PostgresAgentRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_execution::PostgresExecutionRepository;
use aegis_orchestrator_core::infrastructure::security_context::InMemorySecurityContextRepository;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};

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

struct Db {
    server: PgPool,
    name: String,
    pool: PgPool,
}

impl Db {
    async fn new() -> Option<Self> {
        let url = postgres_url()?;
        let server = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("connect to the test PostgreSQL");
        let name = format!("aegis_quotas_{}", uuid::Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&server)
            .await
            .expect("create the test database");
        let options = url
            .parse::<PgConnectOptions>()
            .expect("the URL parses")
            .database(&name);
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await
            .expect("connect to the test database");
        apply_migrations(&pool).await.expect("migrations apply");
        Some(Self { server, name, pool })
    }

    async fn drop(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP DATABASE {} WITH (FORCE)", self.name))
            .execute(&self.server)
            .await
            .expect("drop the test database");
    }
}

/// The agent and execution repositories and the services as the daemon
/// builds them, the lifecycle service holding the daemon's quota service.
struct Daemon {
    agents: Arc<PostgresAgentRepository>,
    executions: Arc<PostgresExecutionRepository>,
    lifecycle: StandardAgentLifecycleService,
    quotas: Arc<aegis_orchestrator_core::application::tenant_quota::TenantQuotaService>,
}

fn daemon(pool: &PgPool) -> Daemon {
    let agents = Arc::new(PostgresAgentRepository::new(pool.clone()));
    let executions = Arc::new(PostgresExecutionRepository::new(pool.clone()));
    let bus = Arc::new(EventBus::new(64));
    let quotas = daemon_tenant_quota_service(
        pool,
        daemon_person_tiers(pool),
        agents.clone(),
        executions.clone(),
        bus.clone(),
    );
    let lifecycle = StandardAgentLifecycleService::new(
        agents.clone(),
        bus,
        Arc::new(InMemorySecurityContextRepository::new()),
    )
    .with_quota_service(quotas.clone());
    Daemon {
        agents,
        executions,
        lifecycle,
        quotas,
    }
}

async fn insert_tenant(pool: &PgPool, tenant: &TenantId) {
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ($1, $1, 'zaru-consumer', $1) ON CONFLICT DO NOTHING",
    )
    .bind(tenant.as_str())
    .execute(pool)
    .await
    .expect("insert the tenant");
}

fn manifest(name: &str, version: &str) -> AgentManifest {
    serde_yaml::from_str(&format!(
        "apiVersion: 100monkeys.ai/v1\nkind: Agent\nmetadata:\n  name: {name}\n  version: {version}\n\
         spec:\n  runtime:\n    language: python\n    version: \"3.11\"\n  task:\n    instruction: noop\n"
    ))
    .expect("the manifest parses")
}

async fn deploy(
    daemon: &Daemon,
    tenant: &TenantId,
    name: &str,
    version: &str,
    force: bool,
) -> anyhow::Result<AgentId> {
    daemon
        .lifecycle
        .deploy_agent_for_tenant(
            tenant,
            manifest(name, version),
            force,
            AgentScope::Tenant,
            None,
        )
        .await
}

async fn start_running(daemon: &Daemon, tenant: &TenantId, agent_id: AgentId) {
    let input = ExecutionInput {
        intent: Some("work".to_string()),
        input: serde_json::json!({ "tenant_id": tenant.as_str() }),
        workspace_volume_id: None,
        workspace_volume_mount_path: None,
        workspace_remote_path: None,
        workflow_execution_id: None,
        attachments: Vec::new(),
    };
    let mut execution = Execution::new(agent_id, input, 3, "aegis-system-operator".to_string());
    execution.tenant_id = tenant.clone();
    execution.start();
    daemon
        .executions
        .save_for_tenant(tenant, &execution)
        .await
        .expect("save a running execution");
}

#[tokio::test]
async fn a_free_persons_tenant_may_not_add_a_sixth_agent_but_may_update_and_overwrite_at_the_cap() {
    let Some(db) = Db::new().await else { return };
    let daemon = daemon(&db.pool);
    let tenant = TenantId::for_consumer_user("7a1c0e52-4b7d-4f0e-9a51-3c2f1d0e9b84").unwrap();
    insert_tenant(&db.pool, &tenant).await;

    let mut ids = Vec::new();
    for i in 0..5 {
        ids.push(
            deploy(&daemon, &tenant, &format!("agent-{i}"), "1.0.0", false)
                .await
                .expect("under the cap"),
        );
    }

    let refused = deploy(&daemon, &tenant, "agent-5", "1.0.0", false)
        .await
        .expect_err("a sixth agent is refused");
    let message = refused.to_string();
    assert_eq!(
        message,
        "Plan limit reached: this workspace may have 5 agents, and has as many. Archive one to \
         add another. The Pro plan allows 50."
    );
    assert_eq!(daemon.agents.count_active(&tenant).await.unwrap(), 5);

    daemon
        .lifecycle
        .update_agent_for_tenant(&tenant, ids[1], manifest("agent-1", "1.0.1"))
        .await
        .expect("an update adds no agent");
    deploy(&daemon, &tenant, "agent-2", "1.0.0", true)
        .await
        .expect("an overwrite adds no agent");
    assert_eq!(daemon.agents.count_active(&tenant).await.unwrap(), 5);
    db.drop().await;
}

/// ADR-056 clause 1: a read by another tenant's id answers nothing. Each read
/// is made by the owner too, so an empty answer is the tenant's and not a
/// missing row's.
#[tokio::test]
async fn a_tenant_reads_no_agent_or_execution_of_another_by_its_id() {
    let Some(db) = Db::new().await else { return };
    let daemon = daemon(&db.pool);
    let owner = TenantId::for_consumer_user("3f9b2c1d-5e6a-4b7c-8d9e-0f1a2b3c4d5e").unwrap();
    let other = TenantId::for_consumer_user("c4d5e6f7-0819-4a2b-9c3d-4e5f60718293").unwrap();
    insert_tenant(&db.pool, &owner).await;
    insert_tenant(&db.pool, &other).await;
    let agent = deploy(&daemon, &owner, "worker", "1.0.0", false)
        .await
        .unwrap();
    start_running(&daemon, &owner, agent).await;
    let execution = daemon
        .executions
        .find_recent_for_tenant(&owner, 10, 0)
        .await
        .unwrap()[0]
        .id;

    let mut agents = Vec::new();
    let mut executions = Vec::new();
    for tenant in [&owner, &other] {
        agents.push((
            daemon
                .agents
                .find_by_id_for_tenant(tenant, agent)
                .await
                .unwrap()
                .is_some(),
            daemon
                .agents
                .list_all_for_tenant(tenant)
                .await
                .unwrap()
                .len(),
        ));
        executions.push((
            daemon
                .executions
                .find_by_id_for_tenant(tenant, execution)
                .await
                .unwrap()
                .is_some(),
            daemon
                .executions
                .find_by_agent_for_tenant(tenant, agent, 10, 0)
                .await
                .unwrap()
                .len(),
        ));
    }
    db.drop().await;

    assert_eq!(agents, [(true, 1), (false, 0)], "agents: owner, other");
    assert_eq!(
        executions,
        [(true, 1), (false, 0)],
        "executions: owner, other"
    );
}

#[tokio::test]
async fn a_free_persons_tenant_may_not_run_a_third_execution_at_once() {
    let Some(db) = Db::new().await else { return };
    let daemon = daemon(&db.pool);
    let tenant = TenantId::for_consumer_user("0d3e5f6a-1b2c-4d8e-9f70-a1b2c3d4e5f6").unwrap();
    insert_tenant(&db.pool, &tenant).await;
    let agent = deploy(&daemon, &tenant, "worker", "1.0.0", false)
        .await
        .unwrap();

    start_running(&daemon, &tenant, agent).await;
    daemon
        .quotas
        .check_execution_quota(&tenant)
        .await
        .expect("a second execution is allowed");
    start_running(&daemon, &tenant, agent).await;
    let refused = daemon
        .quotas
        .check_execution_quota(&tenant)
        .await
        .expect_err("a third is refused");
    assert!(
        refused
            .to_string()
            .contains("may have 2 agent runs going at once"),
        "{refused}"
    );
    db.drop().await;
}

#[tokio::test]
async fn the_platforms_own_tenants_pass_both_checks_past_every_customer_cap() {
    let Some(db) = Db::new().await else { return };
    let daemon = daemon(&db.pool);
    for tenant in [TenantId::system(), TenantId::consumer()] {
        for i in 0..6 {
            deploy(&daemon, &tenant, &format!("platform-{i}"), "1.0.0", false)
                .await
                .unwrap_or_else(|e| panic!("{tenant} is not capped: {e}"));
        }
        let agent = daemon
            .agents
            .find_by_name_for_tenant(&tenant, "platform-0")
            .await
            .unwrap()
            .unwrap()
            .id;
        for _ in 0..3 {
            start_running(&daemon, &tenant, agent).await;
        }
        daemon
            .quotas
            .check_execution_quota(&tenant)
            .await
            .unwrap_or_else(|e| panic!("{tenant} is not capped: {e}"));
    }
    db.drop().await;
}

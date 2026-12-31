// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The agent visibility model (AEGIS ADR-095) against a real PostgreSQL with
//! the migrations this binary ships.
//!
//! A global agent belongs to `aegis-system`: the database refuses one of any
//! other tenant. Every tenant sees it by id and by name, its own agent of
//! the name first, and no tenant's update reaches it.
//!
//! CI sets `AEGIS_TEST_POSTGRES_URL`; each test makes its own database there
//! and drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere the tests say they were skipped and pass.

use std::sync::Arc;

use aegis_orchestrator::daemon::migrations::apply_migrations;
use aegis_orchestrator_core::application::agent::AgentLifecycleService;
use aegis_orchestrator_core::application::lifecycle::StandardAgentLifecycleService;
use aegis_orchestrator_core::domain::agent::{AgentId, AgentManifest, AgentScope};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::postgres_agent::PostgresAgentRepository;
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
        let name = format!("aegis_visibility_{}", uuid::Uuid::new_v4().simple());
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

fn agents(pool: &PgPool) -> StandardAgentLifecycleService {
    StandardAgentLifecycleService::new(
        Arc::new(PostgresAgentRepository::new(pool.clone())),
        Arc::new(EventBus::new(16)),
        Arc::new(InMemorySecurityContextRepository::new()),
    )
}

async fn alice(pool: &PgPool) -> TenantId {
    let tenant = TenantId::for_consumer_user("7a1c0e52-4b7d-4f0e-9a51-3c2f1d0e9b84").unwrap();
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ($1, $1, 'zaru-consumer', $1) ON CONFLICT DO NOTHING",
    )
    .bind(tenant.as_str())
    .execute(pool)
    .await
    .expect("insert the tenant");
    tenant
}

fn manifest(name: &str, version: &str) -> AgentManifest {
    serde_yaml::from_str(&format!(
        "apiVersion: 100monkeys.ai/v1\nkind: Agent\nmetadata:\n  name: {name}\n  version: {version}\n\
         spec:\n  runtime:\n    language: python\n    version: \"3.11\"\n  task:\n    instruction: noop\n"
    ))
    .expect("the manifest parses")
}

async fn deploy(
    agents: &StandardAgentLifecycleService,
    tenant: &TenantId,
    name: &str,
    scope: AgentScope,
) -> anyhow::Result<AgentId> {
    agents
        .deploy_agent_for_tenant(tenant, manifest(name, "1.0.0"), false, scope, None)
        .await
}

/// The constraint that refused moving `agent` to `scope`, or `None` when the
/// database took it.
async fn refusing_constraint(pool: &PgPool, agent: AgentId, scope: &str) -> Option<String> {
    sqlx::query("UPDATE agents SET scope = $1 WHERE id = $2")
        .bind(scope)
        .bind(agent.0)
        .execute(pool)
        .await
        .err()
        .map(|e| {
            e.as_database_error()
                .and_then(|e| e.constraint())
                .unwrap_or_else(|| panic!("refused by no constraint: {e}"))
                .to_string()
        })
}

/// Clause 1: a global agent of any tenant but `aegis-system` is refused, by a
/// deploy and by the database itself, and `tenant` and `global` are the only
/// scopes.
#[tokio::test]
async fn a_global_agent_outside_aegis_system_is_refused() {
    let Some(db) = Db::new().await else { return };
    let agents = agents(&db.pool);
    let alice = alice(&db.pool).await;

    deploy(&agents, &alice, "alices-global", AgentScope::Global)
        .await
        .expect_err("a global agent of a person's tenant is refused");
    let saved: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agents WHERE name = $1")
        .bind("alices-global")
        .fetch_one(&db.pool)
        .await
        .expect("count the agents");
    assert_eq!(saved, 0, "the refused agent was saved");

    let own = deploy(&agents, &alice, "alices-own", AgentScope::Tenant)
        .await
        .expect("a tenant agent deploys");
    assert_eq!(
        refusing_constraint(&db.pool, own, "global")
            .await
            .as_deref(),
        Some("agents_global_requires_system_tenant")
    );
    assert_eq!(
        refusing_constraint(&db.pool, own, "user").await.as_deref(),
        Some("agents_scope_check")
    );
    let system = deploy(&agents, &TenantId::system(), "builtin", AgentScope::Global)
        .await
        .expect("aegis-system holds global agents");
    assert_eq!(refusing_constraint(&db.pool, system, "global").await, None);
    db.drop().await;
}

/// Clause 2: the lookups that use an agent find a global one from any
/// tenant, the tenant's own of the name first; the lookups that change one
/// search the caller's tenant alone, so its update is refused and changes
/// nothing.
#[tokio::test]
async fn a_tenant_sees_a_global_agent_and_cannot_update_it() {
    let Some(db) = Db::new().await else { return };
    let agents = agents(&db.pool);
    let alice = alice(&db.pool).await;
    let system = TenantId::system();
    let global = deploy(&agents, &system, "helper", AgentScope::Global)
        .await
        .expect("the global agent deploys");

    let seen = agents
        .get_agent_visible(&alice, global)
        .await
        .expect("a tenant views the global agent by its id");
    assert_eq!((seen.id, seen.scope), (global, AgentScope::Global));
    assert_eq!(
        agents
            .lookup_agent_visible_for_tenant(&alice, "helper")
            .await
            .expect("the lookup reads"),
        Some(global),
        "a tenant finds the global agent by its name"
    );

    agents
        .get_agent_for_tenant(&alice, global)
        .await
        .expect_err("the lookup a change makes does not find the global agent");
    agents
        .update_agent_for_tenant(&alice, global, manifest("helper", "6.6.6"))
        .await
        .expect_err("a tenant's update of the global agent is refused");
    let after = agents
        .get_agent_visible(&alice, global)
        .await
        .expect("the global agent is still there");
    assert_eq!(after.manifest.metadata.version, "1.0.0");

    // A tenant may not take a built-in's name (ITEM-178), so the tenant's
    // agent of a shared name is the older one.
    let own = deploy(&agents, &alice, "shared-name", AgentScope::Tenant)
        .await
        .expect("a tenant's own agent deploys");
    deploy(&agents, &system, "shared-name", AgentScope::Global)
        .await
        .expect("the global agent of the same name deploys");
    assert_eq!(
        agents
            .lookup_agent_visible_for_tenant(&alice, "shared-name")
            .await
            .expect("the lookup reads"),
        Some(own),
        "the tenant's own agent comes before the global one"
    );
    db.drop().await;
}

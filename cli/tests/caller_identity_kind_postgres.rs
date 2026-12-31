// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The caller's recorded identity kind (AEGIS security-audits/014 §5, B's
//! caveat; migration 094) against a real PostgreSQL, with the migrations
//! this binary ships.
//!
//! CI starts a PostgreSQL and sets `AEGIS_TEST_POSTGRES_URL` to a database a
//! superuser can connect to. Each test creates its own database there and
//! drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere the tests say they were skipped and pass.
//!
//! They cover: an execution's recorded kind round-trips through the
//! repository, and a row with none (written before migration 094) reads
//! with none; a SEAL session's recorded kind round-trips through its body,
//! and a body written before it was recorded reads with none; the client a
//! person signed in with is kept the same way.

use aegis_orchestrator::daemon::migrations::apply_migrations;
use aegis_orchestrator_core::domain::agent::AgentId;
use aegis_orchestrator_core::domain::execution::{Execution, ExecutionId, ExecutionInput};
use aegis_orchestrator_core::domain::iam::{AegisRole, IdentityKind};
use aegis_orchestrator_core::domain::repository::ExecutionRepository;
use aegis_orchestrator_core::domain::seal_session::SealSession;
use aegis_orchestrator_core::domain::seal_session_repository::SealSessionRepository;
use aegis_orchestrator_core::domain::security_context::{SecurityContext, SecurityContextMetadata};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::repositories::postgres_execution::PostgresExecutionRepository;
use aegis_orchestrator_core::infrastructure::seal::session_repository::PostgresSealSessionRepository;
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
        let name = format!("aegis_callerkind_{}", uuid::Uuid::new_v4().simple());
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

async fn insert_agent(pool: &PgPool, tenant: &TenantId) -> AgentId {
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
    .bind(format!("callerkind-agent-{}", &id.0.simple().to_string()[..8]))
    .execute(pool)
    .await
    .expect("insert an agent");
    id
}

async fn run_of(pool: &PgPool, tenant: &TenantId, kind: Option<IdentityKind>) -> Execution {
    let agent_id = insert_agent(pool, tenant).await;
    let input = ExecutionInput {
        intent: Some("work".to_string()),
        input: serde_json::json!({}),
        workspace_volume_id: None,
        workspace_volume_mount_path: None,
        workspace_remote_path: None,
        workflow_execution_id: None,
        attachments: Vec::new(),
    };
    let mut e = Execution::new(agent_id, input, 3, "aegis-system-operator".to_string());
    e.tenant_id = tenant.clone();
    e.initiating_user_sub = Some("operator-sub".to_string());
    e.initiating_user_kind = kind;
    e
}

fn operator() -> IdentityKind {
    IdentityKind::Operator {
        aegis_role: AegisRole::Operator,
    }
}

#[tokio::test]
async fn an_executions_recorded_kind_round_trips_and_a_row_without_one_reads_none() {
    let Some(db) = Db::new().await else { return };
    let tenant = TenantId::new("callerkind-tenant").unwrap();
    let repo = PostgresExecutionRepository::new(db.pool.clone());

    let recorded = run_of(&db.pool, &tenant, Some(operator())).await;
    repo.save_for_tenant(&tenant, &recorded).await.unwrap();
    let read = repo
        .find_by_id_for_tenant(&tenant, recorded.id)
        .await
        .unwrap()
        .expect("the run is stored");
    assert_eq!(read.initiating_user_kind, Some(operator()));
    let unscoped = repo
        .find_by_id_unscoped(recorded.id)
        .await
        .unwrap()
        .expect("the run is stored");
    assert_eq!(unscoped.initiating_user_kind, Some(operator()));

    // A row written before the kind was recorded holds none, and reads so.
    let unrecorded = run_of(&db.pool, &tenant, None).await;
    repo.save_for_tenant(&tenant, &unrecorded).await.unwrap();
    let read = repo
        .find_by_id_for_tenant(&tenant, unrecorded.id)
        .await
        .unwrap()
        .expect("the run is stored");
    assert_eq!(read.initiating_user_kind, None);
    assert_eq!(read.initiating_user_sub.as_deref(), Some("operator-sub"));

    db.drop().await;
}

/// A run keeps the security context it was created with: a later save of it
/// under another name writes the rest and leaves the context (ADR-083 §1).
#[tokio::test]
async fn a_later_save_leaves_an_executions_security_context() {
    let Some(db) = Db::new().await else { return };
    let tenant = TenantId::new("callerkind-tenant").unwrap();
    let repo = PostgresExecutionRepository::new(db.pool.clone());

    let mut run = run_of(&db.pool, &tenant, None).await;
    run.security_context_name = "zaru-free".to_string();
    repo.save_for_tenant(&tenant, &run).await.unwrap();

    run.security_context_name = "aegis-system-operator".to_string();
    run.initiating_user_sub = Some("another-sub".to_string());
    repo.save_for_tenant(&tenant, &run).await.unwrap();

    let read = repo
        .find_by_id_for_tenant(&tenant, run.id)
        .await
        .unwrap()
        .expect("the run is stored");
    assert_eq!(read.security_context_name, "zaru-free");
    assert_eq!(
        read.initiating_user_sub.as_deref(),
        Some("another-sub"),
        "the second save was written"
    );

    db.drop().await;
}

fn context() -> SecurityContext {
    SecurityContext {
        name: "aegis-system-operator".to_string(),
        description: "operator".to_string(),
        capabilities: vec![],
        deny_list: vec![],
        metadata: SecurityContextMetadata {
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            version: 1,
        },
    }
}

fn session(kind: Option<IdentityKind>) -> SealSession {
    SealSession::new(
        AgentId::new(),
        ExecutionId::new(),
        vec![1, 2, 3],
        format!("token-{}", uuid::Uuid::new_v4()),
        context(),
        TenantId::system(),
    )
    .with_principal_metadata(None, Some("operator-sub".to_string()), None, None)
    .with_caller_identity_kind(kind)
}

#[tokio::test]
async fn a_sessions_sign_in_client_round_trips_and_a_body_without_one_reads_none() {
    let Some(db) = Db::new().await else { return };
    let repo = PostgresSealSessionRepository::new(db.pool.clone());

    let recorded = session(None).with_sign_in_client(Some("zaru-client".to_string()));
    let id = recorded.id;
    repo.save(recorded).await.unwrap();
    let read = repo.find_by_id(&id).await.unwrap().expect("stored");
    assert_eq!(read.sign_in_client.as_deref(), Some("zaru-client"));

    // A body written before the client was recorded has no such key.
    sqlx::query("UPDATE seal_sessions SET body = body - 'sign_in_client' WHERE id = $1")
        .bind(id.0)
        .execute(&db.pool)
        .await
        .unwrap();
    let read = repo.find_by_id(&id).await.unwrap().expect("stored");
    assert_eq!(read.sign_in_client, None);

    db.drop().await;
}

/// AEGIS DEC-93 clause 7: a session keeps the scopes of the key that
/// attested it on every member, a key with none among them.
#[tokio::test]
async fn a_sessions_key_scopes_round_trip() {
    let Some(db) = Db::new().await else { return };
    let repo = PostgresSealSessionRepository::new(db.pool.clone());

    for scopes in [Some(vec!["agent:read".to_string()]), Some(vec![]), None] {
        let recorded = session(None).with_key_scopes(scopes.clone());
        let id = recorded.id;
        repo.save(recorded).await.unwrap();
        let read = repo.find_by_id(&id).await.unwrap().expect("stored");
        assert_eq!(read.key_scopes, scopes);
    }

    db.drop().await;
}

#[tokio::test]
async fn a_sessions_recorded_kind_round_trips_and_a_body_without_one_reads_none() {
    let Some(db) = Db::new().await else { return };
    let repo = PostgresSealSessionRepository::new(db.pool.clone());

    let recorded = session(Some(operator()));
    let id = recorded.id;
    repo.save(recorded).await.unwrap();
    let read = repo.find_by_id(&id).await.unwrap().expect("stored");
    assert_eq!(read.caller_identity_kind, Some(operator()));

    // A body written before the kind was recorded has no such key.
    let earlier = session(None);
    let id = earlier.id;
    repo.save(earlier).await.unwrap();
    sqlx::query("UPDATE seal_sessions SET body = body - 'caller_identity_kind' WHERE id = $1")
        .bind(id.0)
        .execute(&db.pool)
        .await
        .unwrap();
    let read = repo.find_by_id(&id).await.unwrap().expect("stored");
    assert_eq!(read.caller_identity_kind, None);
    assert_eq!(read.user_id.as_deref(), Some("operator-sub"));

    db.drop().await;
}

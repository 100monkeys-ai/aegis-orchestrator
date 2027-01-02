// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The key scopes a run, a schedule and a waiting call carry (aa ITEM-417),
//! against a real PostgreSQL, with the migrations this binary ships.
//!
//! CI starts a PostgreSQL and sets `AEGIS_TEST_POSTGRES_URL` to a database a
//! superuser can connect to. Each test creates its own database there and
//! drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere the tests say they were skipped and pass.

use aegis_orchestrator::daemon::migrations::apply_migrations;
use aegis_orchestrator_core::domain::agent::AgentId;
use aegis_orchestrator_core::domain::execution::{
    Execution, ExecutionId, ExecutionInput, ExecutionStatus,
};
use aegis_orchestrator_core::domain::iam::{IdentityKind, UserIdentity, ZaruTier};
use aegis_orchestrator_core::domain::repository::{
    ExecutionRepository, WorkflowExecutionRepository,
};
use aegis_orchestrator_core::domain::schedule::{Schedule, ScheduleRepository};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::{
    Blackboard, StateName, WorkflowExecution, WorkflowId,
};
use aegis_orchestrator_core::infrastructure::repositories::postgres_execution::PostgresExecutionRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_schedule::PostgresScheduleRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_workflow_execution::PostgresWorkflowExecutionRepository;
use chrono::Utc;
use serde_json::json;
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use std::collections::HashMap;
use uuid::Uuid;

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

/// A tenant every migrated database holds (migration 001).
const TENANT: &str = "aegis-system";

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
        let name = format!("aegis_workload_{}", Uuid::new_v4().simple());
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

fn tenant() -> TenantId {
    TenantId::new(TENANT).unwrap()
}

fn held(names: &[&str]) -> Option<Vec<String>> {
    Some(names.iter().map(|name| name.to_string()).collect())
}

async fn insert_workflow(pool: &PgPool) -> Uuid {
    let workflow = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO workflows (id, tenant_id, name, version, yaml_source, domain_json, temporal_def_json) \
         VALUES ($1, $2, $3, '1.0.0', 'x', '{}', '{}')",
    )
    .bind(workflow)
    .bind(TENANT)
    .bind(format!("deploy-{}", &workflow.simple().to_string()[..8]))
    .execute(pool)
    .await
    .unwrap();
    workflow
}

async fn insert_agent(pool: &PgPool) -> AgentId {
    let id = AgentId::new();
    sqlx::query(
        "INSERT INTO agents (id, tenant_id, name, manifest_yaml, manifest_json, runtime, security_policy) \
         VALUES ($1, $2, $3, '', '{}'::jsonb, 'python:3.11', '{}'::jsonb)",
    )
    .bind(id.0)
    .bind(TENANT)
    .bind(format!("scopes-agent-{}", &id.0.simple().to_string()[..8]))
    .execute(pool)
    .await
    .expect("insert an agent");
    id
}

/// The migration adds one nullable list to each of the four tables, and run
/// again changes nothing.
#[tokio::test]
async fn the_migration_adds_nullable_lists_and_run_again_changes_nothing() {
    let Some(db) = Db::new().await else { return };
    let columns = || async {
        sqlx::query_as::<_, (String, String, String)>(
            "SELECT table_name::text, data_type::text, is_nullable::text \
               FROM information_schema.columns WHERE column_name = 'key_scopes' \
                AND table_name IN ('executions', 'workflow_executions', 'schedules', \
                                   'tool_approval_requests') ORDER BY table_name",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap()
    };
    let before = columns().await;
    assert_eq!(before.len(), 4, "{before:?}");
    assert!(
        before.iter().all(|(_, t, n)| t == "ARRAY" && n == "YES"),
        "{before:?}"
    );
    let migration = MIGRATOR
        .iter()
        .find(|m| m.description == "run key scopes")
        .expect("the migration ships");
    sqlx::raw_sql(&migration.sql)
        .execute(&db.pool)
        .await
        .expect("the migration run again");
    assert_eq!(columns().await, before);
    db.drop().await;
}

/// A run's scopes are read back as stored: some, none held, or none stored.
/// A later save that carries none leaves them.
#[tokio::test]
async fn a_runs_key_scopes_round_trip_and_are_never_cleared() {
    let Some(db) = Db::new().await else { return };
    let executions = PostgresExecutionRepository::new(db.pool.clone());
    let runs = PostgresWorkflowExecutionRepository::new(db.pool.clone());
    let workflow = insert_workflow(&db.pool).await;
    let agent = insert_agent(&db.pool).await;
    for scopes in [held(&["agent:execute", "agent:read"]), held(&[]), None] {
        let mut execution = Execution::new(
            agent,
            ExecutionInput {
                intent: None,
                input: json!({ "tenant_id": TENANT }),
                workspace_volume_id: None,
                workspace_volume_mount_path: None,
                workspace_remote_path: None,
                workflow_execution_id: None,
                attachments: Vec::new(),
            },
            1,
            "aegis-system-agent-runtime".to_string(),
        );
        execution.key_scopes = scopes.clone();
        executions
            .save_for_tenant(&tenant(), &execution)
            .await
            .unwrap();
        execution.key_scopes = None;
        executions
            .save_for_tenant(&tenant(), &execution)
            .await
            .unwrap();
        let read = executions
            .find_by_id_for_tenant(&tenant(), execution.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(read.key_scopes, scopes);
        let read = executions
            .find_by_id_unscoped(execution.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(read.key_scopes, scopes);

        let now = Utc::now();
        let mut run = WorkflowExecution {
            key_scopes: scopes.clone(),
            initiating_identity_kind: None,
            running_states: Vec::new(),
            workload_initiator: None,
            seal_attestation: None,
            id: ExecutionId::new(),
            workflow_id: WorkflowId(workflow),
            tenant_id: tenant(),
            status: ExecutionStatus::Running,
            current_state: StateName::new("START").unwrap(),
            blackboard: Blackboard::new(),
            input: json!({}),
            state_outputs: HashMap::new(),
            final_output: None,
            started_at: now,
            last_transition_at: now,
            initiating_user_sub: Some("u-starter".to_string()),
            security_context_name: "aegis-system-operator".to_string(),
            parent_execution_id: None,
            edge_id: None,
        };
        runs.save_for_tenant(&tenant(), &run).await.unwrap();
        run.key_scopes = None;
        runs.save_for_tenant(&tenant(), &run).await.unwrap();
        let read = runs
            .find_by_id_for_tenant(&tenant(), run.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(read.key_scopes, scopes);
    }
    db.drop().await;
}

/// A schedule a key made keeps the key's scopes; a person's change leaves
/// them, and a key's change narrows them, a person's schedule among them.
#[tokio::test]
async fn a_schedules_key_scopes_are_kept_and_only_narrowed() {
    let owner = UserIdentity {
        sub: "u-owner".to_string(),
        realm_slug: "zaru-consumer".to_string(),
        email: None,
        email_verified: false,
        name: None,
        identity_kind: IdentityKind::ConsumerUser {
            zaru_tier: ZaruTier::Pro,
            tenant_id: tenant(),
        },
    };
    let now = Utc::now();
    let made = |key_scopes: Option<Vec<String>>| {
        let mut draft: aegis_orchestrator_core::domain::schedule::ScheduleDraft =
            serde_json::from_value(json!({
                "name": "nightly",
                "target_kind": "agent",
                "target": "worker",
                "at": (now + chrono::Duration::days(1)).to_rfc3339(),
                "key_scopes": ["agent:deploy"],
            }))
            .unwrap();
        assert_eq!(draft.key_scopes, None, "a request body names no scopes");
        draft.key_scopes = key_scopes;
        Schedule::create(draft, &owner, tenant(), now).unwrap()
    };
    let patch = |key_scopes: Option<Vec<String>>| {
        let mut patch: aegis_orchestrator_core::domain::schedule::SchedulePatch =
            serde_json::from_value(json!({ "name": "hourly" })).unwrap();
        patch.key_scopes = key_scopes;
        patch
    };

    let mut by_key = made(held(&["agent:execute", "workflow:run"]));
    by_key.apply(patch(None), &owner, now).unwrap();
    assert_eq!(by_key.key_scopes, held(&["agent:execute", "workflow:run"]));
    by_key
        .apply(patch(held(&["agent:execute", "agent:deploy"])), &owner, now)
        .unwrap();
    assert_eq!(by_key.key_scopes, held(&["agent:execute"]));

    let mut by_person = made(None);
    assert_eq!(by_person.key_scopes, None);
    by_person
        .apply(patch(held(&["agent:execute"])), &owner, now)
        .unwrap();
    assert_eq!(by_person.key_scopes, held(&["agent:execute"]));

    let Some(db) = Db::new().await else { return };
    let schedules = PostgresScheduleRepository::new(db.pool.clone());
    schedules.insert(&by_key).await.unwrap();
    let read = schedules.get(by_key.id).await.unwrap().unwrap();
    assert_eq!(read.key_scopes, held(&["agent:execute"]));
    by_key.key_scopes = held(&[]);
    schedules.update(&by_key).await.unwrap();
    let read = schedules.get(by_key.id).await.unwrap().unwrap();
    assert_eq!(read.key_scopes, held(&[]));
    db.drop().await;
}

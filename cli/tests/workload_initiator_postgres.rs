// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The workload that started a run, and the starter's kind on a workflow
//! run (AEGIS ADR-164 W9; migration 095), against a real PostgreSQL, with
//! the migrations this binary ships.
//!
//! CI starts a PostgreSQL and sets `AEGIS_TEST_POSTGRES_URL` to a database a
//! superuser can connect to. Each test creates its own database there and
//! drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere the tests say they were skipped and pass.
//!
//! They cover: migration 095's columns are nullable and run again change
//! nothing; a workflow run's kind and workload round-trip through every read
//! and a later save carrying none leaves them; a row with neither reads with
//! neither; an execution's workload round-trips; a SEAL session's workload
//! round-trips through its body, and a body without one reads none.

use aegis_orchestrator::daemon::migrations::apply_migrations;
use aegis_orchestrator_core::domain::agent::AgentId;
use aegis_orchestrator_core::domain::execution::{
    Execution, ExecutionId, ExecutionInput, ExecutionStatus,
};
use aegis_orchestrator_core::domain::iam::{AegisRole, IdentityKind};
use aegis_orchestrator_core::domain::repository::{
    ExecutionRepository, WorkflowExecutionRepository,
};
use aegis_orchestrator_core::domain::seal_session::{SealSession, SealStartAttestation};
use aegis_orchestrator_core::domain::seal_session_repository::SealSessionRepository;
use aegis_orchestrator_core::domain::security_context::{SecurityContext, SecurityContextMetadata};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::{
    Blackboard, StateName, WorkflowExecution, WorkflowId,
};
use aegis_orchestrator_core::domain::workload_identity_exchange::{
    MachineTokenBinding, WorkloadInitiator,
};
use aegis_orchestrator_core::infrastructure::repositories::postgres_execution::PostgresExecutionRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_workflow_execution::PostgresWorkflowExecutionRepository;
use aegis_orchestrator_core::infrastructure::seal::session_repository::PostgresSealSessionRepository;
use chrono::Utc;
use serde_json::json;
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use sqlx::Row;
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

fn initiator() -> WorkloadInitiator {
    WorkloadInitiator {
        binding: MachineTokenBinding {
            id: Uuid::new_v4(),
            revision: 3,
        },
        issuer: Uuid::new_v4(),
        src: json!({ "repository": "acme/app", "ref": "refs/heads/main",
                     "sha": "0123abcd", "run_url": "https://github.com/acme/app/actions/runs/42" }),
    }
}

fn workload_kind(initiator: &WorkloadInitiator) -> IdentityKind {
    IdentityKind::Workload {
        tenant_id: tenant(),
        binding: initiator.binding.id,
        issuer: initiator.issuer,
    }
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

fn workflow_run(
    workflow: Uuid,
    starter: Option<&str>,
    kind: Option<IdentityKind>,
    workload: Option<WorkloadInitiator>,
) -> WorkflowExecution {
    let now = Utc::now();
    WorkflowExecution {
        key_scopes: None,
        initiating_identity_kind: kind,
        parent_execution_id: None,
        running_states: Vec::new(),
        edge_id: None,
        workload_initiator: workload,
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
        initiating_user_sub: starter.map(str::to_string),
        security_context_name: "aegis-system-operator".to_string(),
    }
}

/// Migration 095 adds three nullable columns, and run again changes nothing.
#[tokio::test]
async fn migration_095_adds_nullable_columns_and_run_again_changes_nothing() {
    let Some(db) = Db::new().await else { return };
    let columns = || async {
        sqlx::query(
            "SELECT table_name, column_name, data_type, is_nullable FROM information_schema.columns \
              WHERE (table_name, column_name) IN ( \
                ('tool_approval_requests', 'workload_initiator'), \
                ('workflow_executions', 'workload_initiator'), \
                ('executions', 'workload_initiator')) \
              ORDER BY table_name, column_name",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap()
        .into_iter()
        .map(|row| {
            (
                row.get::<String, _>("table_name"),
                row.get::<String, _>("column_name"),
                row.get::<String, _>("data_type"),
                row.get::<String, _>("is_nullable"),
            )
        })
        .collect::<Vec<_>>()
    };
    let before = columns().await;
    assert_eq!(before.len(), 3, "{before:?}");
    assert!(
        before.iter().all(|(_, _, t, n)| t == "jsonb" && n == "YES"),
        "{before:?}"
    );
    let no_kind_on_executions: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM information_schema.columns \
          WHERE table_name = 'executions' AND column_name = 'initiating_user_kind' \
            AND data_type = 'jsonb'",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        no_kind_on_executions, 1,
        "migration 094's column, unchanged"
    );

    let repo = PostgresWorkflowExecutionRepository::new(db.pool.clone());
    let workload = initiator();
    let run = workflow_run(
        insert_workflow(&db.pool).await,
        Some("wi:aegis-system:x"),
        Some(workload_kind(&workload)),
        Some(workload.clone()),
    );
    repo.save_for_tenant(&tenant(), &run).await.unwrap();
    let migration = MIGRATOR
        .iter()
        .find(|m| m.version == 95)
        .expect("migration 095 ships");
    sqlx::raw_sql(&migration.sql)
        .execute(&db.pool)
        .await
        .expect("migration 095 run again");
    assert_eq!(columns().await, before);
    let read = repo
        .find_by_id_for_tenant(&tenant(), run.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read.workload_initiator, Some(workload));
    db.drop().await;
}

/// A workflow run's kind and workload round-trip through every read, and
/// a later save carrying neither (a transition) leaves them; a run with
/// neither reads with neither, its person as before.
#[tokio::test]
async fn a_workflow_runs_kind_and_workload_round_trip_and_survive_a_transition() {
    let Some(db) = Db::new().await else { return };
    let repo = PostgresWorkflowExecutionRepository::new(db.pool.clone());
    let workflow = insert_workflow(&db.pool).await;
    let workload = initiator();
    let mut run = workflow_run(
        workflow,
        Some("wi:aegis-system:x"),
        Some(workload_kind(&workload)),
        Some(workload.clone()),
    );
    repo.save_for_tenant(&tenant(), &run).await.unwrap();

    let operator = IdentityKind::Operator {
        aegis_role: AegisRole::Operator,
    };
    let operators = workflow_run(workflow, Some("u-operator"), Some(operator.clone()), None);
    repo.save_for_tenant(&tenant(), &operators).await.unwrap();
    let persons = workflow_run(workflow, Some("u-person"), None, None);
    repo.save_for_tenant(&tenant(), &persons).await.unwrap();

    let check = |found: &WorkflowExecution| {
        if found.id == run.id {
            assert_eq!(
                found.initiating_identity_kind,
                Some(workload_kind(&workload))
            );
            assert_eq!(found.workload_initiator.as_ref(), Some(&workload));
        } else if found.id == operators.id {
            assert_eq!(found.initiating_identity_kind, Some(operator.clone()));
            assert_eq!(found.workload_initiator, None);
        } else if found.id == persons.id {
            assert_eq!(found.initiating_identity_kind, None);
            assert_eq!(found.workload_initiator, None);
            assert_eq!(found.initiating_user_sub.as_deref(), Some("u-person"));
        }
    };
    for id in [run.id, operators.id, persons.id] {
        check(
            &repo
                .find_by_id_for_tenant(&tenant(), id)
                .await
                .unwrap()
                .unwrap(),
        );
    }
    let listed = repo
        .list_paginated_for_tenant(&tenant(), 10, 0)
        .await
        .unwrap();
    assert_eq!(listed.len(), 3);
    listed.iter().for_each(check);
    let by_workflow = repo
        .find_by_workflow_for_tenant(&tenant(), WorkflowId(workflow), 10, 0)
        .await
        .unwrap();
    assert_eq!(by_workflow.len(), 3);
    by_workflow.iter().for_each(check);
    repo.list_paginated_all(10, 0)
        .await
        .unwrap()
        .iter()
        .for_each(check);

    run.initiating_identity_kind = None;
    run.workload_initiator = None;
    run.status = ExecutionStatus::Completed;
    repo.save_for_tenant(&tenant(), &run).await.unwrap();
    let read = repo
        .find_by_id_for_tenant(&tenant(), run.id)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(read.status, ExecutionStatus::Completed));
    assert_eq!(
        read.initiating_identity_kind,
        Some(workload_kind(&workload))
    );
    assert_eq!(read.workload_initiator, Some(workload));
    db.drop().await;
}

/// Migration 101 adds one nullable column, and run again changes nothing; a
/// run's SEAL start round-trips through every read, a later save (a
/// transition) never changes it, and a run no envelope started reads with
/// none.
#[tokio::test]
async fn migration_101_keeps_a_runs_seal_start_through_every_read() {
    let Some(db) = Db::new().await else { return };
    let column = || async {
        sqlx::query(
            "SELECT data_type, is_nullable FROM information_schema.columns \
              WHERE table_name = 'workflow_executions' AND column_name = 'seal_attestation'",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap()
        .into_iter()
        .map(|row| {
            (
                row.get::<String, _>("data_type"),
                row.get::<String, _>("is_nullable"),
            )
        })
        .collect::<Vec<_>>()
    };
    let before = column().await;
    assert_eq!(before, vec![("jsonb".to_string(), "YES".to_string())]);

    let repo = PostgresWorkflowExecutionRepository::new(db.pool.clone());
    let workflow = insert_workflow(&db.pool).await;
    let workload = initiator();
    let seal = SealStartAttestation {
        session_id: Uuid::new_v4().to_string(),
        envelope_digest: "ab".repeat(32),
    };
    let mut sealed = workflow_run(
        workflow,
        Some("wi:aegis-system:x"),
        Some(workload_kind(&workload)),
        Some(workload),
    );
    sealed.seal_attestation = Some(seal.clone());
    repo.save_for_tenant(&tenant(), &sealed).await.unwrap();
    let unsealed = workflow_run(workflow, Some("u-person"), None, None);
    repo.save_for_tenant(&tenant(), &unsealed).await.unwrap();

    let migration = MIGRATOR
        .iter()
        .find(|m| m.version == 101)
        .expect("migration 101 ships");
    sqlx::raw_sql(&migration.sql)
        .execute(&db.pool)
        .await
        .expect("migration 101 run again");
    assert_eq!(column().await, before);

    let check = |found: &WorkflowExecution| {
        if found.id == sealed.id {
            assert_eq!(found.seal_attestation.as_ref(), Some(&seal));
        } else if found.id == unsealed.id {
            assert_eq!(found.seal_attestation, None);
        }
    };
    for id in [sealed.id, unsealed.id] {
        check(
            &repo
                .find_by_id_for_tenant(&tenant(), id)
                .await
                .unwrap()
                .unwrap(),
        );
    }
    let listed = repo
        .list_paginated_for_tenant(&tenant(), 10, 0)
        .await
        .unwrap();
    assert_eq!(listed.len(), 2);
    listed.iter().for_each(check);
    repo.find_by_workflow_for_tenant(&tenant(), WorkflowId(workflow), 10, 0)
        .await
        .unwrap()
        .iter()
        .for_each(check);
    repo.list_paginated_all(10, 0)
        .await
        .unwrap()
        .iter()
        .for_each(check);

    sealed.seal_attestation = None;
    sealed.status = ExecutionStatus::Completed;
    repo.save_for_tenant(&tenant(), &sealed).await.unwrap();
    let mut other = seal.clone();
    other.session_id = "another-session".to_string();
    let mut resealed = sealed.clone();
    resealed.seal_attestation = Some(other);
    repo.save_for_tenant(&tenant(), &resealed).await.unwrap();
    let read = repo
        .find_by_id_for_tenant(&tenant(), sealed.id)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(read.status, ExecutionStatus::Completed));
    assert_eq!(read.seal_attestation, Some(seal));
    db.drop().await;
}

async fn insert_agent(pool: &PgPool) -> AgentId {
    let id = AgentId::new();
    sqlx::query(
        "INSERT INTO agents (id, tenant_id, name, manifest_yaml, manifest_json, runtime, security_policy) \
         VALUES ($1, $2, $3, '', '{}'::jsonb, 'python:3.11', '{}'::jsonb)",
    )
    .bind(id.0)
    .bind(TENANT)
    .bind(format!("workload-agent-{}", &id.0.simple().to_string()[..8]))
    .execute(pool)
    .await
    .expect("insert an agent");
    id
}

/// An execution's workload round-trips, by tenant and unscoped; one with
/// none reads none.
#[tokio::test]
async fn an_executions_workload_round_trips_and_a_row_without_one_reads_none() {
    let Some(db) = Db::new().await else { return };
    let repo = PostgresExecutionRepository::new(db.pool.clone());
    let workload = initiator();
    let run_of = |agent_id: AgentId, workload: Option<WorkloadInitiator>| {
        let mut e = Execution::new(
            agent_id,
            ExecutionInput {
                intent: Some("deploy".to_string()),
                input: json!({}),
                workspace_volume_id: None,
                workspace_volume_mount_path: None,
                workspace_remote_path: None,
                workflow_execution_id: None,
                attachments: Vec::new(),
            },
            3,
            "zaru-pro".to_string(),
        );
        e.tenant_id = tenant();
        e.initiating_user_sub = Some("wi:aegis-system:x".to_string());
        e.workload_initiator = workload;
        e
    };
    let recorded = run_of(insert_agent(&db.pool).await, Some(workload.clone()));
    repo.save_for_tenant(&tenant(), &recorded).await.unwrap();
    let read = repo
        .find_by_id_for_tenant(&tenant(), recorded.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read.workload_initiator.as_ref(), Some(&workload));
    let unscoped = repo
        .find_by_id_unscoped(recorded.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unscoped.workload_initiator, Some(workload));

    let unrecorded = run_of(insert_agent(&db.pool).await, None);
    repo.save_for_tenant(&tenant(), &unrecorded).await.unwrap();
    let read = repo
        .find_by_id_for_tenant(&tenant(), unrecorded.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read.workload_initiator, None);
    db.drop().await;
}

fn session(workload: Option<WorkloadInitiator>) -> SealSession {
    let session = SealSession::new(
        AgentId::new(),
        ExecutionId::new(),
        vec![1, 2, 3],
        format!("token-{}", Uuid::new_v4()),
        SecurityContext {
            name: "zaru-pro".to_string(),
            description: "pro".to_string(),
            capabilities: vec![],
            deny_list: vec![],
            metadata: SecurityContextMetadata {
                created_at: Utc::now(),
                updated_at: Utc::now(),
                version: 1,
            },
        },
        tenant(),
    )
    .with_principal_metadata(None, Some("wi:aegis-system:x".to_string()), None, None);
    match workload {
        Some(workload) => session.with_workload(workload),
        None => session,
    }
}

/// A workload's SEAL session keeps its workload in its body; a body
/// without one reads none.
#[tokio::test]
async fn a_sessions_workload_round_trips_and_a_body_without_one_reads_none() {
    let Some(db) = Db::new().await else { return };
    let repo = PostgresSealSessionRepository::new(db.pool.clone());
    let workload = initiator();
    let recorded = session(Some(workload.clone()));
    let id = recorded.id;
    repo.save(recorded).await.unwrap();
    let read = repo.find_by_id(&id).await.unwrap().expect("stored");
    assert_eq!(read.workload, Some(workload));

    let earlier = session(None);
    let id = earlier.id;
    repo.save(earlier).await.unwrap();
    sqlx::query("UPDATE seal_sessions SET body = body - 'workload' WHERE id = $1")
        .bind(id.0)
        .execute(&db.pool)
        .await
        .unwrap();
    let read = repo.find_by_id(&id).await.unwrap().expect("stored");
    assert_eq!(read.workload, None);
    db.drop().await;
}

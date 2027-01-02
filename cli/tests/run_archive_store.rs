// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Archiving a run (migration 228) against a real PostgreSQL, with the
//! migrations this binary ships.
//!
//! CI starts a PostgreSQL and sets `AEGIS_TEST_POSTGRES_URL` to a database a
//! superuser can connect to. Each test creates its own database there and
//! drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere the tests say they were skipped and pass.
//!
//! They cover, for an agent's run and a workflow's: one that has not ended
//! stays as it is; one that has leaves every list and stays readable by its
//! id; the archived runs are listed by who started them too; each change
//! writes one line of the audit log, and a repeated one none;
//! another tenant's run is not found. The migration itself does not wait long
//! for a table in use.

use aegis_orchestrator::daemon::migrations::{apply_migrations, MIGRATOR};
use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::repository::{
    ExecutionRepository, ExecutionsOf, WorkflowExecutionRepository, WorkflowRunsOf,
};
use aegis_orchestrator_core::domain::run_archive::{
    ArchiveChange, RunArchive, RunKind, SetArchived,
};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::repositories::postgres_execution::PostgresExecutionRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_run_archive::PostgresRunArchive;
use aegis_orchestrator_core::infrastructure::repositories::postgres_workflow_execution::PostgresWorkflowExecutionRepository;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use uuid::Uuid;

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
        let name = format!("aegis_runarchive_{}", Uuid::new_v4().simple());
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

    /// A run of `ada`, with no agent or workflow of its own.
    async fn run(&self, kind: RunKind, status: &str) -> Uuid {
        let id = Uuid::new_v4();
        let insert = match kind {
            RunKind::Agent => {
                "INSERT INTO executions (id, tenant_id, agent_id, input, status, \
                 security_context_name, initiating_user_sub) \
                 VALUES ($1, $2, $3, '{\"input\": {}}'::jsonb, $4, 'zaru-free', 'ada')"
            }
            RunKind::Workflow => {
                "INSERT INTO workflow_executions (id, tenant_id, workflow_id, input_params, \
                 status, temporal_workflow_id, temporal_run_id, security_context_name, \
                 initiating_user_sub) \
                 VALUES ($1, $2, $3, '{}'::jsonb, $4, 'w', 'r', 'zaru-free', 'ada')"
            }
        };
        let mut tx = self.pool.begin().await.unwrap();
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query(insert)
            .bind(id)
            .bind(TENANT)
            .bind(Uuid::new_v4())
            .bind(status)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        id
    }

    /// The runs the lists show. Each list shows the same ones: every run here
    /// is `ada`'s and of one tenant.
    async fn listed(&self, kind: RunKind) -> Vec<Uuid> {
        let mut lists: Vec<Vec<Uuid>> = Vec::new();
        match kind {
            RunKind::Agent => {
                let repo = PostgresExecutionRepository::new(self.pool.clone());
                for runs in [
                    repo.find_recent_for_tenant(&tenant(), 20, 0).await,
                    repo.find_started_by_for_tenant(&tenant(), "ada", None, &[], 20, 0)
                        .await,
                    repo.list_recent_all_paginated(20, 0).await,
                ] {
                    lists.push(runs.unwrap().iter().map(|run| run.id.0).collect());
                }
                for of in [
                    ExecutionsOf::EveryTenant,
                    ExecutionsOf::Tenant(tenant()),
                    ExecutionsOf::StartedBy {
                        tenant: tenant(),
                        person: "ada".to_string(),
                        agent: None,
                        workflows: Vec::new(),
                    },
                ] {
                    let rows = repo.list_rows(&of, false, 20, 0).await.unwrap();
                    lists.push(rows.iter().map(|row| row.id.0).collect());
                }
            }
            RunKind::Workflow => {
                let repo = PostgresWorkflowExecutionRepository::new(self.pool.clone());
                for runs in [
                    repo.list_paginated_for_tenant(&tenant(), 20, 0).await,
                    repo.list_paginated_all(20, 0).await,
                ] {
                    lists.push(runs.unwrap().iter().map(|run| run.id.0).collect());
                }
                for of in [
                    WorkflowRunsOf::EveryTenant,
                    WorkflowRunsOf::Tenant(tenant()),
                ] {
                    let rows = repo.list_rows(&of, false, 20, 0).await.unwrap();
                    lists.push(rows.iter().map(|row| row.id.0).collect());
                }
            }
        }
        for list in &mut lists {
            list.sort();
        }
        for list in &lists[1..] {
            assert_eq!(list, &lists[0], "{kind:?}: {lists:?}");
        }
        lists.swap_remove(0)
    }

    /// Whether the run is still read by its id.
    async fn readable(&self, kind: RunKind, id: Uuid) -> bool {
        match kind {
            RunKind::Agent => PostgresExecutionRepository::new(self.pool.clone())
                .find_by_id_for_tenant(&tenant(), ExecutionId(id))
                .await
                .unwrap()
                .is_some(),
            RunKind::Workflow => PostgresWorkflowExecutionRepository::new(self.pool.clone())
                .find_by_id_for_tenant(&tenant(), ExecutionId(id))
                .await
                .unwrap()
                .is_some(),
        }
    }

    /// Who did what to the run, in the audit log, oldest first.
    async fn audited(&self, id: Uuid) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT actor_id, action FROM admin_audit_log \
             WHERE target_resource LIKE '%' || $1 ORDER BY created_at",
        )
        .bind(id.to_string())
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }
}

fn tenant() -> TenantId {
    TenantId::new(TENANT).unwrap()
}

fn change(tenant_id: TenantId, kind: RunKind, id: Uuid, archive: bool) -> ArchiveChange {
    ArchiveChange {
        tenant_id,
        kind,
        id,
        archive,
        by: "ada".to_string(),
        at: chrono::Utc::now(),
    }
}

#[tokio::test]
async fn an_ended_run_leaves_the_lists_stays_readable_and_every_change_is_audited() {
    let Some(db) = Db::new().await else { return };
    let runs = PostgresRunArchive::new(db.pool.clone());
    for kind in [RunKind::Agent, RunKind::Workflow] {
        let id = db.run(kind, "completed").await;
        assert_eq!(db.listed(kind).await, [id], "{kind:?}");
        let found = runs.find(&tenant(), kind, id).await.unwrap().unwrap();
        assert_eq!(found.started_by.as_deref(), Some("ada"));

        let archive = change(tenant(), kind, id, true);
        assert_eq!(runs.set(&archive).await.unwrap(), SetArchived::Done);
        assert_eq!(runs.set(&archive).await.unwrap(), SetArchived::Already);
        assert!(db.listed(kind).await.is_empty(), "{kind:?}");
        assert!(db.readable(kind, id).await, "{kind:?}");
        for (started_by, shown) in [(Some("ada"), 1), (Some("bob"), 0)] {
            let of_one = runs.list(&tenant(), kind, started_by, 20, 0).await.unwrap();
            assert_eq!(of_one.len(), shown, "{kind:?} {started_by:?}");
        }
        let archived = runs.list(&tenant(), kind, None, 20, 0).await.unwrap();
        assert_eq!(archived.len(), 1, "{kind:?}");
        assert_eq!(archived[0].execution_id, id);
        assert_eq!(archived[0].archived_by.as_deref(), Some("ada"));

        let back = change(tenant(), kind, id, false);
        assert_eq!(runs.set(&back).await.unwrap(), SetArchived::Done);
        assert_eq!(runs.set(&back).await.unwrap(), SetArchived::Already);
        assert_eq!(db.listed(kind).await, [id], "{kind:?}");
        let line = |action: &str| ("ada".to_string(), action.to_string());
        assert_eq!(
            db.audited(id).await,
            [line("run.archive"), line("run.unarchive")],
            "{kind:?}"
        );
    }
    db.drop().await;
}

/// Every request for a table waits behind a migration that waits for it.
#[tokio::test]
async fn the_migration_gives_up_soon_on_a_table_in_use_and_lifts_its_limit() {
    let Some(db) = Db::new().await else { return };
    let migration = MIGRATOR
        .iter()
        .find(|m| m.version == 228)
        .expect("migration 228 ships");
    let mut reader = db.pool.begin().await.unwrap();
    sqlx::query("SELECT count(*) FROM workflow_executions")
        .execute(&mut *reader)
        .await
        .unwrap();
    let mut tx = db.pool.begin().await.unwrap();
    let applied = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        sqlx::raw_sql(&migration.sql).execute(&mut *tx),
    )
    .await
    .expect("the migration still waits for the table");
    let refused = applied.expect_err("the table is in use");
    let code = refused.as_database_error().and_then(|e| e.code());
    assert_eq!(code.as_deref(), Some("55P03"), "{refused}");
    tx.rollback().await.unwrap();
    reader.rollback().await.unwrap();

    // All migrations share one transaction: a later one is not held to it.
    let mut tx = db.pool.begin().await.unwrap();
    sqlx::raw_sql(&migration.sql)
        .execute(&mut *tx)
        .await
        .expect("it applies once the table is free");
    let limit: String = sqlx::query_scalar("SHOW lock_timeout")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(limit, "0");
    tx.rollback().await.unwrap();
    db.drop().await;
}

#[tokio::test]
async fn a_run_that_has_not_ended_or_is_another_tenants_stays_as_it_is() {
    let Some(db) = Db::new().await else { return };
    let runs = PostgresRunArchive::new(db.pool.clone());
    let elsewhere = TenantId::new("another-tenant").unwrap();
    for kind in [RunKind::Agent, RunKind::Workflow] {
        for status in ["pending", "running"] {
            let id = db.run(kind, status).await;
            let archive = change(tenant(), kind, id, true);
            assert_eq!(runs.set(&archive).await.unwrap(), SetArchived::NotEnded);
            assert!(db.listed(kind).await.contains(&id), "{kind:?} {status}");
            assert!(db.audited(id).await.is_empty(), "{kind:?} {status}");
        }
        let id = db.run(kind, "failed").await;
        let archive = change(elsewhere.clone(), kind, id, true);
        assert_eq!(runs.set(&archive).await.unwrap(), SetArchived::NotFound);
        assert!(runs.find(&elsewhere, kind, id).await.unwrap().is_none());
        assert!(db.audited(id).await.is_empty(), "{kind:?}");
    }
    db.drop().await;
}

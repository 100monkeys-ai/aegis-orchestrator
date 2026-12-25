// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What the schema itself does on a delete and on an update (ADR-025),
//! against a real PostgreSQL with the migrations this binary ships.
//!
//! CI starts a PostgreSQL and sets `AEGIS_TEST_POSTGRES_URL` to a database a
//! superuser can connect to. Each test creates its own database there and
//! drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere the tests say they were skipped and pass.
//!
//! They cover: deleting an agent deletes its executions; deleting a workflow
//! deletes its workflow executions; an execution outlives its workflow
//! execution and its parent execution, its link set to NULL; and `updated_at`
//! of an agent and of a workflow moves on an update that does not name it.
//! Every statement here is plain SQL, so no application code takes part.

use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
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

struct TestDb {
    server: PgPool,
    name: String,
    pool: PgPool,
}

impl TestDb {
    async fn create() -> Option<Self> {
        let url = postgres_url()?;
        let server = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("connect to the test PostgreSQL");
        let name = format!("aegis_schema_rules_{}", Uuid::new_v4().simple());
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
        MIGRATOR.run(&pool).await.expect("apply every migration");
        Some(Self { server, name, pool })
    }

    async fn remove(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP DATABASE {} WITH (FORCE)", self.name))
            .execute(&self.server)
            .await
            .expect("drop the test database");
    }

    async fn agent(&self, name: &str) -> Uuid {
        sqlx::query_scalar(
            "INSERT INTO agents (tenant_id, name, manifest_yaml, manifest_json, runtime, \
             security_policy) VALUES ($1, $2, 'kind: Agent', '{}', 'python:3.12', '{}') \
             RETURNING id",
        )
        .bind(TENANT)
        .bind(name)
        .fetch_one(&self.pool)
        .await
        .expect("insert an agent")
    }

    async fn workflow(&self, name: &str) -> Uuid {
        sqlx::query_scalar(
            "INSERT INTO workflows (tenant_id, name, version, yaml_source, domain_json, \
             temporal_def_json) VALUES ($1, $2, '1.0.0', 'kind: Workflow', '{}', '{}') \
             RETURNING id",
        )
        .bind(TENANT)
        .bind(name)
        .fetch_one(&self.pool)
        .await
        .expect("insert a workflow")
    }

    async fn workflow_execution(&self, workflow: Uuid) -> Uuid {
        sqlx::query_scalar(
            "INSERT INTO workflow_executions (tenant_id, workflow_id, temporal_workflow_id, \
             temporal_run_id) VALUES ($1, $2, 'temporal-workflow', 'temporal-run') RETURNING id",
        )
        .bind(TENANT)
        .bind(workflow)
        .fetch_one(&self.pool)
        .await
        .expect("insert a workflow execution")
    }

    async fn execution(
        &self,
        agent: Uuid,
        workflow_execution: Option<Uuid>,
        parent: Option<Uuid>,
    ) -> Uuid {
        sqlx::query_scalar(
            "INSERT INTO executions (tenant_id, agent_id, workflow_execution_id, \
             parent_execution_id, input, security_context_name) \
             VALUES ($1, $2, $3, $4, '{}', 'aegis-system-operator') RETURNING id",
        )
        .bind(TENANT)
        .bind(agent)
        .bind(workflow_execution)
        .bind(parent)
        .fetch_one(&self.pool)
        .await
        .expect("insert an execution")
    }

    /// How many rows of `table` have the id `id`.
    async fn rows(&self, table: &str, id: Uuid) -> i64 {
        sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table} WHERE id = $1"))
            .bind(id)
            .fetch_one(&self.pool)
            .await
            .expect("count the rows")
    }

    async fn delete(&self, table: &str, id: Uuid) {
        let deleted = sqlx::query(&format!("DELETE FROM {table} WHERE id = $1"))
            .bind(id)
            .execute(&self.pool)
            .await
            .expect("delete the row")
            .rows_affected();
        assert_eq!(deleted, 1, "one row of {table} is deleted");
    }

    /// The execution's link in `column`, read back from its row.
    async fn link(&self, column: &str, execution: Uuid) -> Option<Uuid> {
        sqlx::query_scalar(&format!("SELECT {column} FROM executions WHERE id = $1"))
            .bind(execution)
            .fetch_one(&self.pool)
            .await
            .expect("the execution is still there")
    }

    /// Set the row's description alone, in a later transaction than its
    /// insert, and answer whether `updated_at` moved past what it was.
    async fn update_moves_updated_at(&self, table: &str, id: Uuid) -> bool {
        let before: chrono::DateTime<chrono::Utc> =
            sqlx::query_scalar(&format!("SELECT updated_at FROM {table} WHERE id = $1"))
                .bind(id)
                .fetch_one(&self.pool)
                .await
                .expect("read updated_at");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        sqlx::query(&format!(
            "UPDATE {table} SET description = 'changed' WHERE id = $1"
        ))
        .bind(id)
        .execute(&self.pool)
        .await
        .expect("update the row");
        let after: chrono::DateTime<chrono::Utc> =
            sqlx::query_scalar(&format!("SELECT updated_at FROM {table} WHERE id = $1"))
                .bind(id)
                .fetch_one(&self.pool)
                .await
                .expect("read updated_at again");
        after > before
    }
}

#[tokio::test]
async fn deleting_an_agent_deletes_its_executions_and_no_other() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let agent = db.agent("deleted-agent").await;
    let other = db.agent("kept-agent").await;
    let its_execution = db.execution(agent, None, None).await;
    let other_execution = db.execution(other, None, None).await;

    db.delete("agents", agent).await;

    assert_eq!(db.rows("executions", its_execution).await, 0);
    assert_eq!(db.rows("executions", other_execution).await, 1);
    db.remove().await;
}

#[tokio::test]
async fn deleting_a_workflow_deletes_its_runs_and_unlinks_their_executions() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let workflow = db.workflow("deleted-workflow").await;
    let other = db.workflow("kept-workflow").await;
    let its_run = db.workflow_execution(workflow).await;
    let other_run = db.workflow_execution(other).await;
    let agent = db.agent("worker-agent").await;
    let execution = db.execution(agent, Some(its_run), None).await;
    assert_eq!(
        db.link("workflow_execution_id", execution).await,
        Some(its_run)
    );

    db.delete("workflows", workflow).await;

    assert_eq!(db.rows("workflow_executions", its_run).await, 0);
    assert_eq!(db.rows("workflow_executions", other_run).await, 1);
    assert_eq!(db.link("workflow_execution_id", execution).await, None);
    db.remove().await;
}

#[tokio::test]
async fn an_execution_outlives_its_parent_with_no_parent_link() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let agent = db.agent("parent-agent").await;
    let parent = db.execution(agent, None, None).await;
    let child = db.execution(agent, None, Some(parent)).await;
    assert_eq!(db.link("parent_execution_id", child).await, Some(parent));

    db.delete("executions", parent).await;

    assert_eq!(db.link("parent_execution_id", child).await, None);
    db.remove().await;
}

#[tokio::test]
async fn updated_at_moves_on_an_update_that_does_not_name_it() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let agent = db.agent("updated-agent").await;
    let workflow = db.workflow("updated-workflow").await;

    assert!(db.update_moves_updated_at("agents", agent).await);
    assert!(db.update_moves_updated_at("workflows", workflow).await);
    db.remove().await;
}

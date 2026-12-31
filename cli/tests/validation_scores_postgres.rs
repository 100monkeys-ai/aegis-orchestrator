// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The score and confidence of every validator, read back from a finished
//! execution in a real PostgreSQL with the migrations this binary ships
//! (ADR-017, clause 3; aegis-architecture ITEM-57).
//!
//! CI starts a PostgreSQL and sets `AEGIS_TEST_POSTGRES_URL` to a database a
//! superuser can connect to. Each test creates its own database there and
//! drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere the tests say they were skipped and pass.

use aegis_orchestrator::daemon::migrations::apply_migrations;
use aegis_orchestrator_core::domain::agent::AgentId;
use aegis_orchestrator_core::domain::execution::{Execution, ExecutionInput, ExecutionStatus};
use aegis_orchestrator_core::domain::repository::ExecutionRepository;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::validation::{
    GradientResult, GradientValidator, ValidationContext, ValidationPipeline, ValidatorEntry,
    ValidatorKind,
};
use aegis_orchestrator_core::infrastructure::repositories::postgres_execution::PostgresExecutionRepository;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use uuid::Uuid;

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
        let name = format!("aegis_scores_{}", Uuid::new_v4().simple());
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

async fn insert_tenant(pool: &PgPool, slug: &str) -> TenantId {
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ($1, $1, 'zaru-consumer', $1) ON CONFLICT DO NOTHING",
    )
    .bind(slug)
    .execute(pool)
    .await
    .expect("insert the tenant");
    TenantId::new(slug).unwrap()
}

async fn insert_agent(pool: &PgPool, tenant: &TenantId) -> AgentId {
    let id = AgentId::new();
    sqlx::query(
        "INSERT INTO agents (id, tenant_id, name, manifest_yaml, manifest_json, runtime, security_policy) \
         VALUES ($1, $2, $3, '', '{}'::jsonb, 'python:3.11', '{}'::jsonb)",
    )
    .bind(id.0)
    .bind(tenant.as_str())
    .bind(format!("scores-agent-{}", &id.0.simple().to_string()[..8]))
    .execute(pool)
    .await
    .expect("insert an agent");
    id
}

/// A validator that always answers the same score and confidence.
struct Fixed(f64, f64);

#[async_trait::async_trait]
impl GradientValidator for Fixed {
    async fn validate(&self, _ctx: &ValidationContext) -> anyhow::Result<GradientResult> {
        Ok(GradientResult {
            score: self.0,
            confidence: self.1,
            reasoning: "fixed".to_string(),
            signals: vec![],
            metadata: Default::default(),
        })
    }
}

fn entry(kind: ValidatorKind, score: f64, confidence: f64) -> ValidatorEntry {
    ValidatorEntry {
        kind,
        validator: Box::new(Fixed(score, confidence)),
        min_score: 0.7,
        min_confidence: 0.0,
    }
}

/// Store a run of `tenant` whose one try three validators scored, and end it.
async fn finished_run(
    pool: &PgPool,
    repo: &PostgresExecutionRepository,
    tenant: &TenantId,
) -> Execution {
    let agent = insert_agent(pool, tenant).await;
    let input = ExecutionInput {
        intent: Some("work".to_string()),
        input: serde_json::json!({}),
        workspace_volume_id: None,
        workspace_volume_mount_path: None,
        workspace_remote_path: None,
        workflow_execution_id: None,
        attachments: Vec::new(),
    };
    let mut run = Execution::new(agent, input, 3, "aegis-system-operator".to_string());
    run.tenant_id = tenant.clone();
    run.start();
    run.start_iteration("the first try".to_string())
        .expect("start an iteration");
    repo.save_for_tenant(tenant, &run).await.unwrap();

    let validated = ValidationPipeline::new(vec![
        entry(ValidatorKind::System, 0.85, 1.0),
        entry(ValidatorKind::Output, 1.0, 0.95),
        entry(ValidatorKind::Semantic, 0.75, 0.6),
    ])
    .validate(&ValidationContext {
        task: "work".to_string(),
        output: "done".to_string(),
        exit_code: 0,
        stderr: String::new(),
        worker_mounts: vec![],
        policy_violations: vec![],
        tool_trajectory: vec![],
    })
    .await
    .expect("the pipeline runs");
    assert!(validated.passed);
    run.store_validation_results(1, validated.results).unwrap();
    run.complete_iteration("done".to_string());
    run.complete();
    assert!(repo.end_for_tenant(tenant, &run).await.unwrap());
    run
}

/// The score and confidence of each validator of the run's first try.
async fn scores_read(
    repo: &PostgresExecutionRepository,
    tenant: &TenantId,
    run: &Execution,
) -> Vec<(f64, f64)> {
    let read = repo
        .find_by_id_for_tenant(tenant, run.id)
        .await
        .expect("the run is read")
        .expect("the run is there");
    assert_eq!(read.status, ExecutionStatus::Completed);
    let results = serde_json::to_value(&read.iterations()[0].validation_results).unwrap();
    results["gradients"]
        .as_array()
        .expect("the results hold a list of scores")
        .iter()
        .map(|g| {
            (
                g["score"].as_f64().unwrap(),
                g["confidence"].as_f64().unwrap(),
            )
        })
        .collect()
}

#[tokio::test]
async fn a_finished_run_is_read_with_the_score_and_confidence_of_every_validator() {
    let Some(db) = Db::new().await else { return };
    let repo = PostgresExecutionRepository::new(db.pool.clone());
    let tenant = insert_tenant(&db.pool, "scores-every").await;
    let run = finished_run(&db.pool, &repo, &tenant).await;
    assert_eq!(
        scores_read(&repo, &tenant, &run).await,
        vec![(0.85, 1.0), (1.0, 0.95), (0.75, 0.6)]
    );
    db.drop().await;
}

/// A run stored before every score was kept holds only the last one, under
/// `gradient`: it is read with that score.
#[tokio::test]
async fn a_run_stored_with_one_score_is_read_with_it() {
    let Some(db) = Db::new().await else { return };
    let repo = PostgresExecutionRepository::new(db.pool.clone());
    let tenant = insert_tenant(&db.pool, "scores-one").await;
    let run = finished_run(&db.pool, &repo, &tenant).await;
    sqlx::query(
        "UPDATE executions SET iterations = jsonb_set( \
             iterations #- '{0,validation_results,gradients}', \
             '{0,validation_results,gradient}', $2) \
         WHERE id = $1",
    )
    .bind(run.id.0)
    .bind(serde_json::json!({
        "score": 0.75,
        "confidence": 0.6,
        "reasoning": "fixed",
        "signals": [],
        "metadata": {},
    }))
    .execute(&db.pool)
    .await
    .unwrap();
    assert_eq!(scores_read(&repo, &tenant, &run).await, vec![(0.75, 0.6)]);
    db.drop().await;
}

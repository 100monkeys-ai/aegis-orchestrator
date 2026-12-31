// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The look through the stored schemas, on a real PostgreSQL with the
//! migrations this binary ships (`AEGIS_TEST_POSTGRES_URL`; without it the
//! tests say they were skipped, and in CI they fail).

use aegis_orchestrator_core::domain::agent::{Agent, AgentManifest, ValidatorSpec};
use aegis_orchestrator_core::domain::repository::{AgentRepository, WorkflowRepository};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::agent_manifest_parser::AgentManifestParser;
use aegis_orchestrator_core::infrastructure::repositories::postgres_agent::PostgresAgentRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_workflow::PostgresWorkflowRepository;
use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;
use serde_json::{json, Map, Value};
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use uuid::Uuid;

use super::migrations::apply_migrations;
use super::stored_schemas::{look_through, OverLimit, STEP};
use super::test_log_capture::capture;

/// A word of a customer's schema, which no log may hold.
const WORD: &str = "a_field_of_the_schema";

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
    tenant: TenantId,
}

impl Db {
    async fn new() -> Option<Self> {
        let url = postgres_url()?;
        let server = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("connect to the test PostgreSQL");
        let name = format!("aegis_schemas_{}", Uuid::new_v4().simple());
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
        let tenant = TenantId::new("schemas-kept").unwrap();
        sqlx::query(
            "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
             VALUES ($1, $1, 'zaru-consumer', $1)",
        )
        .bind(tenant.as_str())
        .execute(&pool)
        .await
        .expect("insert the tenant");
        Some(Self {
            server,
            name,
            pool,
            tenant,
        })
    }

    async fn drop(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP DATABASE {} WITH (FORCE)", self.name))
            .execute(&self.server)
            .await
            .expect("drop the test database");
    }

    async fn insert_workflow(&self, name: &str, status: &str, input_schema: Value) {
        sqlx::query(
            "INSERT INTO workflows (id, tenant_id, name, version, status, yaml_source, \
                                    domain_json, temporal_def_json) \
             VALUES ($1, $2, $3, '1.0.0', $4, 'x', $5, '{}')",
        )
        .bind(Uuid::new_v4())
        .bind(self.tenant.as_str())
        .bind(name)
        .bind(status)
        .bind(json!({ "metadata": { "name": name, "input_schema": input_schema } }))
        .execute(&self.pool)
        .await
        .expect("insert a workflow");
    }

    fn over(&self, kind: &'static str, name: &str, status: &str, place: &'static str) -> OverLimit {
        OverLimit {
            kind,
            tenant_id: self.tenant.as_str().to_string(),
            name: name.to_string(),
            version: "1.0.0".to_string(),
            status: status.to_string(),
            place,
        }
    }
}

fn small() -> Value {
    json!({ "type": "object", "properties": { WORD: { "pattern": "^[a-z]{1,8}$" } } })
}

/// More steps than a check may take: sixty patterns.
fn too_many_steps() -> Value {
    let properties: Map<String, Value> = (0..60)
        .map(|at| (format!("{WORD}_{at}"), json!({ "pattern": "^a$" })))
        .collect();
    json!({ "type": "object", "properties": properties })
}

/// One pattern that compiles to more than a pattern may: only a compile tells.
fn too_large_a_pattern() -> Value {
    json!({ "type": "object", "properties": { WORD: { "pattern": "^\\p{L}{100}$" } } })
}

/// One pattern that is accepted, and that a later limit refuses.
fn a_pattern_refused_later() -> Value {
    json!({ "type": "object", "properties": { WORD: { "pattern": "^(?!a)[a-z]+$" } } })
}

fn agent(name: &str) -> AgentManifest {
    AgentManifestParser::parse_yaml(&format!(
        r#"apiVersion: 100monkeys.ai/v1
kind: Agent
metadata:
  name: {name}
  version: "1.0.0"
spec:
  runtime:
    language: python
    version: "3.11"
  task:
    instruction: Read the input.
  execution:
    mode: iterative
    max_retries: 1
"#
    ))
    .expect("the test manifest parses")
}

const WORKFLOW: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: saved
  version: "1.0.0"
spec:
  initial_state: INSTALL
  states:
    INSTALL:
      kind: ContainerRun
      name: install
      image: "docker.io/library/node:24"
      command: ["npm", "ci"]
      transitions: []
"#;

#[tokio::test]
async fn a_stored_schema_over_a_limit_is_named_and_its_text_is_not_told() {
    let Some(db) = Db::new().await else { return };
    // More than are read at once, so the look goes on past the first part.
    for at in 0..45 {
        db.insert_workflow(&format!("small-{at}"), "active", small())
            .await;
    }
    db.insert_workflow("no-schema", "active", Value::Null).await;
    db.insert_workflow("steps", "archived", too_many_steps())
        .await;
    db.insert_workflow("pattern", "active", too_large_a_pattern())
        .await;
    db.insert_workflow("later", "active", a_pattern_refused_later())
        .await;
    // One as a registration stores it.
    let mut saved = WorkflowParser::parse_yaml(WORKFLOW).expect("the fixture parses");
    saved.metadata.input_schema = Some(too_many_steps());
    PostgresWorkflowRepository::new_with_pool(db.pool.clone())
        .save_for_tenant(&db.tenant, &saved)
        .await
        .expect("the workflow is saved");

    let agents = PostgresAgentRepository::new(db.pool.clone());
    let (mut input, mut output) = (agent("input"), agent("output"));
    input.spec.input_schema = Some(too_many_steps());
    output.spec.input_schema = Some(small());
    let execution = output.spec.execution.as_mut().expect("it has one");
    execution.validation = Some(vec![ValidatorSpec::JsonSchema {
        schema: too_many_steps(),
        min_score: 1.0,
    }]);
    for manifest in [input, output, agent("plain")] {
        let mut agent = Agent::new(manifest);
        agent.tenant_id = db.tenant.clone();
        agents
            .save_for_tenant(&db.tenant, &agent)
            .await
            .expect("the agent is saved");
    }
    sqlx::query(
        "INSERT INTO agents (id, tenant_id, name, manifest_yaml, manifest_json, runtime, \
                             security_policy) \
         VALUES ($1, $2, 'unreadable', '', '{}', 'python:3.11', '{}')",
    )
    .bind(Uuid::new_v4())
    .bind(db.tenant.as_str())
    .execute(&db.pool)
    .await
    .expect("insert an agent that does not read");

    let logs = capture();
    let looked = look_through(&db.pool).await.expect("the look ends");
    let logged = logs.text();
    drop(logs);
    let mut expected = vec![
        db.over("workflow", "steps", "archived", "metadata.input_schema"),
        db.over("workflow", "pattern", "active", "metadata.input_schema"),
        db.over("workflow", "saved", "active", "metadata.input_schema"),
        db.over("agent", "input", "active", "spec.input_schema"),
        db.over("agent", "output", "active", "spec.execution"),
    ];
    let later = db.over("workflow", "later", "active", "metadata.input_schema");
    db.drop().await;

    let mut looked = looked.expect("nobody else looks");
    expected.sort();
    looked.over.sort();
    assert_eq!(looked.over, expected);
    assert_eq!(looked.later, std::slice::from_ref(&later));
    assert_eq!(looked.manifests, 50 + 4);
    assert_eq!(looked.unread, 1);
    for over in expected.iter().chain([&later]) {
        let named = logged.lines().any(|line| {
            [&over.tenant_id, &over.name, over.place]
                .iter()
                .all(|part| line.contains(*part))
        });
        assert!(named, "{over:?} is not named in:\n{logged}");
    }
    assert!(logged.contains("5 over a limit"), "{logged}");
    assert!(logged.contains("1 with a text pattern"), "{logged}");
    assert!(logged.contains("looks ahead or behind"), "{logged}");
    assert!(!logged.contains(WORD), "a schema's text is told:\n{logged}");
}

#[tokio::test]
async fn a_look_that_finds_nothing_says_so() {
    let Some(db) = Db::new().await else { return };
    db.insert_workflow("small", "active", small()).await;
    let logs = capture();
    let looked = look_through(&db.pool).await.expect("the look ends");
    let logged = logs.text();
    drop(logs);
    db.drop().await;
    let looked = looked.expect("nobody else looks");
    assert!(looked.over.is_empty() && looked.later.is_empty());
    assert!(logged.contains("0 over a limit"), "{logged}");
    assert!(logged.contains("0 with a text pattern"), "{logged}");
}

#[tokio::test]
async fn of_several_starts_one_looks() {
    let Some(db) = Db::new().await else { return };
    let (first, second) = tokio::join!(look_through(&db.pool), look_through(&db.pool));
    let both = [first.expect("it ends"), second.expect("it ends")];
    let at_once = both.iter().flatten().count();
    let soon_after = look_through(&db.pool).await.expect("it ends").is_some();
    sqlx::query("UPDATE data_steps SET ran_at = now() - interval '1 day' WHERE name = $1")
        .bind(STEP)
        .execute(&db.pool)
        .await
        .expect("a day goes by");
    let next_day = look_through(&db.pool).await.expect("it ends").is_some();
    db.drop().await;
    assert_eq!((at_once, soon_after, next_day), (1, false, true));
}

#[tokio::test]
async fn a_look_that_broke_off_is_done_by_the_next_start() {
    let Some(db) = Db::new().await else { return };
    let rename = |from: &str, to: &str| format!("ALTER TABLE {from} RENAME TO {to}");
    sqlx::query(&rename("agents", "agents_away"))
        .execute(&db.pool)
        .await
        .unwrap();
    let broke_off = look_through(&db.pool).await.is_err();
    sqlx::query(&rename("agents_away", "agents"))
        .execute(&db.pool)
        .await
        .unwrap();
    let next = look_through(&db.pool).await.expect("it ends").is_some();
    db.drop().await;
    assert_eq!((broke_off, next), (true, true));
}

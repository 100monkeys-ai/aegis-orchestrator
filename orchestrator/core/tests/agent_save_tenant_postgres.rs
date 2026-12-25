// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! An agent's save and its tenant (AEGIS ADR-056, aegis-architecture
//! ITEM-438): a save updates a row of the saving tenant only, as the saves of
//! executions and workflows do.
//!
//! Every migration, in a PostgreSQL database of its own, through PgBouncer
//! in transaction mode (`test_db`: `AEGIS_TEST_POSTGRES_URL` and
//! `AEGIS_TEST_PGBOUNCER_URL`; without them it does nothing and says so,
//! and in CI it fails).

use aegis_orchestrator_core::domain::agent::{Agent, AgentManifest};
use aegis_orchestrator_core::domain::repository::{AgentRepository, RepositoryError};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::repositories::postgres_agent::PostgresAgentRepository;
use sqlx::{PgPool, Row};

#[path = "../src/infrastructure/repositories/test_db.rs"]
mod test_db;
use test_db::TestDb;

fn manifest(name: &str, version: &str) -> AgentManifest {
    serde_yaml::from_str(&format!(
        "apiVersion: 100monkeys.ai/v1\nkind: Agent\nmetadata:\n  name: {name}\n  version: {version}\n\
         spec:\n  runtime:\n    language: python\n    version: \"3.11\"\n  task:\n    instruction: noop\n"
    ))
    .expect("the manifest parses")
}

async fn tenant(pool: &PgPool, slug: &str) -> TenantId {
    let tenant = TenantId::from_string(slug).unwrap();
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ($1, $1, $1, $1) ON CONFLICT DO NOTHING",
    )
    .bind(tenant.as_str())
    .execute(pool)
    .await
    .unwrap();
    tenant
}

/// The row's tenant, name and version, and the versions kept of it.
async fn stored(pool: &PgPool, agent: &Agent) -> (String, String, String, Vec<String>) {
    let row = sqlx::query("SELECT tenant_id, name, version FROM agents WHERE id = $1")
        .bind(agent.id.0)
        .fetch_one(pool)
        .await
        .unwrap();
    let versions = sqlx::query_scalar(
        "SELECT version FROM agent_versions WHERE agent_id = $1 ORDER BY version",
    )
    .bind(agent.id.0)
    .fetch_all(pool)
    .await
    .unwrap();
    (
        row.get("tenant_id"),
        row.get("name"),
        row.get("version"),
        versions,
    )
}

#[tokio::test]
async fn a_save_updates_only_the_saving_tenants_agent() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let owner = tenant(&db.pool, "tenant-owner").await;
    let other = tenant(&db.pool, "tenant-other").await;
    let repo = PostgresAgentRepository::new(db.pool.clone());
    let mut agent = Agent::new(manifest("owned", "1.0.0"));
    agent.tenant_id = owner.clone();
    repo.save_for_tenant(&owner, &agent).await.unwrap();

    let mut renamed = agent.clone();
    renamed.tenant_id = other.clone();
    renamed.update_manifest(manifest("renamed", "2.0.0"));
    let refused = repo
        .save_for_tenant(&other, &renamed)
        .await
        .expect_err("the row is not the saving tenant's");
    assert!(matches!(refused, RepositoryError::NotFound(_)), "{refused}");
    assert_eq!(
        stored(&db.pool, &agent).await,
        (
            owner.as_str().to_string(),
            "owned".to_string(),
            "1.0.0".to_string(),
            vec!["1.0.0".to_string()],
        ),
        "the row and its versions are as they were"
    );
    db.drop().await;
}

#[tokio::test]
async fn a_tenant_saves_its_own_agent_again() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let owner = tenant(&db.pool, "tenant-owner").await;
    let repo = PostgresAgentRepository::new(db.pool.clone());
    let mut agent = Agent::new(manifest("owned", "1.0.0"));
    agent.tenant_id = owner.clone();
    repo.save_for_tenant(&owner, &agent).await.unwrap();

    agent.update_manifest(manifest("owned", "2.0.0"));
    repo.save_for_tenant(&owner, &agent).await.unwrap();
    assert_eq!(
        stored(&db.pool, &agent).await,
        (
            owner.as_str().to_string(),
            "owned".to_string(),
            "2.0.0".to_string(),
            vec!["1.0.0".to_string(), "2.0.0".to_string()],
        )
    );
    db.drop().await;
}

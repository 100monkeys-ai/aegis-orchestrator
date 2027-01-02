// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Postgres contract test for workflow registration persistence.
//!
//! Redeploying the same tenant/name/version must preserve the canonical
//! workflow UUID across both `workflows` and `workflow_definitions`.
//!
//! Runs every migration in a PostgreSQL database of its own, reached through
//! PgBouncer in transaction mode (`test_db`: `AEGIS_TEST_POSTGRES_URL` and
//! `AEGIS_TEST_PGBOUNCER_URL`; without them it does nothing and says so, and
//! in CI it fails).

use aegis_orchestrator_core::domain::repository::WorkflowRepository;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::{
    StateKind, StateName, TransitionCondition, TransitionRule, Workflow, WorkflowId,
    WorkflowMetadata, WorkflowSpec, WorkflowState,
};
use aegis_orchestrator_core::infrastructure::repositories::postgres_workflow::PostgresWorkflowRepository;
use sqlx::Row;
use std::collections::HashMap;

#[path = "../src/infrastructure/repositories/test_db.rs"]
mod test_db;
use test_db::TestDb;

fn build_workflow_with_description(name: &str, description: Option<&str>) -> Workflow {
    let mut states = HashMap::new();
    states.insert(
        StateName::new("START").unwrap(),
        WorkflowState {
            kind: StateKind::System {
                command: "echo start".to_string(),
                env: HashMap::new(),
                workdir: None,
            },
            transitions: vec![TransitionRule {
                condition: TransitionCondition::Always,
                target: StateName::new("END").unwrap(),
                feedback: None,
            }],
            timeout: None,
            max_state_visits: None,
            outcome: Default::default(),
            needs: Vec::new(),
            concurrency: None,
            services: Vec::new(),
            artifacts: None,
            cache: None,
            environment: None,
        },
    );
    states.insert(
        StateName::new("END").unwrap(),
        WorkflowState {
            kind: StateKind::System {
                command: "echo end".to_string(),
                env: HashMap::new(),
                workdir: None,
            },
            transitions: vec![],
            timeout: None,
            max_state_visits: None,
            outcome: Default::default(),
            needs: Vec::new(),
            concurrency: None,
            services: Vec::new(),
            artifacts: None,
            cache: None,
            environment: None,
        },
    );

    let description_owned = description.map(|d| d.to_string());

    Workflow::new(
        WorkflowMetadata {
            name: name.to_string(),
            version: Some("1.0.0".to_string()),
            description: description_owned,
            labels: HashMap::new(),
            annotations: HashMap::new(),
            input_schema: None,
            output_schema: None,
            output_template: None,
        },
        WorkflowSpec {
            initial_state: StateName::new("START").unwrap(),
            context: HashMap::new(),
            states,
            storage: Default::default(),
            max_total_transitions: None,
            timeout: None,
            default_schedule: None,
            repositories: None,
            profile: None,
            approvals: Vec::new(),
            network: None,
            concurrency: None,
            carbon_forge: None,
        },
    )
    .unwrap()
}

fn build_workflow(name: &str) -> Workflow {
    build_workflow_with_description(name, Some("initial description"))
}

/// A tenant row for `slug`: `workflows.tenant_id` references `tenants`, and
/// only the consumer tenant ships with the migrations.
async fn a_tenant(pool: &sqlx::PgPool, slug: &str) {
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ($1, $1, $1, $1) ON CONFLICT DO NOTHING",
    )
    .bind(slug)
    .execute(pool)
    .await
    .expect("a tenant");
}

#[tokio::test]
async fn workflow_repository_force_redeploy_keeps_workflow_tables_on_same_id() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let pool = db.pool.clone();

    let tenant_id = TenantId::consumer();
    let original = build_workflow("copy-generator");
    let original_id = original.id;

    let mut redeployed = original.clone();
    redeployed.id = WorkflowId::new();
    redeployed.metadata.description = Some("updated description".to_string());

    let repo = PostgresWorkflowRepository::new_with_pool(pool.clone());
    repo.save_for_tenant(&tenant_id, &original)
        .await
        .expect("Initial workflow save should succeed");
    repo.save_for_tenant(&tenant_id, &redeployed)
        .await
        .expect("Redeployed workflow save should succeed");

    let row = sqlx::query(
        r#"
        SELECT
            w.id::text AS workflow_id,
            w.domain_json ->> 'id' AS domain_workflow_id,
            w.temporal_def_json ->> 'workflow_id' AS temporal_workflow_id,
            wd.workflow_id::text AS definition_workflow_id,
            wd.definition ->> 'workflow_id' AS definition_payload_workflow_id,
            w.description AS description
        FROM workflows w
        JOIN workflow_definitions wd
          ON wd.tenant_id = w.tenant_id
         AND wd.name = w.name
         AND wd.version = w.version
        WHERE w.tenant_id = $1 AND w.name = $2 AND w.version = $3
        "#,
    )
    .bind(tenant_id.as_str())
    .bind(&original.metadata.name)
    .bind(
        original
            .metadata
            .version
            .as_deref()
            .expect("workflow version should be present"),
    )
    .fetch_one(&pool)
    .await
    .expect("Persisted workflow row not found");

    let workflow_id: String = row.get("workflow_id");
    let domain_workflow_id: String = row.get("domain_workflow_id");
    let temporal_workflow_id: String = row.get("temporal_workflow_id");
    let definition_workflow_id: String = row.get("definition_workflow_id");
    let definition_payload_workflow_id: String = row.get("definition_payload_workflow_id");
    let description: Option<String> = row.get("description");

    assert_eq!(workflow_id, original_id.to_string());
    assert_eq!(domain_workflow_id, original_id.to_string());
    assert_eq!(temporal_workflow_id, original_id.to_string());
    assert_eq!(definition_workflow_id, original_id.to_string());
    assert_eq!(definition_payload_workflow_id, original_id.to_string());
    assert_eq!(description, Some("updated description".to_string()));
    assert_ne!(redeployed.id.to_string(), original_id.to_string());
    db.drop().await;
}

/// ADR-056 clause 1: a read by another tenant's id answers nothing. The owner
/// makes each read too, so an empty answer is the tenant's and not a missing
/// row's.
#[tokio::test]
async fn a_tenant_reads_no_workflow_of_another_by_its_id() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let pool = db.pool.clone();
    let owner = TenantId::new("test-tenant-owner").unwrap();
    let other = TenantId::new("test-tenant-other").unwrap();
    a_tenant(&pool, owner.as_str()).await;
    a_tenant(&pool, other.as_str()).await;
    let repo = PostgresWorkflowRepository::new_with_pool(pool.clone());
    let workflow = build_workflow("only-the-owners");
    repo.save_for_tenant(&owner, &workflow)
        .await
        .expect("save the owner's workflow");

    let mut read = Vec::new();
    for tenant in [&owner, &other] {
        read.push((
            repo.find_by_id_for_tenant(tenant, workflow.id)
                .await
                .unwrap()
                .is_some(),
            repo.list_all_for_tenant(tenant).await.unwrap().len(),
        ));
    }
    drop(repo);
    drop(pool);
    db.drop().await;

    assert_eq!(read, [(true, 1), (false, 0)], "owner, other");
}

/// A definition only the worker stored is found by its tenant, name, version
/// and scope, and the workflow saved under its id takes it over.
#[tokio::test]
async fn a_definition_only_the_worker_stored_is_found_and_saved_under_its_id() {
    use aegis_orchestrator_core::domain::workflow::WorkflowScope;
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let repo = PostgresWorkflowRepository::new_with_pool(db.pool.clone());
    let tenant_id = TenantId::consumer();
    let name = "worker-only";
    let held = WorkflowId::new();
    sqlx::query(
        "INSERT INTO workflow_definitions \
         (workflow_id, tenant_id, name, version, scope, definition, definition_hash) \
         VALUES ($1, $2, $3, '1.0.0', 'tenant', '{}'::jsonb, 'worker')",
    )
    .bind(held.0)
    .bind(tenant_id.as_str())
    .bind(name)
    .execute(&db.pool)
    .await
    .expect("the worker's own row");

    let other = TenantId::new("test-tenant-worker-only").unwrap();
    for (tenant, version, scope) in [
        (&other, "1.0.0", WorkflowScope::Tenant),
        (&tenant_id, "1.0.1", WorkflowScope::Tenant),
        (&tenant_id, "1.0.0", WorkflowScope::Global),
    ] {
        assert_eq!(
            repo.definition_id_held(tenant, name, version, &scope)
                .await
                .unwrap(),
            None
        );
    }
    let found = repo
        .definition_id_held(&tenant_id, name, "1.0.0", &WorkflowScope::Tenant)
        .await
        .unwrap();
    assert_eq!(found, Some(held));

    let mut workflow = build_workflow(name);
    workflow.id = held;
    repo.save_for_tenant(&tenant_id, &workflow)
        .await
        .expect("the workflow is saved under the id held");
    let ids: Vec<(String, String)> = sqlx::query_as(
        "SELECT w.id::text, wd.workflow_id::text FROM workflows w \
         JOIN workflow_definitions wd \
           ON wd.tenant_id = w.tenant_id AND wd.name = w.name AND wd.version = w.version \
         WHERE w.tenant_id = $1 AND w.name = $2",
    )
    .bind(tenant_id.as_str())
    .bind(name)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(ids, [(held.to_string(), held.to_string())]);
    db.drop().await;
}

#[tokio::test]
async fn workflow_repository_force_redeploy_can_clear_description() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let pool = db.pool.clone();

    let tenant_id = TenantId::new("test-tenant-clear-description").unwrap();
    a_tenant(&pool, tenant_id.as_str()).await;
    let repo = PostgresWorkflowRepository::new_with_pool(pool.clone());

    let original =
        build_workflow_with_description("clear-desc-workflow", Some("initial description"));
    let original_id = original.id;

    let mut redeployed = build_workflow_with_description("clear-desc-workflow", None);
    redeployed.id = WorkflowId::new();

    repo.save_for_tenant(&tenant_id, &original)
        .await
        .expect("Initial workflow save should succeed");
    repo.save_for_tenant(&tenant_id, &redeployed)
        .await
        .expect("Redeployed workflow save should succeed");

    let row = sqlx::query(
        r#"
        SELECT
            w.id::text AS workflow_id,
            w.domain_json ->> 'id' AS domain_workflow_id,
            w.temporal_def_json ->> 'workflow_id' AS temporal_workflow_id,
            wd.workflow_id::text AS definition_workflow_id,
            wd.definition ->> 'workflow_id' AS definition_payload_workflow_id,
            w.description AS description
        FROM workflows w
        JOIN workflow_definitions wd
          ON wd.tenant_id = w.tenant_id
         AND wd.name = w.name
         AND wd.version = w.version
        WHERE w.tenant_id = $1 AND w.name = $2 AND w.version = $3
        "#,
    )
    .bind(tenant_id.as_str())
    .bind(&original.metadata.name)
    .bind(
        original
            .metadata
            .version
            .as_deref()
            .expect("workflow version should be present"),
    )
    .fetch_one(&pool)
    .await
    .expect("Persisted workflow row not found");

    let workflow_id: String = row.get("workflow_id");
    let domain_workflow_id: String = row.get("domain_workflow_id");
    let temporal_workflow_id: String = row.get("temporal_workflow_id");
    let definition_workflow_id: String = row.get("definition_workflow_id");
    let definition_payload_workflow_id: String = row.get("definition_payload_workflow_id");
    let description: Option<String> = row.get("description");

    assert_eq!(workflow_id, original_id.to_string());
    assert_eq!(domain_workflow_id, original_id.to_string());
    assert_eq!(temporal_workflow_id, original_id.to_string());
    assert_eq!(definition_workflow_id, original_id.to_string());
    assert_eq!(definition_payload_workflow_id, original_id.to_string());
    assert_eq!(description, None);
    assert_ne!(redeployed.id.to_string(), original_id.to_string());
    db.drop().await;
}

// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! AEGIS ADR-173: an inline spec's ephemeral workflow version, in
//! PostgreSQL with every migration (107 admits it), reached through
//! PgBouncer in transaction mode (`test_db`: `AEGIS_TEST_POSTGRES_URL` and
//! `AEGIS_TEST_PGBOUNCER_URL`; without them it does nothing and says so, and
//! in CI it fails).
//!
//! It covers: the version holds the spec's exact bytes, their sha256 and its
//! sender, under the route's name and sha256 version; the worker's
//! definition is stored under the same name; named reads never see it and a
//! read by id does; the first bytes stored under a version win; a run of one
//! names it `<name>@<version>`; and a named workflow is still held to a
//! DNS-label name.

use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::repository::{
    EphemeralWorkflowVersion, GatedRunsPage, WorkflowExecutionRepository, WorkflowRepository,
};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::WorkflowExecution;
use aegis_orchestrator_core::infrastructure::repositories::postgres_workflow::PostgresWorkflowRepository;
use aegis_orchestrator_core::infrastructure::repositories::postgres_workflow_execution::PostgresWorkflowExecutionRepository;
use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;
use sha2::{Digest, Sha256};
use sqlx::Row;

#[path = "../src/infrastructure/repositories/test_db.rs"]
mod test_db;
use test_db::TestDb;

/// A manifest with a comment and spacing a re-serialisation would lose.
const SPEC: &str = "apiVersion: 100monkeys.ai/v1\nkind: Workflow\nmetadata:\n  name: ci   # the pipeline's own name\n  version: \"1.0.0\"\nspec:\n  initial_state: END\n  states:\n    END:\n      kind: Action\n      action: update_blackboard\n      args:\n        note: done\n      transitions: []\n";

const NAME: &str = "repos/site/ci";

fn sha256_hex(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

/// The ephemeral version of `source` under `NAME@version`, sent by `by`.
fn ephemeral(source: &str, version: &str, by: &str) -> EphemeralWorkflowVersion {
    let mut workflow = WorkflowParser::parse_yaml(source).expect("the spec parses");
    workflow.tenant_id = TenantId::consumer();
    workflow.metadata.name = NAME.to_string();
    workflow.metadata.version = Some(version.to_string());
    EphemeralWorkflowVersion {
        workflow,
        source: source.to_string(),
        content_sha256: sha256_hex(source),
        registered_by: by.to_string(),
    }
}

#[tokio::test]
async fn an_ephemeral_version_holds_its_bytes_and_no_named_read_sees_it() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let repo = PostgresWorkflowRepository::new_with_pool(db.pool.clone());
    let tenant = TenantId::consumer();
    let version = sha256_hex(SPEC);

    let stored = repo
        .save_ephemeral_for_tenant(&tenant, &ephemeral(SPEC, &version, "person-1"))
        .await
        .expect("an ephemeral version is stored");
    assert_eq!(stored.source, SPEC);
    assert_eq!(stored.content_sha256, sha256_hex(SPEC));
    assert_eq!(stored.registered_by, "person-1");

    let found = repo
        .find_ephemeral_for_tenant(&tenant, NAME, &version)
        .await
        .unwrap()
        .expect("found by name and version");
    assert_eq!(
        found.source, SPEC,
        "the exact bytes, comment and spacing kept"
    );
    assert_eq!(found.workflow.id, stored.workflow.id);
    assert_eq!(found.workflow.metadata.name, NAME);

    let row = sqlx::query(
        "SELECT yaml_source, ephemeral, content_sha256, registered_by FROM workflows WHERE id = $1",
    )
    .bind(stored.workflow.id.0)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(row.get::<String, _>("yaml_source"), SPEC);
    assert!(row.get::<bool, _>("ephemeral"));
    assert_eq!(row.get::<String, _>("content_sha256"), sha256_hex(SPEC));
    assert_eq!(row.get::<String, _>("registered_by"), "person-1");

    let definition: (String, String) =
        sqlx::query_as("SELECT name, version FROM workflow_definitions WHERE workflow_id = $1")
            .bind(stored.workflow.id.0)
            .fetch_one(&db.pool)
            .await
            .expect("the worker's definition is stored");
    assert_eq!(definition, (NAME.to_string(), version.clone()));

    assert!(repo.ephemeral_name_exists(&tenant, NAME).await.unwrap());
    assert!(!repo.ephemeral_name_exists(&tenant, "ci").await.unwrap());

    assert!(repo
        .find_by_name_for_tenant(&tenant, NAME)
        .await
        .unwrap()
        .is_none());
    assert!(repo
        .find_by_name_and_version_for_tenant(&tenant, NAME, &version)
        .await
        .unwrap()
        .is_none());
    assert!(repo
        .list_by_name_for_tenant(&tenant, NAME)
        .await
        .unwrap()
        .is_empty());
    assert!(repo.resolve_by_name(&tenant, NAME).await.unwrap().is_none());
    assert!(repo
        .resolve_by_name_and_version(&tenant, NAME, &version)
        .await
        .unwrap()
        .is_none());
    assert!(repo
        .list_all_for_tenant(&tenant)
        .await
        .unwrap()
        .iter()
        .all(|w| w.metadata.name != NAME));
    assert!(repo
        .list_visible(&tenant)
        .await
        .unwrap()
        .iter()
        .all(|w| w.metadata.name != NAME));
    assert!(repo
        .find_by_id_for_tenant(&tenant, stored.workflow.id)
        .await
        .unwrap()
        .is_some());

    db.drop().await;
}

#[tokio::test]
async fn the_first_bytes_stored_under_a_version_win() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let repo = PostgresWorkflowRepository::new_with_pool(db.pool.clone());
    let tenant = TenantId::consumer();
    let version = sha256_hex(SPEC);
    let first = repo
        .save_ephemeral_for_tenant(&tenant, &ephemeral(SPEC, &version, "person-1"))
        .await
        .unwrap();
    let other = format!("{SPEC}# another line\n");
    let answered = repo
        .save_ephemeral_for_tenant(&tenant, &ephemeral(&other, &version, "person-2"))
        .await
        .unwrap();
    assert_eq!(answered.workflow.id, first.workflow.id);
    assert_eq!(answered.source, SPEC);
    assert_eq!(answered.content_sha256, sha256_hex(SPEC));
    assert_eq!(answered.registered_by, "person-1");
    db.drop().await;
}

/// ADR-173 D6: the list of runs and the list of gates name a run's ephemeral
/// version, and a named workflow by its name alone.
#[tokio::test]
async fn a_run_names_its_ephemeral_version() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let workflows = PostgresWorkflowRepository::new_with_pool(db.pool.clone());
    let runs = PostgresWorkflowExecutionRepository::new(db.pool.clone());
    let tenant = TenantId::consumer();
    let version = sha256_hex(SPEC);
    let inline = workflows
        .save_ephemeral_for_tenant(&tenant, &ephemeral(SPEC, &version, "person-1"))
        .await
        .unwrap()
        .workflow;
    let mut named = WorkflowParser::parse_yaml(SPEC).unwrap();
    named.tenant_id = tenant.clone();
    workflows.save_for_tenant(&tenant, &named).await.unwrap();

    let full_name = format!("{NAME}@{version}");
    let names = workflows
        .names_visible(&tenant, &[inline.id, named.id])
        .await
        .unwrap();
    assert_eq!(names.get(&inline.id), Some(&full_name));
    assert_eq!(names.get(&named.id).map(String::as_str), Some("ci"));

    for (workflow, name) in [(&inline, full_name.as_str()), (&named, "ci")] {
        let mut run = WorkflowExecution::new(
            workflow,
            ExecutionId::new(),
            serde_json::json!({}),
            "aegis-system-operator".to_string(),
        );
        run.tenant_id = tenant.clone();
        run.initiating_user_sub = Some(name.to_string());
        runs.save_for_tenant(&tenant, &run).await.unwrap();
        let gate = serde_json::json!({"state_name": "END", "prompt": "Go on?"});
        runs.append_event(run.id, 1, "HumanInputRequested".to_string(), gate, None)
            .await
            .unwrap();
        let gated = runs
            .find_gated_runs_for_initiator(&tenant, name, &GatedRunsPage::default())
            .await
            .unwrap();
        assert_eq!(gated.len(), 1, "{name}");
        assert_eq!(gated[0].workflow_name.as_deref(), Some(name));
    }
    db.drop().await;
}

/// Migration 107 admits an ephemeral row only: a named workflow keeps its
/// DNS-label name and semantic version.
#[tokio::test]
async fn a_named_workflow_is_still_held_to_a_dns_label_name() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let repo = PostgresWorkflowRepository::new_with_pool(db.pool.clone());
    let mut named = WorkflowParser::parse_yaml(SPEC).unwrap();
    named.tenant_id = TenantId::consumer();
    named.metadata.name = NAME.to_string();
    assert!(repo
        .save_for_tenant(&TenantId::consumer(), &named)
        .await
        .is_err());
    db.drop().await;
}

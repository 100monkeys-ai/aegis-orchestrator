// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The list of a workspace's workflow runs, called over HTTP beneath the
//! daemon's authentication layers.

use std::sync::Arc;

use aegis_orchestrator_core::domain::execution::{ExecutionId, ExecutionStatus};
use aegis_orchestrator_core::domain::repository::{
    WorkflowExecutionRepository, WorkflowRepository,
};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::WorkflowExecution;
use aegis_orchestrator_core::infrastructure::repositories::{
    InMemoryWorkflowExecutionRepository, InMemoryWorkflowRepository,
};
use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;
use axum::routing::get;
use serde_json::{json, Value};

use super::{list_workflow_executions_handler, RunListState};
use crate::daemon::handlers::test_support::{consumer, identity_provider, serve};

const OWNER: &str = "run-owner";
const STRANGER: &str = "run-stranger";
/// The most runs one page of the daemon under test answers.
const HIGHEST_PAGE: usize = 3;

const WORKFLOW: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: ci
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

/// A daemon with seven runs of [`OWNER`], each second one ended, and one of
/// [`STRANGER`].
struct Served {
    base: String,
    /// The owner's runs, newest first.
    runs: Vec<String>,
}

impl Served {
    async fn new() -> Self {
        let workflow = WorkflowParser::parse_yaml(WORKFLOW).expect("the fixture parses");
        let workflows = Arc::new(InMemoryWorkflowRepository::new());
        let stored = Arc::new(InMemoryWorkflowExecutionRepository::new());
        let mut runs = Vec::new();
        for (owner, held) in [(OWNER, 7), (STRANGER, 1)] {
            let tenant = TenantId::for_consumer_user(owner).expect("a tenant");
            if owner == OWNER {
                workflows.save_for_tenant(&tenant, &workflow).await.unwrap();
            }
            for at in 0..held {
                let mut run = WorkflowExecution::new(
                    &workflow,
                    ExecutionId::new(),
                    json!({"password": "not for the list"}),
                    "aegis-system-operator".to_string(),
                );
                run.tenant_id = tenant.clone();
                run.status = if at % 2 == 0 {
                    ExecutionStatus::Running
                } else {
                    ExecutionStatus::Completed
                };
                run.started_at = chrono::DateTime::from_timestamp(1_760_000_000 - at, 0)
                    .expect("an instant");
                stored.save_for_tenant(&tenant, &run).await.unwrap();
                if owner == OWNER {
                    runs.push(run.id.0.to_string());
                }
            }
        }
        let router = axum::Router::new()
            .route(
                "/v1/workflows/executions",
                get(list_workflow_executions_handler),
            )
            .with_state(RunListState {
                workflow_execution_repo: stored,
                workflow_repo: workflows,
                max_list_limit: HIGHEST_PAGE,
            });
        let base = serve(
            router,
            Some(identity_provider(&[
                ("owner", consumer(OWNER), "workflow:list"),
                ("stranger", consumer(STRANGER), "workflow:list"),
                ("reads", consumer(OWNER), "workflow:read"),
            ])),
            None,
        )
        .await;
        Self { base, runs }
    }

    /// The answer's status, the offset it names for the next page, and its
    /// body.
    async fn list(&self, query: &str, bearer: &str) -> (u16, Option<String>, Value) {
        let response = reqwest::Client::new()
            .get(format!("{}/v1/workflows/executions{query}", self.base))
            .bearer_auth(bearer)
            .send()
            .await
            .expect("loopback request");
        let next = response
            .headers()
            .get("x-next-offset")
            .map(|value| value.to_str().expect("a number").to_string());
        let status = response.status().as_u16();
        (status, next, response.json().await.expect("JSON"))
    }
}

fn ids(rows: &Value) -> Vec<&str> {
    let rows = rows.as_array().expect("a list");
    rows.iter()
        .map(|row| row["execution_id"].as_str().expect("an id"))
        .collect()
}

/// A page holds at most what the daemon answers at once, and names the offset
/// of the next one while there is one.
#[tokio::test]
async fn a_page_of_runs_is_held_to_the_highest_and_names_the_next() {
    let served = Served::new().await;
    for (query, rows, next) in [
        ("", 0..3, Some("3")),
        ("?limit=50", 0..3, Some("3")),
        ("?limit=50&offset=3", 3..6, Some("6")),
        ("?limit=50&offset=4", 4..7, None),
        ("?limit=2", 0..2, Some("2")),
        ("?limit=2&offset=6", 6..7, None),
    ] {
        let (status, named, answer) = served.list(query, "owner").await;
        assert_eq!(status, 200, "{query}: {answer}");
        assert_eq!(ids(&answer), served.runs[rows], "{query}");
        assert_eq!(named.as_deref(), next, "{query}");
        assert_eq!(answer[0]["workflow_name"], "ci", "{query}");
        assert!(!answer.to_string().contains("not for the list"));
    }
}

#[tokio::test]
async fn the_active_runs_alone_are_paged_alike() {
    let served = Served::new().await;
    let active: Vec<&String> = served.runs.iter().step_by(2).collect();
    let (_, named, answer) = served.list("?active=true&limit=50", "owner").await;
    assert_eq!(ids(&answer), active[..3]);
    assert_eq!(named.as_deref(), Some("3"));
    let (_, named, answer) = served.list("?active=true&offset=3", "owner").await;
    assert_eq!(ids(&answer), active[3..]);
    assert_eq!(named, None);
}

#[tokio::test]
async fn the_list_needs_its_scope_and_holds_the_callers_workspace_alone() {
    let served = Served::new().await;
    let (status, _, answer) = served.list("", "reads").await;
    assert_eq!(status, 403, "{answer}");
    assert_eq!(answer["required"], "workflow:list");

    let (status, named, answer) = served.list("", "stranger").await;
    assert_eq!((status, named), (200, None));
    let theirs = ids(&answer);
    assert_eq!(theirs.len(), 1);
    assert!(!served.runs.iter().any(|run| run == theirs[0]));
}

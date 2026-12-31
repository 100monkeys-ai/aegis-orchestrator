// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The statuses of `GET /v1/executions`: a workflow name nobody knows, and
//! stores that cannot be read. A list is answered only when it was read.

use std::collections::HashMap;
use std::sync::Arc;

use axum::middleware::from_fn;
use axum::routing::get;
use axum::Router;
use reqwest::Method;
use serde_json::{json, Value};

use aegis_orchestrator_core::application::file_operations_service::FileOperationsService;
use aegis_orchestrator_core::application::CorrelatedActivityStreamService;
use aegis_orchestrator_core::domain::agent::AgentId;
use aegis_orchestrator_core::domain::events::StorageEvent;
use aegis_orchestrator_core::domain::execution::{Execution, ExecutionId, ExecutionInput};
use aegis_orchestrator_core::domain::fsal::{AegisFSAL, EventPublisher};
use aegis_orchestrator_core::domain::iam::AegisRole;
use aegis_orchestrator_core::domain::repository::{
    ExecutionRepository, RepositoryError, WorkflowRepository,
};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::{
    Workflow, WorkflowId, WorkflowScope, WorkflowStatus,
};
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::{
    InMemoryAgentRepository, InMemoryExecutionRepository, InMemoryVolumeRepository,
    InMemoryWorkflowExecutionRepository, InMemoryWorkflowRepository,
};
use aegis_orchestrator_core::infrastructure::storage::LocalHostStorageProvider;

use super::list_offset_tests::StoreListed;
use super::tests::two_state_workflow;
use super::{list_executions_handler, RunRoutes, DEFAULT_MAX_EXECUTION_LIST_LIMIT};
use crate::daemon::fault_answer::no_inner_words;
use crate::daemon::handlers::test_support::{
    consumer, identity_provider, operator, send, serve, tenant_user,
};

const PERSON: &str = "owner-sub";
const INNER: &str = "connection to runs-db-7 refused";

fn unreadable<T>() -> Result<T, RepositoryError> {
    Err(RepositoryError::Database(INNER.to_string()))
}

/// An execution store that cannot be read.
struct UnreadableExecutions;

#[async_trait::async_trait]
impl ExecutionRepository for UnreadableExecutions {
    async fn save_for_tenant(&self, _: &TenantId, _: &Execution) -> Result<(), RepositoryError> {
        unreadable()
    }
    async fn end_for_tenant(&self, _: &TenantId, _: &Execution) -> Result<bool, RepositoryError> {
        unreadable()
    }
    async fn find_by_id_for_tenant(
        &self,
        _: &TenantId,
        _: ExecutionId,
    ) -> Result<Option<Execution>, RepositoryError> {
        unreadable()
    }
    async fn find_by_agent_for_tenant(
        &self,
        _: &TenantId,
        _: AgentId,
        _: usize,
        _: usize,
    ) -> Result<Vec<Execution>, RepositoryError> {
        unreadable()
    }
    async fn find_by_workflow_for_tenant(
        &self,
        _: &TenantId,
        _: WorkflowId,
        _: usize,
        _: usize,
    ) -> Result<Vec<Execution>, RepositoryError> {
        unreadable()
    }
    async fn find_by_workflow_execution_for_tenant(
        &self,
        _: &TenantId,
        _: uuid::Uuid,
    ) -> Result<Vec<Execution>, RepositoryError> {
        unreadable()
    }
    async fn find_recent_for_tenant(
        &self,
        _: &TenantId,
        _: usize,
        _: usize,
    ) -> Result<Vec<Execution>, RepositoryError> {
        unreadable()
    }
    async fn find_started_by_for_tenant(
        &self,
        _: &TenantId,
        _: &str,
        _: Option<AgentId>,
        _: &[WorkflowId],
        _: usize,
        _: usize,
    ) -> Result<Vec<Execution>, RepositoryError> {
        unreadable()
    }
    async fn list_recent_all_paginated(
        &self,
        _: usize,
        _: usize,
    ) -> Result<Vec<Execution>, RepositoryError> {
        unreadable()
    }
    async fn delete_for_tenant(&self, _: &TenantId, _: ExecutionId) -> Result<(), RepositoryError> {
        unreadable()
    }
    async fn count_by_agent_for_tenant(
        &self,
        _: &TenantId,
        _: AgentId,
    ) -> Result<i64, RepositoryError> {
        unreadable()
    }
    async fn find_by_id_unscoped(
        &self,
        _: ExecutionId,
    ) -> Result<Option<Execution>, RepositoryError> {
        unreadable()
    }
    async fn count_running(&self, _: &TenantId) -> Result<u64, RepositoryError> {
        unreadable()
    }
}

/// A workflow store that cannot list a name's versions. It finds `newest` by
/// name when there is one, and otherwise can be read in no way.
struct UnreadableVersions {
    newest: Option<Workflow>,
}

#[async_trait::async_trait]
impl WorkflowRepository for UnreadableVersions {
    async fn save_for_tenant(&self, _: &TenantId, _: &Workflow) -> Result<(), RepositoryError> {
        unreadable()
    }
    async fn find_by_id_for_tenant(
        &self,
        _: &TenantId,
        _: WorkflowId,
    ) -> Result<Option<Workflow>, RepositoryError> {
        unreadable()
    }
    async fn find_by_name_for_tenant(
        &self,
        _: &TenantId,
        _: &str,
    ) -> Result<Option<Workflow>, RepositoryError> {
        unreadable()
    }
    async fn find_by_name_and_version_for_tenant(
        &self,
        _: &TenantId,
        _: &str,
        _: &str,
    ) -> Result<Option<Workflow>, RepositoryError> {
        unreadable()
    }
    async fn list_by_name_for_tenant(
        &self,
        _: &TenantId,
        _: &str,
    ) -> Result<Vec<Workflow>, RepositoryError> {
        unreadable()
    }
    async fn list_all_for_tenant(&self, _: &TenantId) -> Result<Vec<Workflow>, RepositoryError> {
        unreadable()
    }
    async fn list_all(&self) -> Result<Vec<Workflow>, RepositoryError> {
        unreadable()
    }
    async fn resolve_by_name(
        &self,
        _: &TenantId,
        _: &str,
    ) -> Result<Option<Workflow>, RepositoryError> {
        unreadable()
    }
    async fn resolve_by_name_and_version(
        &self,
        _: &TenantId,
        _: &str,
        _: &str,
    ) -> Result<Option<Workflow>, RepositoryError> {
        unreadable()
    }
    async fn list_visible(&self, _: &TenantId) -> Result<Vec<Workflow>, RepositoryError> {
        unreadable()
    }
    async fn list_global(&self) -> Result<Vec<Workflow>, RepositoryError> {
        unreadable()
    }
    async fn find_by_name_visible(
        &self,
        _: &TenantId,
        _: &str,
    ) -> Result<Option<Workflow>, RepositoryError> {
        match &self.newest {
            Some(workflow) => Ok(Some(workflow.clone())),
            None => unreadable(),
        }
    }
    async fn update_scope(
        &self,
        _: WorkflowId,
        _: WorkflowScope,
        _: &TenantId,
    ) -> Result<(), RepositoryError> {
        unreadable()
    }
}

struct NoStorageEvents;

#[async_trait::async_trait]
impl EventPublisher for NoStorageEvents {
    async fn publish_storage_event(&self, _: StorageEvent) {}
}

/// `GET {path}` as `bearer` from the route over these stores, beneath the
/// layer that stands around every route of the daemon.
async fn ask(
    listed: StoreListed,
    executions: Arc<dyn ExecutionRepository>,
    workflows: Arc<dyn WorkflowRepository>,
    bearer: &str,
    path: &str,
) -> (u16, Value) {
    let dir = tempfile::tempdir().expect("a scratch root");
    let fsal = AegisFSAL::new(
        Arc::new(LocalHostStorageProvider::new(dir.path()).expect("the storage root")),
        Arc::new(InMemoryVolumeRepository::new()),
        Arc::new(parking_lot::RwLock::new(HashMap::new())),
        Arc::new(NoStorageEvents),
    );
    let routes = RunRoutes {
        execution_service: Arc::new(listed),
        execution_repo: executions.clone(),
        workflow_execution_repo: Arc::new(InMemoryWorkflowExecutionRepository::new()),
        workflow_repo: workflows,
        activity: Arc::new(CorrelatedActivityStreamService::new(
            Arc::new(EventBus::new(16)),
            executions.clone(),
            None,
        )),
        files: Arc::new(FileOperationsService::new(
            Arc::new(fsal),
            executions,
            Arc::new(InMemoryAgentRepository::new()),
        )),
        goals: None,
        teams: None,
        memberships: None,
        max_list_limit: DEFAULT_MAX_EXECUTION_LIST_LIMIT,
    };
    let router = Router::new()
        .route("/v1/executions", get(list_executions_handler))
        .with_state(routes)
        .layer(from_fn(no_inner_words));
    let callers = identity_provider(&[
        (PERSON, consumer(PERSON), "execution:list"),
        (
            "employee",
            tenant_user("employee", "acme"),
            "execution:list",
        ),
        ("operator", operator(AegisRole::Admin), "execution:list"),
    ]);
    let base = serve(router, Some(callers), None).await;
    send(&base, &Method::GET, path, &None, Some(bearer)).await
}

/// `GET {path}` as a person, over `workflows` and no execution.
async fn ask_by_name(workflows: Arc<dyn WorkflowRepository>, path: &str) -> (u16, Value) {
    let executions = Arc::new(InMemoryExecutionRepository::new());
    ask(StoreListed::default(), executions, workflows, PERSON, path).await
}

/// The answer is a failure, and neither a list nor the store's own words.
fn assert_not_read((status, body): (u16, Value), case: &str) {
    assert_eq!(status, 500, "{case}: {body}");
    assert!(body["error"].is_string(), "{case}: {body}");
    assert!(!body.to_string().contains("runs-db-7"), "{case}: {body}");
}

#[tokio::test]
async fn a_workflow_name_nobody_knows_is_not_found() {
    let workflows = Arc::new(InMemoryWorkflowRepository::new());
    let (status, body) = ask_by_name(workflows, "/v1/executions?workflow_name=nowhere").await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(body, json!({ "error": "Workflow 'nowhere' not found" }));
}

#[tokio::test]
async fn a_workflow_store_that_cannot_be_read_is_a_500() {
    let workflows = Arc::new(UnreadableVersions { newest: None });
    let answer = ask_by_name(workflows, "/v1/executions?workflow_name=the-forge").await;
    assert_not_read(answer, "no read of the store works");
}

/// A list without the runs of the versions that were not read would look
/// whole.
#[tokio::test]
async fn versions_that_cannot_be_read_are_a_500_and_not_a_shorter_list() {
    let workflows = Arc::new(UnreadableVersions {
        newest: Some(two_state_workflow()),
    });
    let answer = ask_by_name(workflows, "/v1/executions?workflow_name=the-forge").await;
    assert_not_read(answer, "the versions are not read");
}

#[tokio::test]
async fn executions_that_cannot_be_read_are_a_500() {
    for bearer in ["employee", "operator"] {
        let answer = ask(
            StoreListed::default(),
            Arc::new(UnreadableExecutions),
            Arc::new(InMemoryWorkflowRepository::new()),
            bearer,
            "/v1/executions",
        )
        .await;
        assert_not_read(answer, bearer);
    }
}

/// A name whose every version is archived is still known: its executions are
/// listed (AEGIS ADR-148).
#[tokio::test]
async fn an_archived_workflows_executions_are_listed_by_its_name() {
    let tenant = TenantId::for_consumer_user(PERSON).expect("the person's tenant");
    let mut workflow = two_state_workflow();
    workflow.status = WorkflowStatus::Archived;
    let workflows = Arc::new(InMemoryWorkflowRepository::new());
    workflows
        .save_for_tenant(&tenant, &workflow)
        .await
        .expect("the workflow is saved");

    let mut run = Execution::new(
        AgentId::new(),
        ExecutionInput {
            intent: Some("work".to_string()),
            input: json!({}),
            workspace_volume_id: None,
            workspace_volume_mount_path: None,
            workspace_remote_path: None,
            workflow_execution_id: None,
            attachments: Vec::new(),
        },
        1,
        "zaru-free".to_string(),
    );
    run.tenant_id = tenant.clone();
    let executions = Arc::new(InMemoryExecutionRepository::new());
    executions
        .save_for_tenant(&tenant, &run)
        .await
        .expect("the run is saved");
    let listed = StoreListed {
        repo: executions.clone(),
        workflows: HashMap::from([(workflow.id, vec![run.id])]),
    };

    let path = "/v1/executions?workflow_name=the-forge";
    let (status, body) = ask(listed, executions, workflows, PERSON, path).await;
    assert_eq!(status, 200, "{body}");
    let rows = body.as_array().expect("a list");
    assert_eq!(rows.len(), 1, "{body}");
    assert_eq!(rows[0]["id"], run.id.0.to_string());
}

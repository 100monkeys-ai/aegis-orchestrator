// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `GET /v1/executions/{id}` of a workflow run: `execution:read` reads its
//! status, and its `final_output` takes `workflow:logs`, as on the routes of
//! workflow runs. An answer without it says so in `left_out`. An agent's run
//! is answered with `execution:read` alone.
//!
//! Each test serves the module's own handler through the daemon's real
//! authentication stack.

use std::collections::HashMap;
use std::sync::Arc;

use axum::routing::get;
use axum::Router;
use reqwest::Method;
use serde_json::{json, Value};

use aegis_orchestrator_core::application::file_operations_service::FileOperationsService;
use aegis_orchestrator_core::application::CorrelatedActivityStreamService;
use aegis_orchestrator_core::domain::agent::AgentId;
use aegis_orchestrator_core::domain::events::StorageEvent;
use aegis_orchestrator_core::domain::execution::{
    Execution, ExecutionId, ExecutionInput, ExecutionStatus,
};
use aegis_orchestrator_core::domain::fsal::{AegisFSAL, EventPublisher};
use aegis_orchestrator_core::domain::repository::ExecutionRepository;
use aegis_orchestrator_core::domain::repository::WorkflowExecutionRepository;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::WorkflowExecution;
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::{
    InMemoryAgentRepository, InMemoryExecutionRepository, InMemoryVolumeRepository,
    InMemoryWorkflowExecutionRepository, InMemoryWorkflowRepository,
};
use aegis_orchestrator_core::infrastructure::storage::LocalHostStorageProvider;

use super::list_offset_tests::StoreListed;
use super::tests::two_state_workflow;
use super::{get_execution_handler, RunRoutes, DEFAULT_MAX_EXECUTION_LIST_LIMIT};
use crate::daemon::handlers::test_support::{consumer, identity_provider, send, serve};

const PERSON: &str = "owner-sub";
/// The bearer whose token has `execution:read` alone.
const READS: &str = "reads";
/// The bearer whose token has `workflow:logs` beside it.
const READS_WITH_OUTPUT: &str = "reads-with-output";
const PRINTED: &str = "printed-by-the-last-step";

struct NoStorageEvents;

#[async_trait::async_trait]
impl EventPublisher for NoStorageEvents {
    async fn publish_storage_event(&self, _: StorageEvent) {}
}

fn tenant() -> TenantId {
    TenantId::for_consumer_user(PERSON).expect("the person's tenant")
}

/// What the route answers each of `READS` and `READS_WITH_OUTPUT` for `id`,
/// over these runs of the person's tenant.
async fn answers(
    executions: Arc<InMemoryExecutionRepository>,
    workflow_executions: Arc<InMemoryWorkflowExecutionRepository>,
    id: ExecutionId,
) -> [Value; 2] {
    let dir = tempfile::tempdir().expect("a scratch root");
    let fsal = AegisFSAL::new(
        Arc::new(LocalHostStorageProvider::new(dir.path()).expect("the storage root")),
        Arc::new(InMemoryVolumeRepository::new()),
        Arc::new(parking_lot::RwLock::new(HashMap::new())),
        Arc::new(NoStorageEvents),
    );
    let routes = RunRoutes {
        execution_service: Arc::new(StoreListed::default()),
        execution_repo: executions.clone(),
        workflow_execution_repo: workflow_executions,
        workflow_repo: Arc::new(InMemoryWorkflowRepository::new()),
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
        .route("/v1/executions/{execution_id}", get(get_execution_handler))
        .with_state(routes);
    let callers = identity_provider(&[
        (READS, consumer(PERSON), "execution:read"),
        (
            READS_WITH_OUTPUT,
            consumer(PERSON),
            "execution:read workflow:logs",
        ),
    ]);
    let base = serve(router, Some(callers), None).await;
    let path = format!("/v1/executions/{}", id.0);
    let mut answers = [Value::Null, Value::Null];
    for (answer, bearer) in answers.iter_mut().zip([READS, READS_WITH_OUTPUT]) {
        let (status, body) = send(&base, &Method::GET, &path, &None, Some(bearer)).await;
        assert_eq!(status, 200, "{bearer}: {body}");
        *answer = body;
    }
    answers
}

/// [`answers`] for a workflow run in `status` that holds `final_output`.
async fn answers_of_a_workflow_run(
    status: ExecutionStatus,
    final_output: Option<Value>,
) -> [Value; 2] {
    let workflow = two_state_workflow();
    let mut run = WorkflowExecution::new(
        &workflow,
        ExecutionId::new(),
        json!({}),
        "zaru-free".to_string(),
    );
    run.tenant_id = tenant();
    run.status = status;
    run.final_output = final_output;
    let runs = Arc::new(InMemoryWorkflowExecutionRepository::new());
    runs.save_for_tenant(&tenant(), &run)
        .await
        .expect("the run is saved");
    answers(Arc::new(InMemoryExecutionRepository::new()), runs, run.id).await
}

/// A reader without `workflow:logs` is answered everything but the output,
/// whether or not the run has one, and told what was left out.
#[tokio::test]
async fn an_ended_workflow_runs_output_takes_the_logs_scope() {
    for (status, said) in [
        (ExecutionStatus::Completed, "completed"),
        (ExecutionStatus::Failed, "failed"),
        (ExecutionStatus::Cancelled, "cancelled"),
    ] {
        for output in [Some(json!({ "stdout": PRINTED, "exit_code": 0 })), None] {
            let [mut without, mut with] =
                answers_of_a_workflow_run(status.clone(), output.clone()).await;
            assert_eq!(without["kind"], "workflow", "{without}");
            assert_eq!(without["status"], said, "{without}");
            assert!(!without.to_string().contains(PRINTED), "{without}");
            assert_eq!(without.get("final_output"), None, "{without}");
            assert_eq!(
                without["left_out"],
                json!({"fields": ["final_output"], "needs": "workflow:logs"}),
                "{without}"
            );

            assert_eq!(with.get("left_out"), None, "{with}");
            assert_eq!(
                with.get("final_output"),
                Some(&output.unwrap_or(Value::Null)),
                "{with}"
            );

            // Nothing else differs between the two.
            without.as_object_mut().unwrap().remove("left_out");
            with.as_object_mut().unwrap().remove("final_output");
            assert_eq!(without, with);
        }
    }
}

/// A run that goes on has no output yet, so nothing is left out of its answer.
#[tokio::test]
async fn a_running_workflow_run_is_answered_alike_to_both() {
    let [without, with] = answers_of_a_workflow_run(ExecutionStatus::Running, None).await;
    assert_eq!(without["status"], "running", "{without}");
    assert_eq!(without.get("left_out"), None, "{without}");
    assert_eq!(without.get("final_output"), None, "{without}");
    assert_eq!(without, with);
}

/// An agent's run answers its output with `execution:read` alone: the worker
/// that started it reads it so.
#[tokio::test]
async fn an_ended_agents_run_is_answered_alike_to_both() {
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
    run.tenant_id = tenant();
    run.start();
    run.start_iteration("work".to_string())
        .expect("an iteration");
    run.complete_iteration("the agent's answer".to_string());
    run.complete();
    let runs = Arc::new(InMemoryExecutionRepository::new());
    runs.save_for_tenant(&tenant(), &run)
        .await
        .expect("the run is saved");
    let none = Arc::new(InMemoryWorkflowExecutionRepository::new());
    let [without, with] = answers(runs, none, run.id).await;
    assert_eq!(without["kind"], "agent", "{without}");
    assert_eq!(without["final_output"], "the agent's answer", "{without}");
    assert_eq!(without.get("left_out"), None, "{without}");
    assert_eq!(without, with);
}

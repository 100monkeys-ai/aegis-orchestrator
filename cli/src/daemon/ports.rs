// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Port adapters for ToolInvocationService.
//!
//! Bridges the daemon's Temporal connectivity and execution repository into the
//! port interfaces required by `ToolInvocationService`.

use std::sync::Arc;

use anyhow::{Context, Result};
use uuid::Uuid;

use aegis_orchestrator_core::{
    application::cancelled_run_agents::RunAgentsCanceller,
    application::complete_workflow_execution::{
        CompleteWorkflowExecutionRequest, CompleteWorkflowExecutionUseCase, CompletionStatus,
        StandardCompleteWorkflowExecutionUseCase,
    },
    application::ended_runs::{EngineClose, EngineEnd, EngineRun, EngineRuns},
    domain::events::WorkflowEvent,
    domain::execution::{ExecutionId, ExecutionStatus},
    domain::node_config::NodeConfigManifest,
    domain::repository::WorkflowExecutionRepository,
    domain::tenant::TenantId,
    infrastructure::event_bus::EventBus,
    infrastructure::repositories::postgres_workflow_execution::PostgresWorkflowExecutionRepository,
    infrastructure::temporal_proto::temporal::api::{
        common::v1::{Payloads, WorkflowExecution as TemporalWorkflowExecution},
        enums::v1::{HistoryEventFilterType, WorkflowExecutionStatus},
        failure::v1::Failure,
        history::v1::{history_event::Attributes, HistoryEvent},
        workflowservice::v1::{
            DeleteWorkflowExecutionRequest, DescribeWorkflowExecutionRequest,
            DescribeWorkflowExecutionResponse, GetWorkflowExecutionHistoryRequest,
            RequestCancelWorkflowExecutionRequest,
        },
    },
};

use super::temporal_helpers::{connect_temporal_workflow_client, temporal_namespace};

/// Adapts the daemon's Temporal connectivity into the
/// `WorkflowExecutionControlPort` expected by `ToolInvocationService`.
pub(crate) struct DaemonWorkflowExecutionControl {
    pub(crate) config: NodeConfigManifest,
    pub(crate) temporal_client_container: Arc<
        tokio::sync::RwLock<
            Option<Arc<aegis_orchestrator_core::infrastructure::temporal_client::TemporalClient>>,
        >,
    >,
    /// The record a cancel ends when Temporal no longer runs the execution.
    pub(crate) workflow_execution_repo: Arc<dyn WorkflowExecutionRepository>,
    pub(crate) event_bus: Arc<EventBus>,
    /// What cancels the agents of a run that is cancelled again.
    pub(crate) run_agents: Arc<dyn RunAgentsCanceller>,
    /// The daemon's own pool, the one its repositories use; `None` with no
    /// database configured (ITEM-1461).
    pub(crate) db_pool: Option<sqlx::PgPool>,
}

/// What Temporal holds for a workflow execution's run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TemporalRun {
    /// The run is open (running or paused): a cancel is Temporal's to deliver.
    Open,
    /// No open run: Temporal has none by that id, or the run has closed.
    /// Temporal answers a cancel of a closed run with success and does
    /// nothing, so nothing would ever end the orchestrator's record.
    Gone,
}

/// The Temporal calls a workflow cancel makes.
#[async_trait::async_trait]
pub(crate) trait TemporalRunControl: Send + Sync {
    async fn run(&self, execution_id: ExecutionId) -> Result<TemporalRun>;
    async fn request_cancel(&self, execution_id: ExecutionId, reason: &str) -> Result<()>;
}

/// [`TemporalRunControl`] over the Temporal frontend named in the node config.
pub(crate) struct TemporalGrpcRunControl<'a> {
    pub(crate) config: &'a NodeConfigManifest,
}

#[async_trait::async_trait]
impl TemporalRunControl for TemporalGrpcRunControl<'_> {
    async fn run(&self, execution_id: ExecutionId) -> Result<TemporalRun> {
        let namespace = temporal_namespace(self.config)?;
        let mut client = connect_temporal_workflow_client(self.config).await?;
        let described = client
            .describe_workflow_execution(DescribeWorkflowExecutionRequest {
                namespace,
                execution: Some(TemporalWorkflowExecution {
                    workflow_id: execution_id.0.to_string(),
                    run_id: String::new(),
                }),
            })
            .await
            .map(tonic::Response::into_inner);
        temporal_run_from_describe(described)
    }

    async fn request_cancel(&self, execution_id: ExecutionId, reason: &str) -> Result<()> {
        let namespace = temporal_namespace(self.config)?;
        let mut client = connect_temporal_workflow_client(self.config).await?;
        client
            .request_cancel_workflow_execution(RequestCancelWorkflowExecutionRequest {
                namespace,
                workflow_execution: Some(TemporalWorkflowExecution {
                    workflow_id: execution_id.0.to_string(),
                    run_id: String::new(),
                }),
                identity: "aegis-daemon".to_string(),
                request_id: Uuid::new_v4().to_string(),
                first_execution_run_id: String::new(),
                reason: reason.to_string(),
                links: Vec::new(),
            })
            .await?;
        Ok(())
    }
}

/// What Temporal holds of a run, for the runs that may have ended without a
/// word: whether it still runs one and, of one it closed, how and why.
pub(crate) struct TemporalRuns {
    pub(crate) config: NodeConfigManifest,
}

#[async_trait::async_trait]
impl EngineRuns for TemporalRuns {
    async fn run(&self, run: ExecutionId) -> Result<EngineRun> {
        let namespace = temporal_namespace(&self.config)?;
        let mut client = connect_temporal_workflow_client(&self.config).await?;
        let described = client
            .describe_workflow_execution(DescribeWorkflowExecutionRequest {
                namespace: namespace.clone(),
                execution: Some(TemporalWorkflowExecution {
                    workflow_id: run.0.to_string(),
                    run_id: String::new(),
                }),
            })
            .await
            .map(tonic::Response::into_inner);
        let run_id = match described_run(described)? {
            Described::Open => return Ok(EngineRun::Open),
            Described::Unknown => return Ok(EngineRun::Unknown),
            Described::Closed { run_id } => run_id,
        };
        // The one event that closed the run that was described, and no other
        // part of its history: the run's own events stay what its record is
        // made of (AEGIS ADR-170).
        let closing = client
            .get_workflow_execution_history(GetWorkflowExecutionHistoryRequest {
                namespace,
                execution: Some(TemporalWorkflowExecution {
                    workflow_id: run.0.to_string(),
                    run_id,
                }),
                maximum_page_size: 1,
                history_event_filter_type: HistoryEventFilterType::CloseEvent as i32,
                ..Default::default()
            })
            .await;
        let history = match closing {
            Ok(answer) => answer.into_inner().history,
            // Temporal kept the closed run no longer.
            Err(status)
                if status.code() == tonic::Code::NotFound
                    && !status.message().to_lowercase().contains("namespace") =>
            {
                return Ok(EngineRun::Unknown);
            }
            Err(status) => {
                anyhow::bail!("Failed to read how the workflow's Temporal run closed: {status}")
            }
        };
        let events = history.map(|history| history.events).unwrap_or_default();
        Ok(EngineRun::Ended(engine_end_from_close(events.last())?))
    }
}

/// What a DescribeWorkflowExecution answer says of a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Described {
    /// Running or paused.
    Open,
    /// Closed; `run_id` names the run that closed.
    Closed { run_id: String },
    /// Temporal has no run by that id (`NOT_FOUND`).
    Unknown,
}

/// Reads a DescribeWorkflowExecution answer. Any error but `NOT_FOUND` is an
/// error, and so are a namespace that is not found and an answer without a
/// status, which say nothing of the run.
pub(crate) fn described_run(
    described: std::result::Result<DescribeWorkflowExecutionResponse, tonic::Status>,
) -> Result<Described> {
    match described {
        Ok(response) => {
            let info = response.workflow_execution_info.unwrap_or_default();
            if info.status == WorkflowExecutionStatus::Unspecified as i32 {
                anyhow::bail!("Temporal described the workflow's run without a status");
            }
            if info.status == WorkflowExecutionStatus::Running as i32
                || info.status == WorkflowExecutionStatus::Paused as i32
            {
                Ok(Described::Open)
            } else {
                Ok(Described::Closed {
                    run_id: info
                        .execution
                        .map(|execution| execution.run_id)
                        .unwrap_or_default(),
                })
            }
        }
        Err(status)
            if status.code() == tonic::Code::NotFound
                && !status.message().to_lowercase().contains("namespace") =>
        {
            Ok(Described::Unknown)
        }
        Err(status) => Err(anyhow::anyhow!(
            "Failed to describe the workflow's Temporal run: {status}"
        )),
    }
}

/// Reads a DescribeWorkflowExecution answer for a cancel: an open run is
/// [`TemporalRun::Open`]; a closed run, or none by that id, is
/// [`TemporalRun::Gone`]; what [`described_run`] refuses is an error.
pub(crate) fn temporal_run_from_describe(
    described: std::result::Result<DescribeWorkflowExecutionResponse, tonic::Status>,
) -> Result<TemporalRun> {
    Ok(match described_run(described)? {
        Described::Open => TemporalRun::Open,
        Described::Closed { .. } | Described::Unknown => TemporalRun::Gone,
    })
}

/// How a run ended, from the event that closed it in Temporal. The worker
/// returns from a run it failed or cancelled itself, so Temporal holds that
/// run as completed: its end is in the result the worker returned. An event
/// that closes no run, or a result that names no end AEGIS knows, is an
/// error: it says nothing of the run.
pub(crate) fn engine_end_from_close(event: Option<&HistoryEvent>) -> Result<EngineEnd> {
    let Some(attributes) = event.and_then(|event| event.attributes.as_ref()) else {
        anyhow::bail!("Temporal gave no closing event of the workflow's run");
    };
    let closed = |close: EngineClose, reason: Option<String>| EngineEnd {
        close,
        reason,
        final_blackboard: None,
        final_output: None,
    };
    match attributes {
        Attributes::WorkflowExecutionCompletedEventAttributes(returned) => {
            end_from_worker_result(returned.result.as_ref())
        }
        Attributes::WorkflowExecutionFailedEventAttributes(failed) => Ok(closed(
            EngineClose::Failed,
            failed.failure.as_ref().and_then(failure_with_causes),
        )),
        Attributes::WorkflowExecutionCanceledEventAttributes(_) => {
            Ok(closed(EngineClose::Cancelled, None))
        }
        Attributes::WorkflowExecutionTimedOutEventAttributes(_) => {
            Ok(closed(EngineClose::TimedOut, None))
        }
        Attributes::WorkflowExecutionTerminatedEventAttributes(terminated) => {
            let reason = terminated.reason.trim();
            let reason = (!reason.is_empty()).then(|| reason.to_string());
            Ok(closed(EngineClose::Terminated, reason))
        }
        _ => anyhow::bail!("Temporal's last event of the workflow's run does not close it"),
    }
}

/// The end the worker's result names: its `status`, its `error` (or the
/// error of its last step's output), its `blackboard` and its `final_output`.
fn end_from_worker_result(result: Option<&Payloads>) -> Result<EngineEnd> {
    let payload = result
        .and_then(|result| result.payloads.first())
        .context("Temporal completed the workflow's run without a result")?;
    let result: serde_json::Value = serde_json::from_slice(&payload.data)
        .context("The result of the workflow's Temporal run is not JSON")?;
    let close = match result.get("status").and_then(serde_json::Value::as_str) {
        Some("completed") => EngineClose::Completed,
        Some("failed") => EngineClose::Failed,
        Some("cancelled") => EngineClose::Cancelled,
        Some("timed_out") => EngineClose::TimedOut,
        other => anyhow::bail!(
            "The result of the workflow's Temporal run names no end AEGIS knows: {other:?}"
        ),
    };
    let text = |value: Option<&serde_json::Value>| -> Option<String> {
        value
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    };
    let reason = match close {
        EngineClose::Completed => None,
        _ => {
            let own = text(result.get("error"));
            own.or_else(|| text(result.pointer("/output/error")))
        }
    };
    Ok(EngineEnd {
        close,
        reason,
        final_blackboard: result
            .get("blackboard")
            .filter(|blackboard| blackboard.is_object())
            .cloned(),
        final_output: result
            .get("final_output")
            .filter(|output| !output.is_null())
            .cloned(),
    })
}

/// A failure's message followed by each cause's message, joined by ": ", as
/// the worker names its own failures.
fn failure_with_causes(failure: &Failure) -> Option<String> {
    let mut messages = Vec::new();
    let mut current = Some(failure);
    while let Some(failure) = current {
        if messages.len() == 10 {
            break;
        }
        let message = failure.message.trim();
        if !message.is_empty() {
            messages.push(message);
        }
        current = failure.cause.as_deref();
    }
    (!messages.is_empty()).then(|| messages.join(": "))
}

/// What a workflow cancel did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CancelOutcome {
    /// Temporal was asked to cancel the open run.
    CancelRequested,
    /// Temporal runs nothing for the execution, so its record was ended as
    /// cancelled (or was already terminal and is left as it is).
    Ended,
}

/// Cancel a workflow execution (the `aegis.workflow.cancel` tool and
/// `POST /v1/workflows/executions/:id/cancel`).
pub(crate) async fn cancel_workflow_run(
    run_control: &dyn TemporalRunControl,
    workflow_execution_repo: &Arc<dyn WorkflowExecutionRepository>,
    event_bus: &Arc<EventBus>,
    run_agents: &Arc<dyn RunAgentsCanceller>,
    tenant_id: &TenantId,
    execution_id: ExecutionId,
    reason: &str,
) -> Result<CancelOutcome> {
    if run_control.run(execution_id).await? == TemporalRun::Open {
        run_control.request_cancel(execution_id, reason).await?;
        return Ok(CancelOutcome::CancelRequested);
    }

    // No open run will ever report an end, so the cancel ends the record.
    let execution = workflow_execution_repo
        .find_by_id_for_tenant(tenant_id, execution_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("Workflow execution not found: {}", execution_id.0))?;
    if matches!(
        execution.status,
        ExecutionStatus::Completed | ExecutionStatus::Failed | ExecutionStatus::Cancelled
    ) {
        // The cancel that wrote this end may have failed before it told it,
        // and nothing else would: it is told again, which does no harm. An
        // agent that could not be cancelled then is tried again here. In a
        // task of its own, so a caller that goes away leaves none untried.
        if execution.status == ExecutionStatus::Cancelled {
            event_bus.publish_workflow_event(WorkflowEvent::WorkflowExecutionCancelled {
                execution_id,
                cancelled_at: execution.last_transition_at,
            });
            let run_agents = run_agents.clone();
            tokio::spawn(async move { run_agents.cancel_agents_of(execution_id).await }).await?;
        }
        return Ok(CancelOutcome::Ended);
    }
    StandardCompleteWorkflowExecutionUseCase::new(
        workflow_execution_repo.clone(),
        event_bus.clone(),
    )
    .complete_execution_for_tenant(
        tenant_id,
        CompleteWorkflowExecutionRequest {
            execution_id: execution_id.to_string(),
            status: CompletionStatus::Cancelled,
            final_blackboard: None,
            final_output: None,
            error_reason: None,
            artifacts: None,
            final_state: None,
        },
    )
    .await?;
    Ok(CancelOutcome::Ended)
}

#[async_trait::async_trait]
impl aegis_orchestrator_core::application::ports::WorkflowExecutionControlPort
    for DaemonWorkflowExecutionControl
{
    async fn cancel_workflow_execution(
        &self,
        tenant_id: &aegis_orchestrator_core::domain::tenant::TenantId,
        execution_id: aegis_orchestrator_core::domain::execution::ExecutionId,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        // Tenant validation is performed in the handler via
        // `WorkflowExecutionRepository::find_by_id_for_tenant` before this port
        // is invoked; Temporal's workflow id does not encode the tenant, and
        // the record a cancel may end is read for this tenant only.
        cancel_workflow_run(
            &TemporalGrpcRunControl {
                config: &self.config,
            },
            &self.workflow_execution_repo,
            &self.event_bus,
            &self.run_agents,
            tenant_id,
            execution_id,
            "Cancelled via aegis.workflow.cancel tool",
        )
        .await
        .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.to_string().into() })?;
        Ok(())
    }

    async fn signal_workflow_execution(
        &self,
        _tenant_id: &aegis_orchestrator_core::domain::tenant::TenantId,
        execution_id: aegis_orchestrator_core::domain::execution::ExecutionId,
        response: &str,
        feedback: Option<&str>,
        answered_by: Option<&str>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let guard = self.temporal_client_container.read().await;
        let client = guard
            .as_ref()
            .ok_or_else(|| -> Box<dyn std::error::Error + Send + Sync> {
                "Temporal client not yet connected".into()
            })?
            .clone();
        drop(guard);
        client
            .send_human_signal(
                &execution_id.0.to_string(),
                response.to_string(),
                feedback,
                answered_by,
            )
            .await
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.to_string().into() })?;
        Ok(())
    }

    async fn remove_workflow_execution(
        &self,
        tenant_id: &aegis_orchestrator_core::domain::tenant::TenantId,
        execution_id: aegis_orchestrator_core::domain::execution::ExecutionId,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        // ITEM-1461 (ADR-097): the execution must be this tenant's before
        // anything is removed. Temporal's workflow id does not encode the
        // tenant, so the record is the only proof of ownership, and a caller
        // that skipped its own pre-flight check no longer reaches the delete.
        match self
            .workflow_execution_repo
            .find_by_id_for_tenant(tenant_id, execution_id)
            .await
        {
            Ok(Some(run)) if !run.status.has_ended() => {
                return Err(
                    aegis_orchestrator_core::domain::execution::ExecutionError::NotEnded.into(),
                );
            }
            Ok(Some(_)) => {}
            Ok(None) => {
                return Err(format!(
                    "workflow execution {} not found for this tenant",
                    execution_id.0
                )
                .into())
            }
            Err(e) => return Err(e.to_string().into()),
        }

        let namespace = temporal_namespace(&self.config)
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.to_string().into() })?;
        let mut client = connect_temporal_workflow_client(&self.config)
            .await
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.to_string().into() })?;
        let request = DeleteWorkflowExecutionRequest {
            namespace,
            workflow_execution: Some(TemporalWorkflowExecution {
                workflow_id: execution_id.0.to_string(),
                run_id: String::new(),
            }),
        };
        client
            .delete_workflow_execution(request)
            .await
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.to_string().into() })?;

        // The row goes too, on the daemon's own pool (ITEM-1461), and only
        // this tenant's.
        if let Some(pool) = &self.db_pool {
            PostgresWorkflowExecutionRepository::new(pool.clone())
                .delete_for_tenant(tenant_id, execution_id)
                .await
                .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> {
                    e.to_string().into()
                })?;
        }
        Ok(())
    }
}

/// Adapts the daemon's execution repository into the `AgentActivityPort`
/// expected by `ToolInvocationService` for `aegis.agent.logs`.
pub(crate) struct DaemonAgentActivity {
    pub(crate) execution_repo:
        Arc<dyn aegis_orchestrator_core::domain::repository::ExecutionRepository>,
}

#[async_trait::async_trait]
impl aegis_orchestrator_core::application::ports::AgentActivityPort for DaemonAgentActivity {
    async fn agent_logs_snapshot(
        &self,
        tenant_id: &aegis_orchestrator_core::domain::tenant::TenantId,
        agent_id: uuid::Uuid,
        shown: &aegis_orchestrator_core::application::run_access::RunsShown,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<serde_json::Value>, Box<dyn std::error::Error + Send + Sync>> {
        let agent_id = aegis_orchestrator_core::domain::agent::AgentId(agent_id);
        let Some(of) = shown.list_in(tenant_id, Some(agent_id)) else {
            return Ok(Vec::new());
        };
        let executions = self
            .execution_repo
            .list_rows(&of, false, limit, offset)
            .await
            .map_err(|e: aegis_orchestrator_core::domain::repository::RepositoryError| -> Box<dyn std::error::Error + Send + Sync> { e.to_string().into() })?;

        let entries: Vec<serde_json::Value> = executions
            .iter()
            .map(|e| {
                serde_json::json!({
                    "execution_id": e.id.0.to_string(),
                    "agent_id": e.agent_id.0.to_string(),
                    "status": format!("{:?}", e.status).to_lowercase(),
                    "started_at": e.started_at,
                    "ended_at": e.ended_at,
                    "iteration_count": e.iteration_count,
                })
            })
            .collect();
        Ok(entries)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use aegis_orchestrator_core::application::ended_runs::{EngineClose, EngineEnd};
    use aegis_orchestrator_core::domain::workflow::{
        StateKind, StateName, Workflow, WorkflowExecution, WorkflowMetadata, WorkflowSpec,
        WorkflowState,
    };
    use aegis_orchestrator_core::infrastructure::event_bus::DomainEvent;
    use aegis_orchestrator_core::infrastructure::repositories::InMemoryWorkflowExecutionRepository;
    use aegis_orchestrator_core::infrastructure::temporal_proto::temporal::api::common::v1::{
        Payload, Payloads,
    };
    use aegis_orchestrator_core::infrastructure::temporal_proto::temporal::api::failure::v1::Failure;
    use aegis_orchestrator_core::infrastructure::temporal_proto::temporal::api::history::v1::{
        history_event::Attributes, HistoryEvent, WorkflowExecutionCompletedEventAttributes,
        WorkflowExecutionFailedEventAttributes, WorkflowExecutionTerminatedEventAttributes,
    };
    use aegis_orchestrator_core::infrastructure::temporal_proto::temporal::api::workflow::v1::WorkflowExecutionInfo;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// The runs whose agents were asked to be cancelled, in order.
    #[derive(Default)]
    pub(crate) struct AskedAgents(Mutex<Vec<ExecutionId>>);

    impl AskedAgents {
        pub(crate) fn port() -> Arc<dyn RunAgentsCanceller> {
            Arc::new(Self::default())
        }
    }

    #[async_trait::async_trait]
    impl RunAgentsCanceller for AskedAgents {
        async fn cancel_agents_of(&self, run: ExecutionId) -> usize {
            self.0.lock().unwrap().push(run);
            1
        }
    }

    /// Temporal as the cancel sees it: a run that is open or gone, and every
    /// cancel request it was sent. Like Temporal, it answers a cancel of a
    /// gone run with success.
    struct FakeTemporal {
        run: TemporalRun,
        cancels: Mutex<Vec<ExecutionId>>,
    }

    impl FakeTemporal {
        fn new(run: TemporalRun) -> Self {
            Self {
                run,
                cancels: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl TemporalRunControl for FakeTemporal {
        async fn run(&self, _execution_id: ExecutionId) -> Result<TemporalRun> {
            Ok(self.run)
        }

        async fn request_cancel(&self, execution_id: ExecutionId, _reason: &str) -> Result<()> {
            self.cancels.lock().unwrap().push(execution_id);
            Ok(())
        }
    }

    fn one_state_workflow() -> Workflow {
        let mut states = HashMap::new();
        states.insert(
            StateName::new("EXECUTE_CODE").unwrap(),
            WorkflowState {
                kind: StateKind::System {
                    command: "echo".to_string(),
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
        Workflow::new(
            WorkflowMetadata {
                name: "cancel-test".to_string(),
                version: Some("1.0.0".to_string()),
                description: None,
                labels: HashMap::new(),
                annotations: HashMap::new(),
                input_schema: None,
                output_schema: None,
                output_template: None,
            },
            WorkflowSpec {
                initial_state: StateName::new("EXECUTE_CODE").unwrap(),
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

    async fn record(
        tenant_id: &TenantId,
        status: ExecutionStatus,
    ) -> (ExecutionId, Arc<dyn WorkflowExecutionRepository>) {
        let workflow = one_state_workflow();
        let execution_id = ExecutionId::new();
        let mut execution = WorkflowExecution::new(
            &workflow,
            execution_id,
            serde_json::json!({}),
            "aegis-system-operator".to_string(),
        );
        execution.status = status;
        let repo: Arc<dyn WorkflowExecutionRepository> =
            Arc::new(InMemoryWorkflowExecutionRepository::new());
        repo.save_for_tenant(tenant_id, &execution).await.unwrap();
        (execution_id, repo)
    }

    async fn status_of(
        repo: &Arc<dyn WorkflowExecutionRepository>,
        tenant_id: &TenantId,
        execution_id: ExecutionId,
    ) -> ExecutionStatus {
        repo.find_by_id_for_tenant(tenant_id, execution_id)
            .await
            .unwrap()
            .unwrap()
            .status
    }

    /// 6054290c: its Temporal run had ended, the record said running, and a
    /// cancel answered success without ending it. A cancel of an execution
    /// whose Temporal run is gone ends the record as cancelled.
    #[tokio::test]
    async fn cancel_of_an_execution_whose_temporal_run_is_gone_ends_the_record_as_cancelled() {
        let tenant_id = TenantId::consumer();
        let (execution_id, repo) = record(&tenant_id, ExecutionStatus::Running).await;
        let event_bus = Arc::new(EventBus::new(16));
        let mut receiver = event_bus.subscribe();
        let temporal = FakeTemporal::new(TemporalRun::Gone);

        let outcome = cancel_workflow_run(
            &temporal,
            &repo,
            &event_bus,
            &AskedAgents::port(),
            &tenant_id,
            execution_id,
            "test",
        )
        .await
        .unwrap();

        assert_eq!(
            status_of(&repo, &tenant_id, execution_id).await,
            ExecutionStatus::Cancelled
        );
        assert_eq!(outcome, CancelOutcome::Ended);
        match receiver.recv().await.unwrap() {
            DomainEvent::Workflow(WorkflowEvent::WorkflowExecutionCancelled {
                execution_id: published,
                ..
            }) => assert_eq!(published, execution_id),
            other => panic!("expected WorkflowExecutionCancelled, got {other:?}"),
        }
    }

    /// An open run is Temporal's to cancel; the record waits for its end.
    #[tokio::test]
    async fn cancel_of_an_open_temporal_run_requests_its_cancellation() {
        let tenant_id = TenantId::consumer();
        let (execution_id, repo) = record(&tenant_id, ExecutionStatus::Running).await;
        let event_bus = Arc::new(EventBus::new(16));
        let temporal = FakeTemporal::new(TemporalRun::Open);

        let outcome = cancel_workflow_run(
            &temporal,
            &repo,
            &event_bus,
            &AskedAgents::port(),
            &tenant_id,
            execution_id,
            "test",
        )
        .await
        .unwrap();

        assert_eq!(outcome, CancelOutcome::CancelRequested);
        assert_eq!(*temporal.cancels.lock().unwrap(), vec![execution_id]);
        assert_eq!(
            status_of(&repo, &tenant_id, execution_id).await,
            ExecutionStatus::Running
        );
    }

    /// A record that has already ended is left as it is.
    #[tokio::test]
    async fn cancel_of_a_gone_run_leaves_a_terminal_record_as_it_is() {
        let tenant_id = TenantId::consumer();
        let (execution_id, repo) = record(&tenant_id, ExecutionStatus::Failed).await;
        let event_bus = Arc::new(EventBus::new(16));
        let mut receiver = event_bus.subscribe();
        let temporal = FakeTemporal::new(TemporalRun::Gone);

        cancel_workflow_run(
            &temporal,
            &repo,
            &event_bus,
            &AskedAgents::port(),
            &tenant_id,
            execution_id,
            "test",
        )
        .await
        .unwrap();

        assert_eq!(
            status_of(&repo, &tenant_id, execution_id).await,
            ExecutionStatus::Failed
        );
        assert!(receiver.try_recv().is_err(), "no event is published");
    }

    /// A cancel of a run that already reads cancelled tries its agents again:
    /// one may have been left at work. It tells the end again too, for the
    /// first cancel may have written it and failed before it told it. A run
    /// that ended in another way is left as it is, and so are its agents.
    #[tokio::test]
    async fn cancelling_a_cancelled_run_again_tries_its_agents_and_tells_its_end_again() {
        let tenant_id = TenantId::consumer();
        let event_bus = Arc::new(EventBus::new(16));
        let mut receiver = event_bus.subscribe();
        let temporal = FakeTemporal::new(TemporalRun::Gone);
        for (status, tried) in [
            (ExecutionStatus::Cancelled, true),
            (ExecutionStatus::Failed, false),
            (ExecutionStatus::Completed, false),
        ] {
            let (execution_id, repo) = record(&tenant_id, status.clone()).await;
            let asked = Arc::new(AskedAgents::default());
            let run_agents: Arc<dyn RunAgentsCanceller> = asked.clone();

            let outcome = cancel_workflow_run(
                &temporal,
                &repo,
                &event_bus,
                &run_agents,
                &tenant_id,
                execution_id,
                "test",
            )
            .await
            .unwrap();

            assert_eq!(outcome, CancelOutcome::Ended);
            let expected: Vec<_> = tried.then_some(execution_id).into_iter().collect();
            assert_eq!(*asked.0.lock().unwrap(), expected, "{status:?}");
            let told: Vec<_> = std::iter::from_fn(|| receiver.try_recv().ok())
                .map(|event| match event {
                    DomainEvent::Workflow(WorkflowEvent::WorkflowExecutionCancelled {
                        execution_id,
                        ..
                    }) => execution_id,
                    other => panic!("expected WorkflowExecutionCancelled, got {other:?}"),
                })
                .collect();
            assert_eq!(told, expected, "{status:?}");
        }
    }

    /// zaru ITEM-2062: a run Temporal closed is told apart from one it does
    /// not know, and names the very run that closed.
    #[test]
    fn a_describe_answer_tells_a_closed_run_from_one_temporal_does_not_know() {
        let mut closed = described(WorkflowExecutionStatus::Completed);
        let info = closed.workflow_execution_info.as_mut().unwrap();
        info.execution = Some(TemporalWorkflowExecution {
            workflow_id: "run".to_string(),
            run_id: "first-try".to_string(),
        });
        let closed = described_run(Ok(closed)).unwrap();
        let run_id = "first-try".to_string();
        assert_eq!(closed, Described::Closed { run_id });
        for status in [
            WorkflowExecutionStatus::Running,
            WorkflowExecutionStatus::Paused,
        ] {
            assert_eq!(
                described_run(Ok(described(status))).unwrap(),
                Described::Open,
                "{status:?}"
            );
        }
        assert_eq!(
            described_run(Err(tonic::Status::not_found("workflow not found"))).unwrap(),
            Described::Unknown
        );
        assert!(described_run(Err(tonic::Status::unavailable("down"))).is_err());
        let no_namespace = tonic::Status::not_found("Namespace aegis is not found.");
        assert!(
            described_run(Err(no_namespace)).is_err(),
            "a namespace that is not there says nothing of the run"
        );
    }

    fn close_event(attributes: Attributes) -> HistoryEvent {
        HistoryEvent {
            attributes: Some(attributes),
            ..Default::default()
        }
    }

    /// A run the worker returned from, with `result` as the worker wrote it.
    fn returned(result: serde_json::Value) -> HistoryEvent {
        close_event(Attributes::WorkflowExecutionCompletedEventAttributes(
            WorkflowExecutionCompletedEventAttributes {
                result: Some(Payloads {
                    payloads: vec![Payload {
                        data: serde_json::to_vec(&result).unwrap(),
                        ..Default::default()
                    }],
                }),
                ..Default::default()
            },
        ))
    }

    fn ended(close: EngineClose, reason: Option<&str>) -> EngineEnd {
        EngineEnd {
            close,
            reason: reason.map(str::to_string),
            final_blackboard: None,
            final_output: None,
        }
    }

    /// zaru ITEM-2062: the worker returns from a run it failed or cancelled
    /// itself, so Temporal holds such a run as completed. How it ended, and
    /// what it ended with, is in the result the worker returned
    /// (`aegis-temporal-worker`, `src/workflows/aegis-workflow.ts`).
    #[test]
    fn a_run_the_worker_returned_from_ended_as_its_result_says() {
        let blackboard = serde_json::json!({"CHECK": {"status": "success"}});
        assert_eq!(
            engine_end_from_close(Some(&returned(serde_json::json!({
                "status": "completed",
                "iterations": 1,
                "blackboard": blackboard,
                "final_output": {"answer": 42},
            }))))
            .unwrap(),
            EngineEnd {
                close: EngineClose::Completed,
                reason: None,
                final_blackboard: Some(blackboard.clone()),
                final_output: Some(serde_json::json!({"answer": 42})),
            }
        );
        assert_eq!(
            engine_end_from_close(Some(&returned(serde_json::json!({
                "status": "failed",
                "error": "the check did not pass",
                "blackboard": blackboard,
            }))))
            .unwrap(),
            EngineEnd {
                final_blackboard: Some(blackboard),
                ..ended(EngineClose::Failed, Some("the check did not pass"))
            }
        );
        assert_eq!(
            engine_end_from_close(Some(&returned(serde_json::json!({
                "status": "failed",
                "output": {"error": "exit code 1"},
            }))))
            .unwrap(),
            ended(EngineClose::Failed, Some("exit code 1"))
        );
        assert_eq!(
            engine_end_from_close(Some(&returned(serde_json::json!({
                "status": "cancelled",
                "error": "superseded by a newer run",
            }))))
            .unwrap(),
            ended(EngineClose::Cancelled, Some("superseded by a newer run"))
        );
        // The worker's result type names this end too (`src/types.ts`,
        // `WorkflowResult`).
        assert_eq!(
            engine_end_from_close(Some(&returned(serde_json::json!({
                "status": "timed_out",
                "error": "over its limit",
            }))))
            .unwrap(),
            ended(EngineClose::TimedOut, Some("over its limit"))
        );
        for unsaid in [
            serde_json::json!({"status": "paused"}),
            serde_json::json!({"blackboard": {}}),
            serde_json::json!("completed"),
        ] {
            assert!(
                engine_end_from_close(Some(&returned(unsaid.clone()))).is_err(),
                "a result that names no end AEGIS knows says nothing of the run: {unsaid}"
            );
        }
        assert!(
            engine_end_from_close(Some(&close_event(
                Attributes::WorkflowExecutionCompletedEventAttributes(Default::default())
            )))
            .is_err(),
            "a completed run without a result says nothing of how it ended"
        );
    }

    /// A run Temporal closed itself ends as Temporal closed it, for its reason.
    #[test]
    fn a_run_temporal_closed_itself_ended_as_its_closing_event_says() {
        let failed = close_event(Attributes::WorkflowExecutionFailedEventAttributes(
            WorkflowExecutionFailedEventAttributes {
                failure: Some(Failure {
                    message: "Activity task failed".to_string(),
                    cause: Some(Box::new(Failure {
                        message: "event 9 was refused".to_string(),
                        ..Default::default()
                    })),
                    ..Default::default()
                }),
                ..Default::default()
            },
        ));
        let end = engine_end_from_close(Some(&failed)).unwrap();
        let said = "Activity task failed: event 9 was refused";
        assert_eq!(end, ended(EngineClose::Failed, Some(said)));
        assert_eq!(
            engine_end_from_close(Some(&close_event(
                Attributes::WorkflowExecutionFailedEventAttributes(Default::default())
            )))
            .unwrap(),
            ended(EngineClose::Failed, None)
        );
        assert_eq!(
            engine_end_from_close(Some(&close_event(
                Attributes::WorkflowExecutionCanceledEventAttributes(Default::default())
            )))
            .unwrap(),
            ended(EngineClose::Cancelled, None)
        );
        assert_eq!(
            engine_end_from_close(Some(&close_event(
                Attributes::WorkflowExecutionTimedOutEventAttributes(Default::default())
            )))
            .unwrap(),
            ended(EngineClose::TimedOut, None)
        );
        let terminated = WorkflowExecutionTerminatedEventAttributes {
            reason: "maintenance".to_string(),
            ..Default::default()
        };
        let terminated = Attributes::WorkflowExecutionTerminatedEventAttributes(terminated);
        let end = engine_end_from_close(Some(&close_event(terminated))).unwrap();
        assert_eq!(end, ended(EngineClose::Terminated, Some("maintenance")));
        assert!(
            engine_end_from_close(None).is_err(),
            "no closing event says nothing of the run"
        );
        assert!(engine_end_from_close(Some(&HistoryEvent::default())).is_err());
        assert!(
            engine_end_from_close(Some(&close_event(
                Attributes::WorkflowExecutionContinuedAsNewEventAttributes(Default::default())
            )))
            .is_err(),
            "a run that went on as a new one has not ended"
        );
    }

    fn described(status: WorkflowExecutionStatus) -> DescribeWorkflowExecutionResponse {
        DescribeWorkflowExecutionResponse {
            workflow_execution_info: Some(WorkflowExecutionInfo {
                status: status as i32,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn a_describe_answer_names_the_run_open_or_gone() {
        for (status, run) in [
            (WorkflowExecutionStatus::Running, TemporalRun::Open),
            (WorkflowExecutionStatus::Paused, TemporalRun::Open),
            (WorkflowExecutionStatus::Completed, TemporalRun::Gone),
            (WorkflowExecutionStatus::Failed, TemporalRun::Gone),
            (WorkflowExecutionStatus::Canceled, TemporalRun::Gone),
            (WorkflowExecutionStatus::Terminated, TemporalRun::Gone),
            (WorkflowExecutionStatus::TimedOut, TemporalRun::Gone),
        ] {
            assert_eq!(
                temporal_run_from_describe(Ok(described(status))).unwrap(),
                run,
                "{status:?}"
            );
        }
        assert_eq!(
            temporal_run_from_describe(Err(tonic::Status::not_found("workflow not found")))
                .unwrap(),
            TemporalRun::Gone
        );
        assert!(temporal_run_from_describe(Err(tonic::Status::unavailable("down"))).is_err());
        assert!(
            temporal_run_from_describe(Err(tonic::Status::not_found(
                "Namespace aegis is not found."
            )))
            .is_err(),
            "a namespace that is not there says nothing of the run"
        );
        for unsaid in [
            DescribeWorkflowExecutionResponse::default(),
            described(WorkflowExecutionStatus::Unspecified),
        ] {
            assert!(
                temporal_run_from_describe(Ok(unsaid)).is_err(),
                "an answer without a status says nothing of the run"
            );
        }
    }

    /// Regression (ITEM-1461, ADR-025/ADR-097): `remove_workflow_execution`
    /// ignored its tenant, deleting the Temporal run and the row by id alone.
    /// Tenant B naming tenant A's execution id is refused not-found before
    /// anything is removed, and A's record stays.
    #[tokio::test]
    async fn remove_of_another_tenants_workflow_execution_is_refused_and_removes_nothing() {
        let owner = TenantId::consumer();
        let other = TenantId::new("t-other".to_string()).unwrap();
        let (execution_id, repo) = record(&owner, ExecutionStatus::Completed).await;
        let control = DaemonWorkflowExecutionControl {
            config: NodeConfigManifest::default(),
            temporal_client_container: Arc::new(tokio::sync::RwLock::new(None)),
            workflow_execution_repo: repo.clone(),
            event_bus: Arc::new(EventBus::new(16)),
            run_agents: AskedAgents::port(),
            db_pool: None,
        };

        let err = aegis_orchestrator_core::application::ports::WorkflowExecutionControlPort::remove_workflow_execution(
            &control,
            &other,
            execution_id,
        )
        .await
        .expect_err("another tenant's execution is not removable");
        assert!(
            err.to_string().contains("not found for this tenant"),
            "refusal: {err}"
        );
        assert!(
            repo.find_by_id_for_tenant(&owner, execution_id)
                .await
                .unwrap()
                .is_some(),
            "the owner's record is untouched"
        );
    }

    /// The record of a run goes only after the run has ended.
    #[tokio::test]
    async fn remove_of_a_workflow_execution_that_has_not_ended_is_refused() {
        let tenant_id = TenantId::consumer();
        for status in [ExecutionStatus::Pending, ExecutionStatus::Running] {
            let (execution_id, repo) = record(&tenant_id, status).await;
            let control = DaemonWorkflowExecutionControl {
                config: NodeConfigManifest::default(),
                temporal_client_container: Arc::new(tokio::sync::RwLock::new(None)),
                workflow_execution_repo: repo.clone(),
                event_bus: Arc::new(EventBus::new(16)),
                run_agents: AskedAgents::port(),
                db_pool: None,
            };

            let refused = aegis_orchestrator_core::application::ports::WorkflowExecutionControlPort::remove_workflow_execution(
                &control,
                &tenant_id,
                execution_id,
            )
            .await
            .expect_err("a run that has not ended keeps its record");
            assert_eq!(
                refused.to_string(),
                "The run has not ended yet. Cancel it first."
            );
            assert!(repo
                .find_by_id_for_tenant(&tenant_id, execution_id)
                .await
                .unwrap()
                .is_some());
        }
    }

    /// The snapshot of an agent's runs holds those its reader is shown,
    /// counted before the limit and the offset.
    #[tokio::test]
    async fn an_agents_snapshot_holds_the_runs_its_reader_is_shown() {
        use aegis_orchestrator_core::application::ports::AgentActivityPort;
        use aegis_orchestrator_core::application::run_access::RunsShown;
        use aegis_orchestrator_core::domain::agent::AgentId;
        use aegis_orchestrator_core::domain::execution::{Execution, ExecutionInput};
        use aegis_orchestrator_core::domain::repository::ExecutionRepository;
        use aegis_orchestrator_core::infrastructure::repositories::InMemoryExecutionRepository;

        let company = TenantId::from_realm_slug("acme").unwrap();
        let agent = AgentId::new();
        let repo = Arc::new(InMemoryExecutionRepository::new());
        let mut own = Vec::new();
        // The reader's two runs are older than the colleague's fifty.
        for minute in 0..52 {
            let input = ExecutionInput {
                intent: Some("work".to_string()),
                input: serde_json::json!({}),
                workspace_volume_id: None,
                workspace_volume_mount_path: None,
                workspace_remote_path: None,
                workflow_execution_id: None,
                attachments: Vec::new(),
            };
            let mut run = Execution::new(agent, input, 1, "zaru-free".to_string());
            let starter = if minute < 2 { "me" } else { "colleague" };
            run.initiating_user_sub = Some(starter.to_string());
            run.started_at = chrono::DateTime::from_timestamp(1_760_000_000 + 60 * minute, 0)
                .expect("an instant");
            repo.save_for_tenant(&company, &run).await.unwrap();
            if minute < 2 {
                own.insert(0, run.id.0.to_string());
            }
        }
        let activity = DaemonAgentActivity {
            execution_repo: repo,
        };
        let started_by = |person: &str| RunsShown::StartedBy(person.to_string());
        for (shown, limit, offset, expected) in [
            (started_by("me"), 50, 0, own.clone()),
            (started_by("me"), 1, 1, own[1..].to_vec()),
            (started_by("somebody-else"), 50, 0, Vec::new()),
            (RunsShown::Every, 2, 50, own.clone()),
            (RunsShown::NoRun, 50, 0, Vec::new()),
        ] {
            let listed: Vec<String> = activity
                .agent_logs_snapshot(&company, agent.0, &shown, limit, offset)
                .await
                .expect("the snapshot")
                .iter()
                .map(|run| run["execution_id"].as_str().expect("an id").to_string())
                .collect();
            assert_eq!(listed, expected, "{shown:?}, {limit} after {offset}");
        }
    }

    /// ITEM-1461 (AEGIS ADR-025): removing a workflow execution's row runs on
    /// the daemon's own pool, the one its repositories use. This module opens
    /// no connection pool of its own: a pool per call holds a connection the
    /// pool's limits never count and is never closed.
    #[test]
    fn the_remove_path_opens_no_pool_of_its_own() {
        let source = include_str!("ports.rs");
        assert!(
            !source.contains(concat!("PgPool", "Options")),
            "ports.rs opens a connection pool of its own"
        );
        assert!(
            !source.contains(concat!(".connect(", "&database_url)")),
            "ports.rs connects to the database URL itself"
        );
    }
}

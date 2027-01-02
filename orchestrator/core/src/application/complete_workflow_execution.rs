// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Complete Workflow Execution Use Case
//!
//! Application service for completing workflow executions and triggering post-execution activities.
//!
//! # DDD Pattern: Application Service
//!
//! - **Layer:** Application
//! - **Responsibility:** Handle workflow completion, persist final state, trigger learning
//! - **Collaborators:**
//!   - Domain: WorkflowExecution aggregate updates
//!   - Infrastructure: WorkflowExecutionRepository, EventBus, CortexService
//!
//! # Flow
//!
//! 1. Load workflow execution from repository
//! 2. Update status to completed/failed
//! 3. Write the end to the repository, only when the record has none yet:
//!    the first end of a run stays
//! 4. Publish the run's end, when this call wrote it. A write that answers an
//!    error may have been kept all the same: the record is read back, and an
//!    end that stands there is published
//! 5. If had refinements: trigger Cortex pattern learning
//!
//! # Architecture
//!
//! - **Layer:** Application Layer
//! - **Purpose:** Implements internal responsibilities for complete workflow execution

use crate::domain::execution::ExecutionId;
use crate::domain::execution::ExecutionStatus;
use crate::domain::repository::WorkflowExecutionRepository;
use crate::domain::tenant::TenantId;
use crate::domain::workflow::StateName;
use crate::infrastructure::event_bus::EventBus;
use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::Utc;
use std::sync::Arc;
use tracing::info;

/// Workflow execution completion status
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionStatus {
    Success,
    Failed,
    Cancelled,
}

/// Workflow execution completion request
#[derive(Debug, Clone)]
pub struct CompleteWorkflowExecutionRequest {
    pub execution_id: String,
    pub status: CompletionStatus,
    pub final_blackboard: Option<serde_json::Value>,
    pub final_output: Option<serde_json::Value>,
    pub error_reason: Option<String>,
    pub artifacts: Option<serde_json::Value>,
    /// The last FSM state the workflow actually executed (e.g. "EXECUTE_CODE").
    /// When present, `WorkflowExecution.current_state` is updated so that the
    /// persisted execution reflects the true final state rather than a stale
    /// mid-execution snapshot.
    pub final_state: Option<String>,
}

/// Completed workflow execution response
#[derive(Debug, Clone)]
pub struct CompletedWorkflowExecution {
    pub execution_id: String,
    pub status: String,
    pub completed_at: chrono::DateTime<chrono::Utc>,
}

/// Complete Workflow Execution Use Case
#[async_trait]
pub trait CompleteWorkflowExecutionUseCase: Send + Sync {
    /// End a workflow execution of `tenant_id`. A run ends once: when its
    /// record already has an end, that end stays, nothing is published or
    /// counted, and the answer names the end that stands. On an error the end
    /// may stand and not be told: whoever asks again sees to that.
    async fn complete_execution_for_tenant(
        &self,
        tenant_id: &TenantId,
        request: CompleteWorkflowExecutionRequest,
    ) -> Result<CompletedWorkflowExecution>;

    /// Complete a workflow execution
    ///
    /// # Arguments
    ///
    /// * `request` - Completion request with final state
    ///
    /// # Returns
    ///
    /// Completion confirmation
    ///
    /// # Errors
    ///
    /// - ExecutionNotFound: Specified execution_id doesn't exist
    /// - PersistenceError: Database save failed
    async fn complete_execution(
        &self,
        request: CompleteWorkflowExecutionRequest,
    ) -> Result<CompletedWorkflowExecution> {
        self.complete_execution_for_tenant(&TenantId::consumer(), request)
            .await
    }
}

/// Standard implementation of CompleteWorkflowExecutionUseCase
pub struct StandardCompleteWorkflowExecutionUseCase {
    execution_repository: Arc<dyn WorkflowExecutionRepository>,
    event_bus: Arc<EventBus>,
}

impl StandardCompleteWorkflowExecutionUseCase {
    pub fn new(
        execution_repository: Arc<dyn WorkflowExecutionRepository>,
        event_bus: Arc<EventBus>,
    ) -> Self {
        Self {
            execution_repository,
            event_bus,
        }
    }

    /// Whether the run's record can be read and has ended as `status`.
    async fn stands(
        &self,
        tenant_id: &TenantId,
        execution_id: ExecutionId,
        status: &ExecutionStatus,
    ) -> bool {
        let record = self
            .execution_repository
            .find_by_id_for_tenant(tenant_id, execution_id)
            .await;
        matches!(record, Ok(Some(run)) if run.status == *status)
    }
}

#[async_trait]
impl CompleteWorkflowExecutionUseCase for StandardCompleteWorkflowExecutionUseCase {
    async fn complete_execution_for_tenant(
        &self,
        tenant_id: &TenantId,
        request: CompleteWorkflowExecutionRequest,
    ) -> Result<CompletedWorkflowExecution> {
        info!(
            tenant_id = %tenant_id,
            execution_id = %request.execution_id,
            status = ?request.status,
            "Completing workflow execution"
        );

        // Step 1: Parse execution ID
        let execution_id = ExecutionId(
            uuid::Uuid::parse_str(&request.execution_id)
                .context("Invalid execution_id format (not a UUID)")?,
        );

        // Step 2: Load execution from repository
        let mut execution = self
            .execution_repository
            .find_by_id_for_tenant(tenant_id, execution_id)
            .await
            .context("Failed to query execution repository")?
            .ok_or_else(|| {
                anyhow::anyhow!("Workflow execution not found: {}", request.execution_id)
            })?;

        // Step 3: Update execution status
        let final_status = match request.status {
            CompletionStatus::Success => ExecutionStatus::Completed,
            CompletionStatus::Failed => ExecutionStatus::Failed,
            CompletionStatus::Cancelled => ExecutionStatus::Cancelled,
        };

        let final_status_str = format!("{final_status:?}").to_lowercase();
        execution.status = final_status;
        let completed_at = Utc::now();

        // Step 3b: Update current_state to the final FSM state if provided
        if let Some(ref final_state) = request.final_state {
            let state_name = StateName::new(final_state.clone())
                .context("Invalid final_state name in completion request")?;
            execution.transition_to(state_name);
        }

        // Step 4: Merge final blackboard state if provided
        if let Some(blackboard_json) = request.final_blackboard {
            if let Ok(blackboard_map) = serde_json::from_value::<
                std::collections::HashMap<String, serde_json::Value>,
            >(blackboard_json)
            {
                for (key, value) in blackboard_map {
                    execution.blackboard.set(key, value);
                }
            }
        }

        // Step 4b: Store final structured output if provided
        if request.final_output.is_some() {
            execution.final_output = request.final_output;
        }

        // Step 5: Write the end, unless the record has one already. Another
        // writer may have ended the run since step 2 read it, on this server
        // or on another, so the store decides in the write itself.
        let wrote = match self
            .execution_repository
            .save_end(tenant_id, &execution)
            .await
        {
            Ok(wrote) => wrote,
            // The store may have kept the end and lost only its answer. Where
            // another writer ended the run the same way meanwhile, the end is
            // told twice, which does no harm; one never told would.
            Err(error) => {
                if !self
                    .stands(tenant_id, execution_id, &execution.status)
                    .await
                {
                    return Err(error).context("Failed to persist execution to repository");
                }
                true
            }
        };
        if !wrote {
            let Some(standing) = self
                .execution_repository
                .find_by_id_for_tenant(tenant_id, execution_id)
                .await
                .context("Failed to query execution repository")?
            else {
                anyhow::bail!("Workflow execution not found: {}", request.execution_id);
            };
            if !matches!(
                standing.status,
                ExecutionStatus::Completed | ExecutionStatus::Failed | ExecutionStatus::Cancelled
            ) {
                anyhow::bail!(
                    "Workflow execution {} was not ended: its record was not written",
                    request.execution_id
                );
            }
            info!(
                tenant_id = %tenant_id,
                execution_id = %request.execution_id,
                asked = ?request.status,
                stands = ?standing.status,
                "Workflow execution had already ended; its first end stays"
            );
            return Ok(CompletedWorkflowExecution {
                execution_id: request.execution_id,
                status: format!("{:?}", standing.status).to_lowercase(),
                completed_at: standing.last_transition_at,
            });
        }

        // Step 6: Publish domain event
        let event = match request.status {
            CompletionStatus::Success => {
                crate::domain::events::WorkflowEvent::WorkflowExecutionCompleted {
                    execution_id,
                    final_blackboard: serde_json::to_value(execution.blackboard.data())
                        .unwrap_or(serde_json::Value::Null),
                    artifacts: request.artifacts,
                    completed_at,
                }
            }
            CompletionStatus::Failed => {
                crate::domain::events::WorkflowEvent::WorkflowExecutionFailed {
                    execution_id,
                    reason: request
                        .error_reason
                        .unwrap_or_else(|| "workflow execution failed".to_string()),
                    failed_at: completed_at,
                }
            }
            CompletionStatus::Cancelled => {
                crate::domain::events::WorkflowEvent::WorkflowExecutionCancelled {
                    execution_id,
                    cancelled_at: completed_at,
                }
            }
        };
        self.event_bus.publish_workflow_event(event);

        // Step 6b: Record Prometheus metrics (ADR-058, BC-3)
        let metrics_status = match request.status {
            CompletionStatus::Success => "completed",
            CompletionStatus::Failed => "failed",
            CompletionStatus::Cancelled => "cancelled",
        };
        metrics::counter!("aegis_workflow_executions_total", "status" => metrics_status)
            .increment(1);
        metrics::gauge!("aegis_workflow_executions_active").decrement(1.0);

        // Step 7: If execution had failures/refinements, trigger Cortex learning
        // This would be handled by event subscribers in a separate service
        // (Pattern learning is event-driven, not synchronous)

        Ok(CompletedWorkflowExecution {
            execution_id: request.execution_id,
            status: final_status_str,
            completed_at,
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::domain::events::WorkflowEvent;
    use crate::domain::execution::ExecutionId;
    use crate::domain::repository::WorkflowExecutionRepository;
    use crate::domain::tenant::TenantId;
    use crate::domain::workflow::{
        StateKind, StateName, TransitionCondition, TransitionRule, Workflow, WorkflowExecution,
        WorkflowMetadata, WorkflowSpec, WorkflowState,
    };
    use crate::infrastructure::event_bus::DomainEvent;
    use crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository;
    use serde_json::json;
    use std::collections::HashMap;

    fn build_test_workflow(name: &str) -> Workflow {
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
                cache: None,
                artifacts: None,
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
                cache: None,
                artifacts: None,
                environment: None,
            },
        );

        Workflow::new(
            WorkflowMetadata {
                name: name.to_string(),
                version: Some("1.0.0".to_string()),
                description: None,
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

    pub(crate) async fn seed_execution(
        repo: &InMemoryWorkflowExecutionRepository,
        tenant_id: &TenantId,
        workflow_name: &str,
    ) -> ExecutionId {
        let workflow = build_test_workflow(workflow_name);
        let execution_id = ExecutionId::new();
        let mut execution = WorkflowExecution::new(
            &workflow,
            execution_id,
            json!({"task":"x"}),
            "aegis-system-operator".to_string(),
        );
        execution.blackboard.set("existing", json!("keep"));
        repo.save_for_tenant(tenant_id, &execution).await.unwrap();
        execution_id
    }

    #[tokio::test]
    async fn complete_execution_updates_status_merges_blackboard_and_publishes_event() {
        let repo = Arc::new(InMemoryWorkflowExecutionRepository::new());
        let tenant_id = TenantId::consumer();
        let execution_id = seed_execution(&repo, &tenant_id, "complete-success").await;
        let event_bus = Arc::new(EventBus::new(32));
        let mut receiver = event_bus.subscribe();

        let service = StandardCompleteWorkflowExecutionUseCase::new(repo.clone(), event_bus);
        let response = service
            .complete_execution_for_tenant(
                &tenant_id,
                CompleteWorkflowExecutionRequest {
                    execution_id: execution_id.to_string(),
                    status: CompletionStatus::Success,
                    final_blackboard: Some(json!({
                        "existing": "updated",
                        "new_key": 42
                    })),
                    final_output: None,
                    error_reason: None,
                    artifacts: Some(json!({"report":"ok"})),
                    final_state: None,
                },
            )
            .await
            .unwrap();

        assert_eq!(response.status, "completed");

        let saved = repo
            .find_by_id_for_tenant(&tenant_id, execution_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.status, ExecutionStatus::Completed);
        assert_eq!(saved.blackboard.get("existing"), Some(&json!("updated")));
        assert_eq!(saved.blackboard.get("new_key"), Some(&json!(42)));

        match receiver.recv().await.unwrap() {
            DomainEvent::Workflow(WorkflowEvent::WorkflowExecutionCompleted {
                execution_id: eid,
                final_blackboard,
                artifacts,
                ..
            }) => {
                assert_eq!(eid, execution_id);
                assert_eq!(final_blackboard.get("new_key"), Some(&json!(42)));
                assert_eq!(artifacts, Some(json!({"report":"ok"})));
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn complete_execution_handles_failed_status_and_non_object_blackboard() {
        let repo = Arc::new(InMemoryWorkflowExecutionRepository::new());
        let tenant_id = TenantId::consumer();
        let execution_id = seed_execution(&repo, &tenant_id, "complete-failure").await;
        let event_bus = Arc::new(EventBus::new(8));
        let mut receiver = event_bus.subscribe();
        let service = StandardCompleteWorkflowExecutionUseCase::new(repo.clone(), event_bus);

        let response = service
            .complete_execution_for_tenant(
                &tenant_id,
                CompleteWorkflowExecutionRequest {
                    execution_id: execution_id.to_string(),
                    status: CompletionStatus::Failed,
                    final_blackboard: Some(json!(["not", "an", "object"])),
                    final_output: None,
                    error_reason: Some("boom".to_string()),
                    artifacts: None,
                    final_state: None,
                },
            )
            .await
            .unwrap();

        assert_eq!(response.status, "failed");
        let saved = repo
            .find_by_id_for_tenant(&tenant_id, execution_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.status, ExecutionStatus::Failed);
        assert_eq!(saved.blackboard.get("existing"), Some(&json!("keep")));

        match receiver.recv().await.unwrap() {
            DomainEvent::Workflow(WorkflowEvent::WorkflowExecutionFailed {
                execution_id: eid,
                reason,
                ..
            }) => {
                assert_eq!(eid, execution_id);
                assert_eq!(reason, "boom");
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn complete_execution_rejects_invalid_execution_id_format() {
        let service = StandardCompleteWorkflowExecutionUseCase::new(
            Arc::new(InMemoryWorkflowExecutionRepository::new()),
            Arc::new(EventBus::new(8)),
        );

        let err = service
            .complete_execution(CompleteWorkflowExecutionRequest {
                execution_id: "not-a-uuid".to_string(),
                status: CompletionStatus::Cancelled,
                final_blackboard: None,
                final_output: None,
                error_reason: None,
                artifacts: None,
                final_state: None,
            })
            .await
            .unwrap_err();

        assert!(err
            .to_string()
            .contains("Invalid execution_id format (not a UUID)"));
    }

    #[tokio::test]
    async fn complete_execution_returns_not_found_for_unknown_execution() {
        let service = StandardCompleteWorkflowExecutionUseCase::new(
            Arc::new(InMemoryWorkflowExecutionRepository::new()),
            Arc::new(EventBus::new(8)),
        );

        let missing = ExecutionId::new().to_string();
        let err = service
            .complete_execution(CompleteWorkflowExecutionRequest {
                execution_id: missing.clone(),
                status: CompletionStatus::Cancelled,
                final_blackboard: None,
                final_output: None,
                error_reason: None,
                artifacts: None,
                final_state: None,
            })
            .await
            .unwrap_err();

        assert!(err
            .to_string()
            .contains(&format!("Workflow execution not found: {missing}")));
    }

    #[tokio::test]
    async fn complete_execution_respects_explicit_tenant_scope() {
        let repo = Arc::new(InMemoryWorkflowExecutionRepository::new());
        let tenant_id = TenantId::from_string("tenant-alpha").unwrap();
        let execution_id = seed_execution(&repo, &tenant_id, "complete-tenant").await;
        let service =
            StandardCompleteWorkflowExecutionUseCase::new(repo.clone(), Arc::new(EventBus::new(8)));

        service
            .complete_execution_for_tenant(
                &tenant_id,
                CompleteWorkflowExecutionRequest {
                    execution_id: execution_id.to_string(),
                    status: CompletionStatus::Cancelled,
                    final_blackboard: Some(json!({"tenant": "alpha"})),
                    final_output: None,
                    error_reason: None,
                    artifacts: None,
                    final_state: None,
                },
            )
            .await
            .unwrap();

        let saved = repo
            .find_by_id_for_tenant(&tenant_id, execution_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.status, ExecutionStatus::Cancelled);
        assert_eq!(saved.blackboard.get("tenant"), Some(&json!("alpha")));
        let other_tenant = TenantId::from_string("tenant-beta").unwrap();
        assert!(
            repo.find_by_id_for_tenant(&other_tenant, execution_id)
                .await
                .unwrap()
                .is_none(),
            "cross-tenant lookup should not see executions from a different tenant"
        );
    }

    #[tokio::test]
    async fn complete_execution_updates_current_state_to_final_state() {
        // Regression: completing a workflow used to leave current_state at its
        // mid-execution value (e.g. "START") instead of advancing to the final
        // FSM state reported by the Temporal worker.
        let repo = Arc::new(InMemoryWorkflowExecutionRepository::new());
        let tenant_id = TenantId::consumer();
        let execution_id = seed_execution(&repo, &tenant_id, "final-state-regression").await;

        // Confirm the execution starts at "START"
        let before = repo
            .find_by_id_for_tenant(&tenant_id, execution_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(before.current_state, StateName::new("START").unwrap());

        let event_bus = Arc::new(EventBus::new(8));
        let service = StandardCompleteWorkflowExecutionUseCase::new(repo.clone(), event_bus);

        service
            .complete_execution_for_tenant(
                &tenant_id,
                CompleteWorkflowExecutionRequest {
                    execution_id: execution_id.to_string(),
                    status: CompletionStatus::Success,
                    final_blackboard: None,
                    final_output: None,
                    error_reason: None,
                    artifacts: None,
                    final_state: Some("END".to_string()),
                },
            )
            .await
            .unwrap();

        let saved = repo
            .find_by_id_for_tenant(&tenant_id, execution_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            saved.current_state,
            StateName::new("END").unwrap(),
            "current_state must be updated to the final_state from the completion request"
        );
        assert_eq!(saved.status, ExecutionStatus::Completed);
    }

    #[tokio::test]
    async fn complete_execution_leaves_current_state_unchanged_when_final_state_is_none() {
        // When no final_state is provided, current_state should remain as-is.
        let repo = Arc::new(InMemoryWorkflowExecutionRepository::new());
        let tenant_id = TenantId::consumer();
        let execution_id = seed_execution(&repo, &tenant_id, "no-final-state-regression").await;
        let event_bus = Arc::new(EventBus::new(8));
        let service = StandardCompleteWorkflowExecutionUseCase::new(repo.clone(), event_bus);

        service
            .complete_execution_for_tenant(
                &tenant_id,
                CompleteWorkflowExecutionRequest {
                    execution_id: execution_id.to_string(),
                    status: CompletionStatus::Success,
                    final_blackboard: None,
                    final_output: None,
                    error_reason: None,
                    artifacts: None,
                    final_state: None,
                },
            )
            .await
            .unwrap();

        let saved = repo
            .find_by_id_for_tenant(&tenant_id, execution_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            saved.current_state,
            StateName::new("START").unwrap(),
            "current_state should remain at initial state when final_state is None"
        );
    }

    /// A store in which another writer ends the run just after this one has
    /// read it as still going: the time between a writer's look at the record
    /// and its write, in which a run's token is withdrawn over the network.
    ///
    /// It loses its connection once at each call named in `fails_at`, in that
    /// order. An end is written before `save_end` fails: only its answer is
    /// lost.
    pub(crate) struct EndedAfterTheRead {
        pub(crate) inner: InMemoryWorkflowExecutionRepository,
        pub(crate) other_end: std::sync::Mutex<Option<ExecutionStatus>>,
        pub(crate) fails_at: std::sync::Mutex<Vec<&'static str>>,
    }

    impl EndedAfterTheRead {
        fn reach(
            &self,
            call: &'static str,
        ) -> Result<(), crate::domain::repository::RepositoryError> {
            let mut fails_at = self.fails_at.lock().unwrap();
            if fails_at.first() == Some(&call) {
                fails_at.remove(0);
                return Err(crate::domain::repository::RepositoryError::Database(
                    "connection reset".to_string(),
                ));
            }
            Ok(())
        }
    }

    #[async_trait]
    impl WorkflowExecutionRepository for EndedAfterTheRead {
        async fn save_for_tenant(
            &self,
            tenant_id: &TenantId,
            execution: &WorkflowExecution,
        ) -> Result<(), crate::domain::repository::RepositoryError> {
            self.inner.save_for_tenant(tenant_id, execution).await
        }

        async fn save_started(
            &self,
            tenant_id: &TenantId,
            execution: &WorkflowExecution,
        ) -> Result<bool, crate::domain::repository::RepositoryError> {
            self.inner.save_started(tenant_id, execution).await
        }

        async fn save_unfinished(
            &self,
            tenant_id: &TenantId,
            execution: &WorkflowExecution,
        ) -> Result<bool, crate::domain::repository::RepositoryError> {
            self.inner.save_unfinished(tenant_id, execution).await
        }

        async fn save_end(
            &self,
            tenant_id: &TenantId,
            execution: &WorkflowExecution,
        ) -> Result<bool, crate::domain::repository::RepositoryError> {
            let wrote = self.inner.save_end(tenant_id, execution).await?;
            self.reach("save_end")?;
            Ok(wrote)
        }

        async fn add_running_state(
            &self,
            tenant_id: &TenantId,
            execution_id: ExecutionId,
            state: &StateName,
        ) -> Result<(), crate::domain::repository::RepositoryError> {
            self.inner
                .add_running_state(tenant_id, execution_id, state)
                .await
        }

        async fn remove_running_state(
            &self,
            tenant_id: &TenantId,
            execution_id: ExecutionId,
            state: &StateName,
        ) -> Result<(), crate::domain::repository::RepositoryError> {
            self.inner
                .remove_running_state(tenant_id, execution_id, state)
                .await
        }

        async fn find_tenant_id_by_execution(
            &self,
            id: ExecutionId,
        ) -> Result<Option<TenantId>, crate::domain::repository::RepositoryError> {
            self.inner.find_tenant_id_by_execution(id).await
        }

        async fn find_by_id_for_tenant(
            &self,
            tenant_id: &TenantId,
            id: ExecutionId,
        ) -> Result<Option<WorkflowExecution>, crate::domain::repository::RepositoryError> {
            self.reach("find_by_id_for_tenant")?;
            let read = self.inner.find_by_id_for_tenant(tenant_id, id).await?;
            let other_end = self.other_end.lock().unwrap().take();
            if let (Some(run), Some(status)) = (&read, other_end) {
                let mut ended = run.clone();
                ended.status = status;
                ended.final_output = Some(json!({"written_by": "the first end"}));
                self.inner.save_for_tenant(tenant_id, &ended).await?;
            }
            Ok(read)
        }

        async fn find_active_for_tenant(
            &self,
            tenant_id: &TenantId,
        ) -> Result<Vec<WorkflowExecution>, crate::domain::repository::RepositoryError> {
            self.inner.find_active_for_tenant(tenant_id).await
        }

        async fn find_by_workflow_for_tenant(
            &self,
            tenant_id: &TenantId,
            workflow_id: crate::domain::workflow::WorkflowId,
            limit: usize,
            offset: usize,
        ) -> Result<Vec<WorkflowExecution>, crate::domain::repository::RepositoryError> {
            self.inner
                .find_by_workflow_for_tenant(tenant_id, workflow_id, limit, offset)
                .await
        }

        async fn update_temporal_linkage_for_tenant(
            &self,
            tenant_id: &TenantId,
            execution_id: ExecutionId,
            temporal_workflow_id: &str,
            temporal_run_id: &str,
        ) -> Result<(), crate::domain::repository::RepositoryError> {
            self.inner
                .update_temporal_linkage_for_tenant(
                    tenant_id,
                    execution_id,
                    temporal_workflow_id,
                    temporal_run_id,
                )
                .await
        }

        async fn append_event(
            &self,
            execution_id: ExecutionId,
            sequence_number: i64,
            event_type: String,
            payload: serde_json::Value,
            iteration_number: Option<u8>,
        ) -> Result<(), crate::domain::repository::RepositoryError> {
            self.inner
                .append_event(
                    execution_id,
                    sequence_number,
                    event_type,
                    payload,
                    iteration_number,
                )
                .await
        }

        async fn find_events_by_execution(
            &self,
            id: ExecutionId,
            limit: usize,
            offset: usize,
        ) -> Result<
            Vec<crate::domain::workflow::WorkflowExecutionEventRecord>,
            crate::domain::repository::RepositoryError,
        > {
            self.inner.find_events_by_execution(id, limit, offset).await
        }

        async fn count_by_workflow_for_tenant(
            &self,
            tenant_id: &TenantId,
            workflow_id: crate::domain::workflow::WorkflowId,
        ) -> Result<i64, crate::domain::repository::RepositoryError> {
            self.inner
                .count_by_workflow_for_tenant(tenant_id, workflow_id)
                .await
        }

        async fn list_paginated_for_tenant(
            &self,
            tenant_id: &TenantId,
            limit: usize,
            offset: usize,
        ) -> Result<Vec<WorkflowExecution>, crate::domain::repository::RepositoryError> {
            self.inner
                .list_paginated_for_tenant(tenant_id, limit, offset)
                .await
        }

        async fn list_paginated_all(
            &self,
            limit: usize,
            offset: usize,
        ) -> Result<Vec<WorkflowExecution>, crate::domain::repository::RepositoryError> {
            self.inner.list_paginated_all(limit, offset).await
        }
    }

    /// End a run as `late` asks, from a caller that read its record as still
    /// going while another writer stored `first` before this one wrote.
    /// Answers what the caller was told, the record as it then stands, and how
    /// many ends the late caller published.
    async fn end_after_another_end(
        first: ExecutionStatus,
        late: CompletionStatus,
    ) -> (CompletedWorkflowExecution, WorkflowExecution, usize) {
        let repo = Arc::new(EndedAfterTheRead {
            inner: InMemoryWorkflowExecutionRepository::new(),
            other_end: std::sync::Mutex::new(Some(first)),
            fails_at: std::sync::Mutex::default(),
        });
        let tenant_id = TenantId::consumer();
        let execution_id = seed_execution(&repo.inner, &tenant_id, "two-ends").await;
        let event_bus = Arc::new(EventBus::new(8));
        let mut receiver = event_bus.subscribe();
        let service = StandardCompleteWorkflowExecutionUseCase::new(repo.clone(), event_bus);

        let told = service
            .complete_execution_for_tenant(
                &tenant_id,
                CompleteWorkflowExecutionRequest {
                    execution_id: execution_id.to_string(),
                    status: late,
                    final_blackboard: Some(json!({"late": true})),
                    final_output: Some(json!({"written_by": "the late end"})),
                    error_reason: None,
                    artifacts: None,
                    final_state: Some("END".to_string()),
                },
            )
            .await
            .unwrap();

        let stands = repo
            .inner
            .find_by_id_for_tenant(&tenant_id, execution_id)
            .await
            .unwrap()
            .unwrap();
        let mut published = 0;
        while receiver.try_recv().is_ok() {
            published += 1;
        }
        (told, stands, published)
    }

    /// A cancel ended the run while its completion was on the way: the record
    /// keeps the cancel, with what the cancel wrote, and the completion that
    /// came late publishes no second end.
    #[tokio::test]
    async fn a_completion_that_arrives_after_a_cancel_leaves_the_cancel_on_the_record() {
        let (told, stands, published) =
            end_after_another_end(ExecutionStatus::Cancelled, CompletionStatus::Success).await;

        assert_eq!(stands.status, ExecutionStatus::Cancelled);
        assert_eq!(
            stands.final_output,
            Some(json!({"written_by": "the first end"}))
        );
        assert_eq!(stands.blackboard.get("late"), None);
        assert_eq!(stands.current_state, StateName::new("START").unwrap());
        assert_eq!(published, 0, "the late end is not published");
        assert_eq!(
            told.status, "cancelled",
            "the caller is told the end that stands"
        );
    }

    /// The run completed while a cancel was ending its record: the record
    /// keeps the completion, and the cancel that came late publishes no
    /// second end.
    #[tokio::test]
    async fn a_cancel_that_arrives_after_a_completion_leaves_the_completion_on_the_record() {
        let (told, stands, published) =
            end_after_another_end(ExecutionStatus::Completed, CompletionStatus::Cancelled).await;

        assert_eq!(stands.status, ExecutionStatus::Completed);
        assert_eq!(
            stands.final_output,
            Some(json!({"written_by": "the first end"}))
        );
        assert_eq!(stands.blackboard.get("late"), None);
        assert_eq!(published, 0, "the late end is not published");
        assert_eq!(
            told.status, "completed",
            "the caller is told the end that stands"
        );
    }
}

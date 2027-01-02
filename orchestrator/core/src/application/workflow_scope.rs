// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Workflow Scope Service (ADR-076)
//!
//! Application service for promoting and demoting workflow visibility scope.
//! Enforces authorization rules and the two-hop prohibition.

pub use crate::application::scope_requester::ScopeChangeRequester;
use crate::domain::events::WorkflowEvent;
use crate::domain::global_scope::{
    append_after_write, refuse_global_write_unless_operator, GlobalScopeAction,
    GlobalScopeAuditRow, GlobalScopeAuditSink,
};
use crate::domain::repository::{RepositoryError, WorkflowRepository};
use crate::domain::tenant::TenantId;
use crate::domain::workflow::{WorkflowId, WorkflowScope};
use crate::infrastructure::event_bus::EventBus;
use chrono::Utc;
use std::sync::Arc;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ScopeChangeError {
    #[error("Unauthorized: {reason}")]
    Unauthorized { reason: String },

    #[error("Name collision: workflow '{name}' v{version} already exists at target scope")]
    NameCollision {
        existing_id: WorkflowId,
        name: String,
        version: String,
    },

    #[error("Workflow not found")]
    NotFound,

    #[error("Invalid scope transition from {from} to {to}: must traverse through Tenant")]
    InvalidTransition { from: String, to: String },

    #[error("Repository error: {0}")]
    Repository(#[from] RepositoryError),
}

pub struct WorkflowScopeService {
    workflow_repo: Arc<dyn WorkflowRepository>,
    event_bus: Arc<EventBus>,
    /// Where a change to or from global is recorded (AEGIS
    /// security-audits/020); `None` records nothing.
    audit: Option<Arc<dyn GlobalScopeAuditSink>>,
}

impl WorkflowScopeService {
    pub fn new(workflow_repo: Arc<dyn WorkflowRepository>, event_bus: Arc<EventBus>) -> Self {
        Self {
            workflow_repo,
            event_bus,
            audit: None,
        }
    }

    /// Record every change to or from global in `sink`.
    pub fn with_audit(mut self, sink: Arc<dyn GlobalScopeAuditSink>) -> Self {
        self.audit = Some(sink);
        self
    }

    /// Change the scope of a workflow with full authorization and collision checks.
    pub async fn change_scope(
        &self,
        workflow_id: WorkflowId,
        target_scope: WorkflowScope,
        requester: &ScopeChangeRequester,
    ) -> Result<(), ScopeChangeError> {
        // 1. Load the workflow
        let workflow = self
            .workflow_repo
            .find_by_id_for_tenant(&requester.tenant_id, workflow_id)
            .await?
            .ok_or(ScopeChangeError::NotFound)?;

        let current_scope = &workflow.scope;

        // 2. Validate transition (two-hop prohibition)
        Self::validate_transition(current_scope, &target_scope)?;

        // 3. Check authorization
        Self::check_authorization(current_scope, &target_scope, requester)?;

        // 4. Determine new tenant_id
        let new_tenant_id = match &target_scope {
            WorkflowScope::Global => TenantId::system(),
            _ => requester.tenant_id.clone(),
        };

        // 5. Check for name collision at target scope
        let version = workflow.metadata.version.clone().unwrap_or_default();
        self.check_name_collision(
            &new_tenant_id,
            &workflow.metadata.name,
            &version,
            &target_scope,
        )
        .await?;

        // 6. Perform the scope update
        self.workflow_repo
            .update_scope(workflow_id, target_scope.clone(), &new_tenant_id)
            .await
            .map_err(|e| match e {
                RepositoryError::NotFound(_) => ScopeChangeError::NotFound,
                other => ScopeChangeError::Repository(other),
            })?;

        // 7. Record the global write (AEGIS security-audits/020): every change
        // is to or from global.
        if let Some(sink) = &self.audit {
            append_after_write(
                sink.as_ref(),
                GlobalScopeAuditRow::workflow(
                    requester.user_id.clone(),
                    GlobalScopeAction::WorkflowScopeChange,
                    &workflow.metadata.name,
                    &version,
                    false,
                    Some((current_scope.as_db_str(), target_scope.as_db_str())),
                ),
            )
            .await;
        }

        // 8. Publish domain event
        self.event_bus
            .publish_workflow_event(WorkflowEvent::WorkflowScopeChanged {
                workflow_id,
                workflow_name: workflow.metadata.name.clone(),
                previous_scope: current_scope.clone(),
                new_scope: target_scope,
                previous_tenant_id: workflow.tenant_id.clone(),
                new_tenant_id,
                changed_by: requester.user_id.clone(),
                changed_at: Utc::now(),
            });

        Ok(())
    }

    fn validate_transition(
        from: &WorkflowScope,
        to: &WorkflowScope,
    ) -> Result<(), ScopeChangeError> {
        // Only Tenant <-> Global transitions are valid
        if from == to {
            return Err(ScopeChangeError::InvalidTransition {
                from: from.to_string(),
                to: to.to_string(),
            });
        }
        Ok(())
    }

    /// Every valid change is to or from global, an operator's alone (AEGIS
    /// security-audits/020): `requester.operator`, which comes from the
    /// authenticated identity, never from a role a caller names.
    fn check_authorization(
        _from: &WorkflowScope,
        _to: &WorkflowScope,
        requester: &ScopeChangeRequester,
    ) -> Result<(), ScopeChangeError> {
        refuse_global_write_unless_operator(true, requester.operator).map_err(|reason| {
            ScopeChangeError::Unauthorized {
                reason: reason.to_string(),
            }
        })
    }

    async fn check_name_collision(
        &self,
        target_tenant_id: &TenantId,
        name: &str,
        version: &str,
        target_scope: &WorkflowScope,
    ) -> Result<(), ScopeChangeError> {
        let existing = self
            .workflow_repo
            .resolve_by_name_and_version(target_tenant_id, name, version)
            .await?;

        if let Some(existing_workflow) = existing {
            // Only a collision if it's at the exact target scope level
            if existing_workflow.scope.as_db_str() == target_scope.as_db_str() {
                return Err(ScopeChangeError::NameCollision {
                    existing_id: existing_workflow.id,
                    name: name.to_string(),
                    version: version.to_string(),
                });
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::event_bus::EventBusError;
    use crate::infrastructure::repositories::InMemoryWorkflowRepository;

    fn test_event_bus() -> Arc<EventBus> {
        Arc::new(EventBus::new(32))
    }

    fn operator_requester(tenant_id: &TenantId) -> ScopeChangeRequester {
        ScopeChangeRequester {
            user_id: "operator-user".to_string(),
            tenant_id: tenant_id.clone(),
            operator: true,
        }
    }

    fn tenant_admin_requester(tenant_id: &TenantId) -> ScopeChangeRequester {
        ScopeChangeRequester {
            user_id: "tenant-admin-user".to_string(),
            tenant_id: tenant_id.clone(),
            operator: false,
        }
    }

    fn unprivileged_requester(tenant_id: &TenantId) -> ScopeChangeRequester {
        ScopeChangeRequester {
            user_id: "regular-user".to_string(),
            tenant_id: tenant_id.clone(),
            operator: false,
        }
    }

    fn make_test_workflow(
        name: &str,
        scope: WorkflowScope,
        tenant_id: &TenantId,
    ) -> crate::domain::workflow::Workflow {
        use crate::domain::workflow::{StateName, WorkflowMetadata, WorkflowSpec, WorkflowState};
        use std::collections::HashMap;

        let metadata = WorkflowMetadata {
            name: name.to_string(),
            version: Some("1.0.0".to_string()),
            description: None,
            labels: HashMap::new(),
            annotations: HashMap::new(),
            input_schema: None,
            output_schema: None,
            output_template: None,
        };

        let start_name = StateName::new("START").expect("valid state name");

        let mut states = HashMap::new();
        states.insert(
            start_name.clone(),
            WorkflowState {
                kind: crate::domain::workflow::StateKind::System {
                    command: "echo done".to_string(),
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

        let spec = WorkflowSpec {
            initial_state: start_name,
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
        };

        let mut workflow =
            crate::domain::workflow::Workflow::new(metadata, spec).expect("valid test workflow");
        workflow.scope = scope;
        workflow.tenant_id = tenant_id.clone();
        workflow
    }

    #[tokio::test]
    async fn promote_tenant_to_global_as_operator() {
        let tenant_id = TenantId::from_realm_slug("test-tenant").unwrap();
        let repo = Arc::new(InMemoryWorkflowRepository::new());
        let event_bus = test_event_bus();
        let mut events = event_bus.subscribe();

        let workflow = make_test_workflow("test-wf", WorkflowScope::Tenant, &tenant_id);
        let wf_id = workflow.id;
        repo.save_for_tenant(&tenant_id, &workflow).await.unwrap();

        let service = WorkflowScopeService::new(repo, event_bus);
        let requester = operator_requester(&tenant_id);

        service
            .change_scope(wf_id, WorkflowScope::Global, &requester)
            .await
            .unwrap();

        match events.recv().await.unwrap() {
            crate::infrastructure::event_bus::DomainEvent::Workflow(
                WorkflowEvent::WorkflowScopeChanged {
                    workflow_id,
                    new_scope,
                    new_tenant_id,
                    ..
                },
            ) => {
                assert_eq!(workflow_id, wf_id);
                assert!(matches!(new_scope, WorkflowScope::Global));
                assert!(new_tenant_id.is_system());
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    /// ADR-076 §5: a promotion moves the one workflow. Its id stays, and it
    /// belongs to the system tenant from then on.
    #[tokio::test]
    async fn a_promoted_workflow_keeps_its_id() {
        let tenant_id = TenantId::from_realm_slug("test-tenant").unwrap();
        let repo = Arc::new(InMemoryWorkflowRepository::new());
        let workflow = make_test_workflow("test-wf", WorkflowScope::Tenant, &tenant_id);
        let wf_id = workflow.id;
        repo.save_for_tenant(&tenant_id, &workflow).await.unwrap();

        WorkflowScopeService::new(repo.clone(), test_event_bus())
            .change_scope(
                wf_id,
                WorkflowScope::Global,
                &operator_requester(&tenant_id),
            )
            .await
            .unwrap();

        let global = repo.list_global().await.unwrap();
        assert_eq!(global.len(), 1);
        assert_eq!(global[0].id, wf_id);
        assert!(global[0].tenant_id.is_system());
    }

    /// ADR-076 §5: a name and version already global is not taken over, and
    /// neither workflow changes.
    #[tokio::test]
    async fn a_promotion_onto_a_taken_name_and_version_is_refused() {
        let tenant_id = TenantId::from_realm_slug("test-tenant").unwrap();
        let repo = Arc::new(InMemoryWorkflowRepository::new());
        let taken = make_test_workflow("test-wf", WorkflowScope::Global, &TenantId::system());
        repo.save_for_tenant(&TenantId::system(), &taken)
            .await
            .unwrap();
        let workflow = make_test_workflow("test-wf", WorkflowScope::Tenant, &tenant_id);
        repo.save_for_tenant(&tenant_id, &workflow).await.unwrap();

        let refused = WorkflowScopeService::new(repo.clone(), test_event_bus())
            .change_scope(
                workflow.id,
                WorkflowScope::Global,
                &operator_requester(&tenant_id),
            )
            .await;

        assert!(
            matches!(
                &refused,
                Err(ScopeChangeError::NameCollision { existing_id, .. }) if *existing_id == taken.id
            ),
            "{refused:?}"
        );
        let own = repo
            .find_by_id_for_tenant(&tenant_id, workflow.id)
            .await
            .unwrap()
            .expect("the workflow is still its tenant's");
        assert_eq!(own.scope.as_db_str(), "tenant");
    }

    #[tokio::test]
    async fn unprivileged_user_cannot_promote_tenant_to_global() {
        let tenant_id = TenantId::from_realm_slug("test-tenant").unwrap();
        let repo = Arc::new(InMemoryWorkflowRepository::new());
        let event_bus = test_event_bus();

        let workflow = make_test_workflow("test-wf", WorkflowScope::Tenant, &tenant_id);
        let wf_id = workflow.id;
        repo.save_for_tenant(&tenant_id, &workflow).await.unwrap();

        let service = WorkflowScopeService::new(repo, event_bus);
        let requester = unprivileged_requester(&tenant_id);

        let err = service
            .change_scope(wf_id, WorkflowScope::Global, &requester)
            .await
            .unwrap_err();
        assert!(matches!(err, ScopeChangeError::Unauthorized { .. }));
    }

    #[tokio::test]
    async fn tenant_admin_cannot_promote_to_global() {
        let tenant_id = TenantId::from_realm_slug("test-tenant").unwrap();
        let repo = Arc::new(InMemoryWorkflowRepository::new());
        let event_bus = test_event_bus();

        let workflow = make_test_workflow("test-wf", WorkflowScope::Tenant, &tenant_id);
        let wf_id = workflow.id;
        repo.save_for_tenant(&tenant_id, &workflow).await.unwrap();

        let service = WorkflowScopeService::new(repo, event_bus);
        let requester = tenant_admin_requester(&tenant_id);

        let err = service
            .change_scope(wf_id, WorkflowScope::Global, &requester)
            .await
            .unwrap_err();
        assert!(matches!(err, ScopeChangeError::Unauthorized { .. }));
    }

    #[tokio::test]
    async fn not_found_returns_error() {
        let tenant_id = TenantId::from_realm_slug("test-tenant").unwrap();
        let repo = Arc::new(InMemoryWorkflowRepository::new());
        let event_bus = test_event_bus();

        let service = WorkflowScopeService::new(repo, event_bus);
        let requester = operator_requester(&tenant_id);

        let err = service
            .change_scope(WorkflowId::new(), WorkflowScope::Global, &requester)
            .await
            .unwrap_err();
        assert!(matches!(err, ScopeChangeError::NotFound));
    }

    #[tokio::test]
    async fn no_event_published_on_authorization_failure() {
        let tenant_id = TenantId::from_realm_slug("test-tenant").unwrap();
        let repo = Arc::new(InMemoryWorkflowRepository::new());
        let event_bus = test_event_bus();
        let mut events = event_bus.subscribe();

        let workflow = make_test_workflow("test-wf", WorkflowScope::Tenant, &tenant_id);
        let wf_id = workflow.id;
        repo.save_for_tenant(&tenant_id, &workflow).await.unwrap();

        let service = WorkflowScopeService::new(repo, event_bus);
        let requester = unprivileged_requester(&tenant_id);

        let _ = service
            .change_scope(wf_id, WorkflowScope::Global, &requester)
            .await
            .unwrap_err();

        assert!(matches!(events.try_recv(), Err(EventBusError::Empty)));
    }

    /// AEGIS security-audits/020: only an operator identity changes a scope
    /// to global. The MCP tools built the requester from roles their caller
    /// supplied, so `"roles": ["aegis:operator"]` promoted any workflow to
    /// global; the requester now carries no role at all.
    #[tokio::test]
    async fn a_non_operator_does_not_change_a_scope_to_global() {
        let tenant_id = TenantId::from_realm_slug("test-tenant").unwrap();
        let repo = Arc::new(InMemoryWorkflowRepository::new());
        let workflow = make_test_workflow("claimed-wf", WorkflowScope::Tenant, &tenant_id);
        let wf_id = workflow.id;
        repo.save_for_tenant(&tenant_id, &workflow).await.unwrap();
        let service = WorkflowScopeService::new(repo, test_event_bus());
        let requester = ScopeChangeRequester {
            user_id: "claimant".to_string(),
            tenant_id: tenant_id.clone(),
            operator: false,
        };
        let refused = service
            .change_scope(wf_id, WorkflowScope::Global, &requester)
            .await
            .expect_err("a non-operator is refused");
        assert!(
            matches!(refused, ScopeChangeError::Unauthorized { .. }),
            "{refused}"
        );
    }

    /// An operator identity changes a scope to global with no role string.
    #[tokio::test]
    async fn an_operator_identity_changes_a_scope_to_global_with_no_role_string() {
        let tenant_id = TenantId::from_realm_slug("test-tenant").unwrap();
        let repo = Arc::new(InMemoryWorkflowRepository::new());
        let workflow = make_test_workflow("op-wf", WorkflowScope::Tenant, &tenant_id);
        let wf_id = workflow.id;
        repo.save_for_tenant(&tenant_id, &workflow).await.unwrap();
        let service = WorkflowScopeService::new(repo, test_event_bus());
        let requester = ScopeChangeRequester {
            user_id: "op".to_string(),
            tenant_id: tenant_id.clone(),
            operator: true,
        };
        service
            .change_scope(wf_id, WorkflowScope::Global, &requester)
            .await
            .expect("an operator promotes");
    }

    /// A change to global is recorded: who, which workflow, its version,
    /// from and to.
    #[tokio::test]
    async fn a_change_to_global_appends_an_audit_row() {
        use crate::domain::global_scope::GlobalScopeAction;
        use crate::infrastructure::repositories::postgres_global_scope_audit::InMemoryGlobalScopeAuditSink;
        let tenant_id = TenantId::from_realm_slug("test-tenant").unwrap();
        let repo = Arc::new(InMemoryWorkflowRepository::new());
        let workflow = make_test_workflow("audited-wf", WorkflowScope::Tenant, &tenant_id);
        let wf_id = workflow.id;
        repo.save_for_tenant(&tenant_id, &workflow).await.unwrap();
        let sink = Arc::new(InMemoryGlobalScopeAuditSink::new());
        let service = WorkflowScopeService::new(repo, test_event_bus()).with_audit(sink.clone());
        service
            .change_scope(
                wf_id,
                WorkflowScope::Global,
                &operator_requester(&tenant_id),
            )
            .await
            .unwrap();
        let rows = sink.rows().await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].actor_id, "operator-user");
        assert_eq!(rows[0].action, GlobalScopeAction::WorkflowScopeChange);
        assert_eq!(rows[0].target_resource, "workflow:audited-wf@1.0.0");
        assert_eq!(rows[0].after_state["from"], "tenant");
        assert_eq!(rows[0].after_state["to"], "global");
    }
}

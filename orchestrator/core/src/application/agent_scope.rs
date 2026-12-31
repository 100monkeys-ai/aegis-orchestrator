// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Agent Scope Service (ADR-076 mirror)
//!
//! Application service for promoting and demoting agent visibility scope.
//! Enforces authorization rules and the two-hop prohibition.
//! Mirrors `WorkflowScopeService` for the Agent bounded context.

use crate::application::scope_requester::ScopeChangeRequester;
use crate::domain::agent::{AgentId, AgentScope};
use crate::domain::events::AgentLifecycleEvent;
use crate::domain::global_scope::{
    append_after_write, refuse_global_write_unless_operator, GlobalScopeAction,
    GlobalScopeAuditRow, GlobalScopeAuditSink,
};
use crate::domain::repository::{AgentRepository, RepositoryError};
use crate::domain::tenant::TenantId;
use crate::infrastructure::event_bus::EventBus;
use chrono::Utc;
use std::sync::Arc;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum AgentScopeChangeError {
    #[error("Unauthorized: {reason}")]
    Unauthorized { reason: String },

    #[error("Name collision: agent '{name}' already exists at target scope")]
    NameCollision { existing_id: AgentId, name: String },

    #[error("Agent not found")]
    NotFound,

    #[error("Invalid scope transition from {from} to {to}: must traverse through Tenant")]
    InvalidTransition { from: String, to: String },

    #[error("Repository error: {0}")]
    Repository(#[from] RepositoryError),
}

pub struct AgentScopeService {
    agent_repo: Arc<dyn AgentRepository>,
    event_bus: Arc<EventBus>,
    /// Where a change to or from global is recorded (AEGIS
    /// security-audits/020); `None` records nothing.
    audit: Option<Arc<dyn GlobalScopeAuditSink>>,
}

impl AgentScopeService {
    pub fn new(agent_repo: Arc<dyn AgentRepository>, event_bus: Arc<EventBus>) -> Self {
        Self {
            agent_repo,
            event_bus,
            audit: None,
        }
    }

    /// Record every change to or from global in `sink`.
    pub fn with_audit(mut self, sink: Arc<dyn GlobalScopeAuditSink>) -> Self {
        self.audit = Some(sink);
        self
    }

    /// Change the scope of an agent with full authorization and collision checks.
    pub async fn change_scope(
        &self,
        agent_id: AgentId,
        target_scope: AgentScope,
        requester: &ScopeChangeRequester,
    ) -> Result<(), AgentScopeChangeError> {
        // 1. Load the agent
        let agent = self
            .agent_repo
            .find_by_id_for_tenant(&requester.tenant_id, agent_id)
            .await?
            .ok_or(AgentScopeChangeError::NotFound)?;

        let current_scope = &agent.scope;

        // 2. Validate transition (two-hop prohibition)
        Self::validate_transition(current_scope, &target_scope)?;

        // 3. Check authorization
        Self::check_authorization(current_scope, &target_scope, requester)?;

        // 4. Determine new tenant_id
        let new_tenant_id = match &target_scope {
            AgentScope::Global => TenantId::system(),
            _ => requester.tenant_id.clone(),
        };

        // 5. Check for name collision at target scope
        self.check_name_collision(&new_tenant_id, &agent.name, &target_scope)
            .await?;

        // 6. Perform the scope update
        self.agent_repo
            .update_scope(agent_id, target_scope.clone(), &new_tenant_id)
            .await
            .map_err(|e| match e {
                RepositoryError::NotFound(_) => AgentScopeChangeError::NotFound,
                other => AgentScopeChangeError::Repository(other),
            })?;

        // 7. Record the global write (AEGIS security-audits/020): every change
        // is to or from global.
        if let Some(sink) = &self.audit {
            append_after_write(
                sink.as_ref(),
                GlobalScopeAuditRow::agent(
                    requester.user_id.clone(),
                    GlobalScopeAction::AgentScopeChange,
                    &agent.name,
                    &agent.manifest.metadata.version,
                    false,
                    Some((current_scope.as_db_str(), target_scope.as_db_str())),
                ),
            )
            .await;
        }

        // 8. Publish domain event
        self.event_bus
            .publish_agent_event(AgentLifecycleEvent::AgentScopeChanged {
                agent_id,
                agent_name: agent.name.clone(),
                previous_scope: current_scope.clone(),
                new_scope: target_scope,
                previous_tenant_id: agent.tenant_id.clone(),
                new_tenant_id,
                changed_by: requester.user_id.clone(),
                changed_at: Utc::now(),
            });

        Ok(())
    }

    fn validate_transition(
        from: &AgentScope,
        to: &AgentScope,
    ) -> Result<(), AgentScopeChangeError> {
        // Only Tenant <-> Global transitions are valid
        if from == to {
            return Err(AgentScopeChangeError::InvalidTransition {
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
        _from: &AgentScope,
        _to: &AgentScope,
        requester: &ScopeChangeRequester,
    ) -> Result<(), AgentScopeChangeError> {
        refuse_global_write_unless_operator(true, requester.operator).map_err(|reason| {
            AgentScopeChangeError::Unauthorized {
                reason: reason.to_string(),
            }
        })
    }

    async fn check_name_collision(
        &self,
        target_tenant_id: &TenantId,
        name: &str,
        target_scope: &AgentScope,
    ) -> Result<(), AgentScopeChangeError> {
        let existing = self
            .agent_repo
            .resolve_by_name(target_tenant_id, name)
            .await?;

        if let Some(existing_agent) = existing {
            // Only a collision if it's at the exact target scope level
            if existing_agent.scope.as_db_str() == target_scope.as_db_str() {
                return Err(AgentScopeChangeError::NameCollision {
                    existing_id: existing_agent.id,
                    name: name.to_string(),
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
    use crate::infrastructure::repositories::InMemoryAgentRepository;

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

    fn unprivileged_requester(tenant_id: &TenantId) -> ScopeChangeRequester {
        ScopeChangeRequester {
            user_id: "regular-user".to_string(),
            tenant_id: tenant_id.clone(),
            operator: false,
        }
    }

    fn make_test_agent(
        name: &str,
        scope: AgentScope,
        tenant_id: &TenantId,
    ) -> crate::domain::agent::Agent {
        use crate::domain::agent::{
            Agent, AgentManifest, AgentSpec, ManifestMetadata, RuntimeConfig,
        };

        let manifest = AgentManifest {
            api_version: "100monkeys.ai/v1".to_string(),
            kind: "Agent".to_string(),
            metadata: ManifestMetadata {
                name: name.to_string(),
                version: "1.0.0".to_string(),
                description: None,
                labels: std::collections::HashMap::new(),
                annotations: std::collections::HashMap::new(),
            },
            spec: AgentSpec {
                runtime: RuntimeConfig {
                    language: Some("python".to_string()),
                    version: Some("3.11".to_string()),
                    image: None,
                    image_pull_policy: crate::domain::agent::ImagePullPolicy::IfNotPresent,
                    isolation: "docker".to_string(),
                    model: "default".to_string(),
                    temperature: None,
                },
                task: None,
                context: vec![],
                contexts: Vec::new(),
                execution: None,
                security: None,
                default_schedule: None,
                tools: vec![],
                env: std::collections::HashMap::new(),
                volumes: vec![],
                advanced: None,
                input_schema: None,
                security_context: None,
                output_handler: None,
                program: None,
                profile: None,
            },
        };

        let mut agent = Agent::new(manifest);
        agent.scope = scope;
        agent.tenant_id = tenant_id.clone();
        agent
    }

    #[tokio::test]
    async fn promote_tenant_to_global_as_operator() {
        let tenant_id = TenantId::from_realm_slug("test-tenant").unwrap();
        let repo = Arc::new(InMemoryAgentRepository::new());
        let event_bus = test_event_bus();
        let mut events = event_bus.subscribe();

        let agent = make_test_agent("test-agent", AgentScope::Tenant, &tenant_id);
        let agent_id = agent.id;
        repo.save_for_tenant(&tenant_id, &agent).await.unwrap();

        let service = AgentScopeService::new(repo, event_bus);
        let requester = operator_requester(&tenant_id);

        service
            .change_scope(agent_id, AgentScope::Global, &requester)
            .await
            .unwrap();

        match events.recv().await.unwrap() {
            crate::infrastructure::event_bus::DomainEvent::AgentLifecycle(
                AgentLifecycleEvent::AgentScopeChanged {
                    agent_id: eid,
                    new_scope,
                    new_tenant_id,
                    ..
                },
            ) => {
                assert_eq!(eid, agent_id);
                assert!(matches!(new_scope, AgentScope::Global));
                assert!(new_tenant_id.is_system());
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn unprivileged_user_cannot_promote_tenant_to_global() {
        let tenant_id = TenantId::from_realm_slug("test-tenant").unwrap();
        let repo = Arc::new(InMemoryAgentRepository::new());
        let event_bus = test_event_bus();

        let agent = make_test_agent("test-agent", AgentScope::Tenant, &tenant_id);
        let agent_id = agent.id;
        repo.save_for_tenant(&tenant_id, &agent).await.unwrap();

        let service = AgentScopeService::new(repo, event_bus);
        let requester = unprivileged_requester(&tenant_id);

        let err = service
            .change_scope(agent_id, AgentScope::Global, &requester)
            .await
            .unwrap_err();
        assert!(matches!(err, AgentScopeChangeError::Unauthorized { .. }));
    }

    #[tokio::test]
    async fn not_found_returns_error() {
        let tenant_id = TenantId::from_realm_slug("test-tenant").unwrap();
        let repo = Arc::new(InMemoryAgentRepository::new());
        let event_bus = test_event_bus();

        let service = AgentScopeService::new(repo, event_bus);
        let requester = operator_requester(&tenant_id);

        let err = service
            .change_scope(AgentId::new(), AgentScope::Global, &requester)
            .await
            .unwrap_err();
        assert!(matches!(err, AgentScopeChangeError::NotFound));
    }

    /// An agent that is gone when its scope is written is not found, in the
    /// in-memory store as in PostgreSQL.
    #[tokio::test]
    async fn a_scope_written_to_an_agent_that_is_gone_is_not_found() {
        let written = InMemoryAgentRepository::new()
            .update_scope(AgentId::new(), AgentScope::Global, &TenantId::system())
            .await;
        assert!(
            matches!(written, Err(RepositoryError::NotFound(_))),
            "{written:?}"
        );
    }

    #[tokio::test]
    async fn no_event_published_on_authorization_failure() {
        let tenant_id = TenantId::from_realm_slug("test-tenant").unwrap();
        let repo = Arc::new(InMemoryAgentRepository::new());
        let event_bus = test_event_bus();
        let mut events = event_bus.subscribe();

        let agent = make_test_agent("test-agent", AgentScope::Tenant, &tenant_id);
        let agent_id = agent.id;
        repo.save_for_tenant(&tenant_id, &agent).await.unwrap();

        let service = AgentScopeService::new(repo, event_bus);
        let requester = unprivileged_requester(&tenant_id);

        let _ = service
            .change_scope(agent_id, AgentScope::Global, &requester)
            .await
            .unwrap_err();

        assert!(matches!(events.try_recv(), Err(EventBusError::Empty)));
    }

    /// AEGIS security-audits/020: only an operator identity changes a scope
    /// to global; the requester carries no role a caller could name.
    #[tokio::test]
    async fn a_non_operator_does_not_change_a_scope_to_global() {
        let tenant_id = TenantId::from_realm_slug("test-tenant").unwrap();
        let repo = Arc::new(InMemoryAgentRepository::new());
        let agent = make_test_agent("claimed-agent", AgentScope::Tenant, &tenant_id);
        let agent_id = agent.id;
        repo.save_for_tenant(&tenant_id, &agent).await.unwrap();
        let service = AgentScopeService::new(repo, test_event_bus());
        let requester = ScopeChangeRequester {
            user_id: "claimant".to_string(),
            tenant_id: tenant_id.clone(),
            operator: false,
        };
        let refused = service
            .change_scope(agent_id, AgentScope::Global, &requester)
            .await
            .expect_err("a non-operator is refused");
        assert!(
            matches!(refused, AgentScopeChangeError::Unauthorized { .. }),
            "{refused}"
        );
    }

    /// An operator identity changes a scope to global with no role string.
    #[tokio::test]
    async fn an_operator_identity_changes_a_scope_to_global_with_no_role_string() {
        let tenant_id = TenantId::from_realm_slug("test-tenant").unwrap();
        let repo = Arc::new(InMemoryAgentRepository::new());
        let agent = make_test_agent("op-agent", AgentScope::Tenant, &tenant_id);
        let agent_id = agent.id;
        repo.save_for_tenant(&tenant_id, &agent).await.unwrap();
        let service = AgentScopeService::new(repo, test_event_bus());
        let requester = ScopeChangeRequester {
            user_id: "op".to_string(),
            tenant_id: tenant_id.clone(),
            operator: true,
        };
        service
            .change_scope(agent_id, AgentScope::Global, &requester)
            .await
            .expect("an operator promotes");
    }

    /// A change to global is recorded: who, which agent, its version, from
    /// and to.
    #[tokio::test]
    async fn a_change_to_global_appends_an_audit_row() {
        use crate::domain::global_scope::GlobalScopeAction;
        use crate::infrastructure::repositories::postgres_global_scope_audit::InMemoryGlobalScopeAuditSink;
        let tenant_id = TenantId::from_realm_slug("test-tenant").unwrap();
        let repo = Arc::new(InMemoryAgentRepository::new());
        let agent = make_test_agent("audited-agent", AgentScope::Tenant, &tenant_id);
        let agent_id = agent.id;
        repo.save_for_tenant(&tenant_id, &agent).await.unwrap();
        let sink = Arc::new(InMemoryGlobalScopeAuditSink::new());
        let service = AgentScopeService::new(repo, test_event_bus()).with_audit(sink.clone());
        service
            .change_scope(
                agent_id,
                AgentScope::Global,
                &operator_requester(&tenant_id),
            )
            .await
            .unwrap();
        let rows = sink.rows().await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].actor_id, "operator-user");
        assert_eq!(rows[0].action, GlobalScopeAction::AgentScopeChange);
        assert_eq!(rows[0].target_resource, "agent:audited-agent@1.0.0");
        assert_eq!(rows[0].after_state["from"], "tenant");
        assert_eq!(rows[0].after_state["to"], "global");
    }
}

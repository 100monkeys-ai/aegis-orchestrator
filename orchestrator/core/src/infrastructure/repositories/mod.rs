// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Repository Implementations
//!
//! This module provides infrastructure implementations of repository abstractions
//! defined in the domain layer, following the Repository pattern from DDD.
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure
//! - **Purpose:** Persist and retrieve domain aggregates
//! - **Pattern:** Repository (DDD), Adapter (Hexagonal Architecture)
//!
//! # Available Implementations
//!
//! ## PostgreSQL Repositories
//!
//! Production-ready implementations backed by PostgreSQL:
//! - **PostgresAgentRepository** - Agent manifest persistence
//! - **PostgresExecutionRepository** - Execution state and history
//! - **PostgresWorkflowRepository** - Workflow definitions and versions
//! - **PostgresWorkflowExecutionRepository** - Workflow execution state
//!
//! ## In-Memory Repositories
//!
//! Lightweight implementations for testing and development:
//! - **InMemoryAgentRepository** - Thread-safe HashMap-backed storage
//! - **InMemoryExecutionRepository** - Ephemeral execution tracking
//! - **InMemoryWorkflowRepository** - Workflow definition cache
//!
//! # Usage
//!
//! ```ignore
//! use sqlx::PgPool;
//! use repositories::PostgresAgentRepository;
//!
//! let pool = PgPool::connect(&database_url).await?;
//! let repo = PostgresAgentRepository::new(pool);
//!
//! // Repository implements AgentRepository trait
//! let agent = repo.find_by_id(agent_id).await?;
//! ```
//!
//! # Design Principles
//!
//! 1. **Technology Agnostic**: Domain layer has no knowledge of persistence
//! 2. **Transactional Consistency**: Operations are atomic where possible
//! 3. **Error Mapping**: Infrastructure errors mapped to domain RepositoryError
//! 4. **Connection Pooling**: Efficient database connection management

pub mod agent_network_migration;
pub mod former_names_migration;
pub mod network_mode_migration;
pub mod postgres_admin_audit_log;
pub mod postgres_agent;
pub mod postgres_api_key;
pub mod postgres_approval_notices;
pub mod postgres_billing;
pub mod postgres_mcp_connection;
pub use postgres_billing::{BillingRepository, PostgresBillingRepository};
pub mod postgres_canvas;
pub mod postgres_credential;
pub mod postgres_deploy_environment;
pub mod postgres_execution;
pub mod postgres_execution_event_receipts;
pub use postgres_execution_event_receipts::InMemoryExecutionEventReceipts;
pub mod postgres_git_repo;
pub mod postgres_global_scope_audit;
pub mod postgres_goal;
pub mod postgres_harness;
pub mod postgres_host_apply;
pub mod postgres_host_state;
pub mod postgres_left_behind_repository;
pub mod postgres_operator_escalation;
pub mod postgres_profile;
pub mod postgres_provider_apply_holds;
pub mod postgres_provider_read_confirmation;
pub mod postgres_provider_registration;
pub mod postgres_provider_state;
pub mod postgres_publish_binding;
pub mod postgres_realm;
pub mod postgres_run_archive;
pub mod postgres_run_hold;
pub mod postgres_run_starts;
pub mod postgres_schedule;
pub mod postgres_script;
pub mod postgres_security_context;
pub mod postgres_step_logs;
pub mod postgres_stimulus_receipts;
pub mod postgres_storage_event;
pub mod postgres_storage_root_mark;
pub mod postgres_team;
pub mod postgres_team_bill_queue;
pub mod postgres_team_ownership;
pub mod postgres_team_plan_end;
pub mod postgres_team_plan_grant;
pub mod postgres_tenant;
pub mod postgres_tenant_use;
pub mod postgres_tool_approval;
pub mod postgres_vault_audit;
pub mod postgres_vault_delete_queue;
pub mod postgres_vault_owners;
pub mod postgres_volume;
pub mod postgres_volume_lease;
pub mod postgres_volume_mount;
pub mod postgres_webhook_source;
pub use postgres_api_key::PostgresApiKeyRepository;
pub use postgres_canvas::PostgresCanvasSessionRepository;
pub use postgres_credential::PostgresCredentialBindingRepository;
pub use postgres_git_repo::PostgresGitRepoBindingRepository;
pub use postgres_left_behind_repository::PostgresLeftBehindStore;
pub use postgres_mcp_connection::PostgresMcpConnectionRepository;
pub use postgres_realm::PostgresRealmRepository;
pub use postgres_run_hold::{PostgresGitStepLocks, PostgresRunHoldStore};
pub use postgres_script::PostgresScriptRepository;
pub use postgres_team::{PgMembershipRepository, PgTeamInvitationRepository, PgTeamRepository};
pub use postgres_team_plan_grant::PostgresTeamPlanGrantRepository;
#[cfg(test)]
mod named_columns_tests;
#[cfg(test)]
mod postgres_security_context_tests;
pub mod postgres_workflow;
pub mod postgres_workflow_execution;
pub mod postgres_workload_identity;
pub mod postgres_workload_identity_exchange;
#[cfg(test)]
pub(crate) mod test_db;

use crate::domain::agent::AgentStatus;
use crate::domain::agent::{Agent, AgentId, AgentScope};
use crate::domain::execution::{Execution, ExecutionId};
use crate::domain::repository::{AgentListing, StatusFilter, WorkflowListing};
use crate::domain::repository::{
    AgentRepository, ExecutionRepository, RepositoryError, StorageEventRepository,
    WorkflowRepository,
};
use crate::domain::tenant::TenantId;
use crate::domain::workflow::{Workflow, WorkflowId, WorkflowScope, WorkflowStatus};
use async_trait::async_trait;
use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::{Arc, RwLock};

#[derive(Clone)]
pub struct InMemoryAgentRepository {
    agents: Arc<RwLock<HashMap<TenantId, HashMap<AgentId, Agent>>>>,
}

impl InMemoryAgentRepository {
    pub fn new() -> Self {
        Self {
            agents: Arc::new(RwLock::new(HashMap::new())),
        }
    }
}

impl Default for InMemoryAgentRepository {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl AgentRepository for InMemoryAgentRepository {
    async fn save_for_tenant(
        &self,
        tenant_id: &TenantId,
        agent: &Agent,
    ) -> Result<(), RepositoryError> {
        let mut agents = self.agents.write().unwrap();
        agents
            .entry(tenant_id.clone())
            .or_default()
            .insert(agent.id, agent.clone());
        Ok(())
    }

    async fn find_by_id_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: AgentId,
    ) -> Result<Option<Agent>, RepositoryError> {
        let agents = self.agents.read().unwrap();
        Ok(agents
            .get(tenant_id)
            .and_then(|tenant_agents| tenant_agents.get(&id))
            .cloned())
    }

    async fn find_by_name_for_tenant(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> Result<Option<Agent>, RepositoryError> {
        // AEGIS ADR-148: the newest live row of the name by `created_at`,
        // never the greatest version text.
        let agents = self.agents.read().unwrap();
        Ok(agents.get(tenant_id).and_then(|tenant_agents| {
            tenant_agents
                .values()
                .filter(|a| a.name == name && a.status != AgentStatus::Archived)
                .max_by_key(|a| a.created_at)
                .cloned()
        }))
    }

    async fn find_by_name_and_version_for_tenant(
        &self,
        tenant_id: &TenantId,
        name: &str,
        version: &str,
    ) -> Result<Option<Agent>, RepositoryError> {
        let agents = self.agents.read().unwrap();
        Ok(agents.get(tenant_id).and_then(|tenant_agents| {
            tenant_agents
                .values()
                .find(|a| a.name == name && a.manifest.metadata.version == version)
                .cloned()
        }))
    }

    async fn list_all_for_tenant(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Vec<Agent>, RepositoryError> {
        self.list_by_status(AgentListing::Tenant(tenant_id), StatusFilter::Active)
            .await
    }

    async fn list_all(&self) -> Result<Vec<Agent>, RepositoryError> {
        self.list_by_status(AgentListing::All, StatusFilter::Active)
            .await
    }

    async fn list_by_name_for_tenant(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> Result<Vec<Agent>, RepositoryError> {
        let agents = self.agents.read().unwrap();
        let mut rows: Vec<Agent> = agents
            .get(tenant_id)
            .into_iter()
            .flat_map(|tenant_agents| tenant_agents.values())
            .filter(|a| a.name == name)
            .cloned()
            .collect();
        rows.sort_by_key(|a| Reverse(a.created_at));
        Ok(rows)
    }

    async fn list_by_status(
        &self,
        listing: AgentListing<'_>,
        filter: StatusFilter,
    ) -> Result<Vec<Agent>, RepositoryError> {
        let agents = self.agents.read().unwrap();
        let system_tid = TenantId::system();
        let mut result: Vec<Agent> = Vec::new();
        for (tid, tenant_agents) in agents.iter() {
            for a in tenant_agents.values() {
                let listed = match listing {
                    AgentListing::All => true,
                    AgentListing::Tenant(tenant_id) => tid == tenant_id,
                    AgentListing::Visible(tenant_id) => match &a.scope {
                        AgentScope::Tenant => tid == tenant_id,
                        AgentScope::Global => tid == &system_tid,
                    },
                };
                if listed && filter.admits_agent(&a.status) {
                    result.push(a.clone());
                }
            }
        }
        result.sort_by(|a, b| a.name.cmp(&b.name).then(b.created_at.cmp(&a.created_at)));
        Ok(result)
    }

    async fn list_versions_for_tenant(
        &self,
        _tenant_id: &TenantId,
        _agent_id: AgentId,
    ) -> Result<Vec<crate::domain::repository::AgentVersion>, RepositoryError> {
        // In-memory repo does not track version history
        Ok(Vec::new())
    }

    async fn list_visible_for_tenant(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Vec<Agent>, RepositoryError> {
        self.list_by_status(AgentListing::Visible(tenant_id), StatusFilter::Active)
            .await
    }

    async fn update_scope(
        &self,
        id: AgentId,
        new_scope: AgentScope,
        new_tenant_id: &TenantId,
    ) -> Result<(), RepositoryError> {
        let mut agents = self.agents.write().unwrap();
        // Find and remove the agent from its current tenant bucket
        let mut found: Option<Agent> = None;
        for tenant_agents in agents.values_mut() {
            if let Some(agent) = tenant_agents.remove(&id) {
                found = Some(agent);
                break;
            }
        }
        let mut agent =
            found.ok_or_else(|| RepositoryError::NotFound(format!("Agent {} not found", id.0)))?;
        agent.scope = new_scope;
        agent.tenant_id = new_tenant_id.clone();
        agents
            .entry(new_tenant_id.clone())
            .or_default()
            .insert(id, agent);
        Ok(())
    }

    async fn resolve_by_name(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> Result<Option<Agent>, RepositoryError> {
        let agents = self.agents.read().unwrap();
        let system_tid = TenantId::system();

        // Priority: tenant-scoped > global
        let mut tenant_match: Option<Agent> = None;
        let mut global_match: Option<Agent> = None;

        // AEGIS ADR-148: live rows only, the newest by `created_at`.
        let newer = |current: &Option<Agent>, agent: &Agent| {
            current
                .as_ref()
                .is_none_or(|c| agent.created_at > c.created_at)
        };
        for (tid, tenant_agents) in agents.iter() {
            for agent in tenant_agents
                .values()
                .filter(|a| a.name == name && a.status != AgentStatus::Archived)
            {
                match &agent.scope {
                    AgentScope::Tenant => {
                        if tid == tenant_id && newer(&tenant_match, agent) {
                            tenant_match = Some(agent.clone());
                        }
                    }
                    AgentScope::Global => {
                        if tid == &system_tid && newer(&global_match, agent) {
                            global_match = Some(agent.clone());
                        }
                    }
                }
            }
        }

        Ok(tenant_match.or(global_match))
    }

    async fn find_by_id_visible(
        &self,
        tenant_id: &TenantId,
        id: AgentId,
    ) -> Result<Option<Agent>, RepositoryError> {
        if let Some(agent) = self.find_by_id_for_tenant(tenant_id, id).await? {
            return Ok(Some(agent));
        }
        let system_tenant = TenantId::system();
        if tenant_id.as_str() != "aegis-system" {
            return self.find_by_id_for_tenant(&system_tenant, id).await;
        }
        Ok(None)
    }

    async fn count_active(&self, tenant_id: &TenantId) -> Result<u64, RepositoryError> {
        let agents = self.agents.read().unwrap();
        let count = agents
            .get(tenant_id)
            .map(|tenant_agents| {
                tenant_agents
                    .values()
                    .filter(|a| matches!(a.status, crate::domain::agent::AgentStatus::Active))
                    .count() as u64
            })
            .unwrap_or(0);
        Ok(count)
    }
}

// AgentLifecycleService implementation for in-memory use
use crate::application::agent::AgentLifecycleService;
use crate::domain::agent::AgentManifest;

#[async_trait]
impl AgentLifecycleService for InMemoryAgentRepository {
    async fn list_agent_versions_by_name(
        &self,
        _: &crate::domain::tenant::TenantId,
        _: &str,
    ) -> anyhow::Result<Vec<crate::domain::agent::Agent>> {
        Ok(Vec::new())
    }

    async fn change_agent_status(
        &self,
        _: &crate::domain::tenant::TenantId,
        _: &str,
        _: Option<&str>,
        _: crate::domain::agent::AgentStatus,
    ) -> anyhow::Result<crate::domain::repository::StatusChange<crate::domain::agent::Agent>> {
        Ok(crate::domain::repository::StatusChange::NotFound)
    }

    async fn deploy_agent_for_tenant(
        &self,
        tenant_id: &TenantId,
        manifest: AgentManifest,
        force: bool,
        scope: AgentScope,
        _caller_identity: Option<&crate::domain::iam::UserIdentity>,
    ) -> anyhow::Result<AgentId> {
        if let Some(existing) = self
            .find_by_name_for_tenant(tenant_id, &manifest.metadata.name)
            .await?
        {
            let existing_version = &existing.manifest.metadata.version;
            let incoming_version = &manifest.metadata.version;

            if existing_version == incoming_version {
                if !force {
                    anyhow::bail!(
                        "Agent '{}' version '{}' is already deployed (ID: {}). \
                         Use --force to overwrite it.",
                        existing.name,
                        existing_version,
                        existing.id.0
                    );
                }
                let mut updated = existing.clone();
                updated.update_manifest(manifest);
                self.save_for_tenant(tenant_id, &updated)
                    .await
                    .map_err(|e| anyhow::anyhow!("Failed to save agent: {e}"))?;
                return Ok(updated.id);
            }

            // Different version — update in place (preserve existing scope).
            let mut updated = existing.clone();
            updated.update_manifest(manifest);
            self.save_for_tenant(tenant_id, &updated)
                .await
                .map_err(|e| anyhow::anyhow!("Failed to save agent: {e}"))?;
            return Ok(updated.id);
        }

        let mut agent = Agent::new(manifest);
        agent.scope = scope;
        agent.tenant_id = tenant_id.clone();
        let id = agent.id;
        self.save_for_tenant(tenant_id, &agent)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to save agent: {e}"))?;
        Ok(id)
    }

    async fn get_agent_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: AgentId,
    ) -> anyhow::Result<Agent> {
        self.find_by_id_for_tenant(tenant_id, id)
            .await
            .map_err(|e| anyhow::anyhow!("Repository error: {e}"))?
            .ok_or_else(|| anyhow::anyhow!("Agent not found"))
    }

    async fn update_agent_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: AgentId,
        manifest: AgentManifest,
    ) -> anyhow::Result<()> {
        let mut agent = self.get_agent_for_tenant(tenant_id, id).await?;
        agent.update_manifest(manifest);
        self.save_for_tenant(tenant_id, &agent)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to update agent: {e}"))
    }

    async fn list_agents_for_tenant(&self, tenant_id: &TenantId) -> anyhow::Result<Vec<Agent>> {
        self.list_all_for_tenant(tenant_id)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to list agents: {e}"))
    }

    async fn list_agents_visible_for_tenant(
        &self,
        tenant_id: &TenantId,
    ) -> anyhow::Result<Vec<Agent>> {
        self.list_visible_for_tenant(tenant_id)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to list visible agents: {e}"))
    }

    async fn lookup_agent_for_tenant(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> anyhow::Result<Option<AgentId>> {
        let agent = self
            .find_by_name_for_tenant(tenant_id, name)
            .await
            .map_err(|e| anyhow::anyhow!("Repository error: {e}"))?;
        Ok(agent.map(|a| a.id))
    }

    async fn lookup_agent_visible_for_tenant(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> anyhow::Result<Option<AgentId>> {
        let agent = self
            .resolve_by_name(tenant_id, name)
            .await
            .map_err(|e| anyhow::anyhow!("Repository error: {e}"))?;
        Ok(agent.map(|a| a.id))
    }

    async fn lookup_agent_for_tenant_with_version(
        &self,
        tenant_id: &TenantId,
        name: &str,
        version: &str,
    ) -> anyhow::Result<Option<AgentId>> {
        let agents = self.agents.read().unwrap();
        let tenant_agents = match agents.get(tenant_id) {
            Some(m) => m,
            None => return Ok(None),
        };
        Ok(tenant_agents
            .values()
            .find(|a| a.name == name && a.manifest.metadata.version == version)
            .map(|a| a.id))
    }

    async fn list_versions_for_tenant(
        &self,
        _tenant_id: &TenantId,
        _agent_id: AgentId,
    ) -> anyhow::Result<Vec<crate::domain::repository::AgentVersion>> {
        // In-memory repo does not track version history
        Ok(Vec::new())
    }

    async fn get_agent_visible(&self, tenant_id: &TenantId, id: AgentId) -> anyhow::Result<Agent> {
        self.find_by_id_visible(tenant_id, id)
            .await
            .map_err(|e| anyhow::anyhow!("Repository error: {e}"))?
            .ok_or_else(|| anyhow::anyhow!("Agent not found"))
    }
}

#[derive(Clone)]
pub struct InMemoryExecutionRepository {
    executions: Arc<RwLock<HashMap<TenantId, HashMap<ExecutionId, Execution>>>>,
}

impl InMemoryExecutionRepository {
    pub fn new() -> Self {
        Self {
            executions: Arc::new(RwLock::new(HashMap::new())),
        }
    }
}

impl Default for InMemoryExecutionRepository {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ExecutionRepository for InMemoryExecutionRepository {
    async fn save_for_tenant(
        &self,
        tenant_id: &TenantId,
        execution: &Execution,
    ) -> Result<(), RepositoryError> {
        let mut executions = self.executions.write().unwrap();
        let of_tenant = executions.entry(tenant_id.clone()).or_default();
        let mut saved = execution.clone();
        if let Some(ended) = of_tenant.get(&saved.id).filter(|e| e.is_completed()) {
            saved.status = ended.status.clone();
            saved.error = ended.error.clone();
            saved.ended_at = ended.ended_at;
        }
        of_tenant.insert(saved.id, saved);
        Ok(())
    }

    async fn end_for_tenant(
        &self,
        tenant_id: &TenantId,
        execution: &Execution,
    ) -> Result<bool, RepositoryError> {
        let mut executions = self.executions.write().unwrap();
        let of_tenant = executions.entry(tenant_id.clone()).or_default();
        if of_tenant
            .get(&execution.id)
            .is_some_and(|e| e.is_completed())
        {
            return Ok(false);
        }
        of_tenant.insert(execution.id, execution.clone());
        Ok(true)
    }

    async fn find_by_id_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<Option<Execution>, RepositoryError> {
        let executions = self.executions.read().unwrap();
        Ok(executions
            .get(tenant_id)
            .and_then(|tenant_execs| tenant_execs.get(&id))
            .cloned())
    }

    async fn find_by_agent_for_tenant(
        &self,
        tenant_id: &TenantId,
        agent_id: AgentId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Execution>, RepositoryError> {
        let executions = self.executions.read().unwrap();
        let mut results: Vec<Execution> = executions
            .get(tenant_id)
            .into_iter()
            .flat_map(|tenant_execs| tenant_execs.values())
            .filter(|e| e.agent_id == agent_id)
            .cloned()
            .collect();
        results.sort_by_key(|e| Reverse(e.started_at));
        Ok(results.into_iter().skip(offset).take(limit).collect())
    }

    async fn find_by_workflow_for_tenant(
        &self,
        _tenant_id: &TenantId,
        _workflow_id: crate::domain::workflow::WorkflowId,
        _limit: usize,
        _offset: usize,
    ) -> Result<Vec<Execution>, RepositoryError> {
        // In-memory repo does not track workflow-to-execution relationships
        Ok(Vec::new())
    }

    async fn find_by_workflow_execution_for_tenant(
        &self,
        tenant_id: &TenantId,
        workflow_execution_id: uuid::Uuid,
    ) -> Result<Vec<Execution>, RepositoryError> {
        let executions = self.executions.read().unwrap();
        let mut steps: Vec<Execution> = executions
            .get(tenant_id)
            .into_iter()
            .flat_map(|tenant_execs| tenant_execs.values())
            .filter(|e| e.input.workflow_execution_id == Some(workflow_execution_id))
            .cloned()
            .collect();
        steps.sort_by_key(|e| (e.started_at, e.id.0));
        Ok(steps)
    }

    async fn find_started_by_for_tenant(
        &self,
        tenant_id: &TenantId,
        person: &str,
        agent_id: Option<AgentId>,
        workflow_ids: &[crate::domain::workflow::WorkflowId],
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Execution>, RepositoryError> {
        if !workflow_ids.is_empty() {
            // In-memory repo does not track workflow-to-execution relationships
            return Ok(Vec::new());
        }
        let executions = self.executions.read().unwrap();
        let mut started: Vec<Execution> = executions
            .get(tenant_id)
            .into_iter()
            .flat_map(|tenant_execs| tenant_execs.values())
            .filter(|e| e.initiating_user_sub.as_deref() == Some(person))
            .filter(|e| agent_id.is_none_or(|agent_id| e.agent_id == agent_id))
            .cloned()
            .collect();
        started.sort_by_key(|e| Reverse((e.started_at, e.id.0)));
        Ok(started.into_iter().skip(offset).take(limit).collect())
    }

    async fn find_recent_for_tenant(
        &self,
        tenant_id: &TenantId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Execution>, RepositoryError> {
        let executions = self.executions.read().unwrap();
        let mut execution_list: Vec<Execution> = executions
            .get(tenant_id)
            .map(|tenant_execs| tenant_execs.values().cloned().collect())
            .unwrap_or_default();
        // Sort by started_at desc
        execution_list.sort_by_key(|e| Reverse(e.started_at));
        Ok(execution_list
            .into_iter()
            .skip(offset)
            .take(limit)
            .collect())
    }

    async fn list_recent_all_paginated(
        &self,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Execution>, RepositoryError> {
        let executions = self.executions.read().unwrap();
        let mut all: Vec<Execution> = executions
            .values()
            .flat_map(|tenant_execs| tenant_execs.values().cloned())
            .collect();
        all.sort_by_key(|e| Reverse(e.started_at));
        Ok(all.into_iter().skip(offset).take(limit).collect())
    }

    async fn delete_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<(), RepositoryError> {
        let mut executions = self.executions.write().unwrap();
        if let Some(tenant_execs) = executions.get_mut(tenant_id) {
            if tenant_execs
                .get(&id)
                .is_some_and(|run| run.status.has_ended())
            {
                tenant_execs.remove(&id);
            }
        }
        Ok(())
    }

    async fn count_by_agent_for_tenant(
        &self,
        tenant_id: &TenantId,
        agent_id: AgentId,
    ) -> Result<i64, RepositoryError> {
        let executions = self.executions.read().unwrap();
        let count = executions
            .get(tenant_id)
            .map(|tenant_execs| {
                tenant_execs
                    .values()
                    .filter(|e| e.agent_id == agent_id)
                    .count() as i64
            })
            .unwrap_or(0);
        Ok(count)
    }

    /// The tenant bucket holding execution `id`, for an operator's read of it
    /// (AEGIS DEC-83 c7; [`ExecutionRepository::find_by_id_for_operator`]).
    async fn tenant_of_execution_for_operator(
        &self,
        _operator: &crate::domain::repository::OperatorRead,
        id: ExecutionId,
    ) -> Result<Option<TenantId>, RepositoryError> {
        let executions = self.executions.read().unwrap();
        Ok(executions
            .iter()
            .find(|(_, tenant_execs)| tenant_execs.contains_key(&id))
            .map(|(tenant_id, _)| tenant_id.clone()))
    }

    /// Look up an execution by ID across all tenants.
    ///
    /// Internal service-to-service use only. Returns the first execution matching
    /// the given ID regardless of which tenant bucket it lives in.
    async fn find_by_id_unscoped(
        &self,
        id: ExecutionId,
    ) -> Result<Option<Execution>, RepositoryError> {
        let executions = self.executions.read().unwrap();
        Ok(executions
            .values()
            .flat_map(|tenant_execs| tenant_execs.get(&id))
            .next()
            .cloned())
    }

    async fn take_unfinished_left_by_earlier_process(
        &self,
    ) -> Result<Vec<Execution>, RepositoryError> {
        let executions = self.executions.read().unwrap();
        let mut unfinished: Vec<Execution> = executions
            .values()
            .flat_map(|tenant_execs| tenant_execs.values())
            .filter(|e| {
                matches!(
                    e.status,
                    crate::domain::execution::ExecutionStatus::Running
                        | crate::domain::execution::ExecutionStatus::Pending
                )
            })
            .cloned()
            .collect();
        unfinished.sort_by_key(|e| Reverse(e.started_at));
        Ok(unfinished)
    }

    async fn unfinished_below_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: ExecutionId,
    ) -> Result<Vec<ExecutionId>, RepositoryError> {
        let executions = self.executions.read().unwrap();
        let Some(tenant_execs) = executions.get(tenant_id) else {
            return Ok(Vec::new());
        };
        let mut below: Vec<&Execution> = Vec::new();
        let mut parents = vec![id];
        while let Some(parent) = parents.pop() {
            for execution in tenant_execs.values() {
                if execution.hierarchy.parent_execution_id == Some(parent)
                    && !below.iter().any(|e| e.id == execution.id)
                {
                    below.push(execution);
                    parents.push(execution.id);
                }
            }
        }
        below.retain(|e| {
            matches!(
                e.status,
                crate::domain::execution::ExecutionStatus::Running
                    | crate::domain::execution::ExecutionStatus::Pending
            )
        });
        below.sort_by_key(|e| (e.started_at, e.id.0));
        Ok(below.into_iter().map(|e| e.id).collect())
    }

    async fn unfinished_for_tenant(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Vec<ExecutionId>, RepositoryError> {
        let executions = self.executions.read().unwrap();
        let mut unfinished: Vec<&Execution> = executions
            .get(tenant_id)
            .into_iter()
            .flat_map(|tenant_execs| tenant_execs.values())
            .filter(|e| {
                matches!(
                    e.status,
                    crate::domain::execution::ExecutionStatus::Running
                        | crate::domain::execution::ExecutionStatus::Pending
                )
            })
            .collect();
        unfinished.sort_by_key(|e| e.started_at);
        Ok(unfinished.into_iter().map(|e| e.id).collect())
    }

    /// Every unfinished execution: this repository has no owners.
    async fn unfinished_of_this_process(&self) -> Result<Vec<Execution>, RepositoryError> {
        self.take_unfinished_left_by_earlier_process().await
    }

    async fn count_running(&self, tenant_id: &TenantId) -> Result<u64, RepositoryError> {
        let executions = self.executions.read().unwrap();
        let count = executions
            .get(tenant_id)
            .map(|tenant_execs| {
                tenant_execs
                    .values()
                    .filter(|e| {
                        matches!(
                            e.status,
                            crate::domain::execution::ExecutionStatus::Running
                                | crate::domain::execution::ExecutionStatus::Pending
                        )
                    })
                    .count() as u64
            })
            .unwrap_or(0);
        Ok(count)
    }
}

/// An ephemeral version's key: tenant, name and version (ADR-173 D2).
type EphemeralKey = (TenantId, String, String);

#[derive(Clone)]
pub struct InMemoryWorkflowRepository {
    workflows: Arc<RwLock<HashMap<TenantId, HashMap<WorkflowId, Workflow>>>>,
    /// Ephemeral versions, apart from the named workflows: no read by name
    /// or list sees them; a read by id does.
    ephemeral:
        Arc<RwLock<HashMap<EphemeralKey, crate::domain::repository::EphemeralWorkflowVersion>>>,
}

impl InMemoryWorkflowRepository {
    pub fn new() -> Self {
        Self {
            workflows: Arc::new(RwLock::new(HashMap::new())),
            ephemeral: Arc::new(RwLock::new(HashMap::new())),
        }
    }
}

impl Default for InMemoryWorkflowRepository {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl WorkflowRepository for InMemoryWorkflowRepository {
    async fn find_ephemeral_for_tenant(
        &self,
        tenant_id: &TenantId,
        name: &str,
        version: &str,
    ) -> Result<Option<crate::domain::repository::EphemeralWorkflowVersion>, RepositoryError> {
        Ok(self
            .ephemeral
            .read()
            .unwrap()
            .get(&(tenant_id.clone(), name.to_string(), version.to_string()))
            .cloned())
    }

    async fn ephemeral_name_exists(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> Result<bool, RepositoryError> {
        Ok(self
            .ephemeral
            .read()
            .unwrap()
            .keys()
            .any(|(tenant, held, _)| tenant == tenant_id && held == name))
    }

    async fn list_ephemeral(
        &self,
        listing: WorkflowListing<'_>,
        filter: StatusFilter,
        name: Option<&str>,
    ) -> Result<Vec<Workflow>, RepositoryError> {
        let mut rows: Vec<(TenantId, Workflow)> =
            self.ephemeral
                .read()
                .unwrap()
                .iter()
                .filter(|((tenant, held, _), version)| {
                    let listed = match listing {
                        WorkflowListing::All => true,
                        WorkflowListing::Global => false,
                        WorkflowListing::Visible(tenant_id)
                        | WorkflowListing::Tenant(tenant_id) => tenant == tenant_id,
                    };
                    listed
                        && name.is_none_or(|name| held == name)
                        && filter.admits_workflow(version.workflow.status)
                })
                .map(|((tenant, _, _), version)| (tenant.clone(), version.workflow.clone()))
                .collect();
        rows.sort_by(|(tenant_a, a), (tenant_b, b)| {
            tenant_a
                .as_str()
                .cmp(tenant_b.as_str())
                .then_with(|| a.metadata.name.cmp(&b.metadata.name))
                .then_with(|| b.created_at.cmp(&a.created_at))
        });
        Ok(rows.into_iter().map(|(_, workflow)| workflow).collect())
    }

    async fn save_ephemeral_for_tenant(
        &self,
        tenant_id: &TenantId,
        version: &crate::domain::repository::EphemeralWorkflowVersion,
    ) -> Result<crate::domain::repository::EphemeralWorkflowVersion, RepositoryError> {
        let key = (
            tenant_id.clone(),
            version.workflow.metadata.name.clone(),
            version
                .workflow
                .metadata
                .version
                .clone()
                .unwrap_or_default(),
        );
        Ok(self
            .ephemeral
            .write()
            .unwrap()
            .entry(key)
            .or_insert_with(|| version.clone())
            .clone())
    }

    async fn save_for_tenant(
        &self,
        tenant_id: &TenantId,
        workflow: &Workflow,
    ) -> Result<(), RepositoryError> {
        let mut workflows = self.workflows.write().unwrap();
        workflows
            .entry(tenant_id.clone())
            .or_default()
            .insert(workflow.id, workflow.clone());
        Ok(())
    }

    async fn find_by_id_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: WorkflowId,
    ) -> Result<Option<Workflow>, RepositoryError> {
        let found = {
            let workflows = self.workflows.read().unwrap();
            workflows
                .get(tenant_id)
                .and_then(|tenant_workflows| tenant_workflows.get(&id))
                .cloned()
        };
        Ok(found.or_else(|| {
            self.ephemeral
                .read()
                .unwrap()
                .iter()
                .find(|((tenant, _, _), version)| tenant == tenant_id && version.workflow.id == id)
                .map(|(_, version)| version.workflow.clone())
        }))
    }

    async fn find_by_name_for_tenant(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> Result<Option<Workflow>, RepositoryError> {
        let workflows = self.workflows.read().unwrap();
        Ok(workflows.get(tenant_id).and_then(|tenant_workflows| {
            // AEGIS ADR-148: the newest active row of the name by
            // `created_at`, never the greatest version text.
            tenant_workflows
                .values()
                .filter(|w| w.metadata.name == name && w.status == WorkflowStatus::Active)
                .max_by_key(|w| w.created_at)
                .cloned()
        }))
    }

    async fn find_by_name_and_version_for_tenant(
        &self,
        tenant_id: &TenantId,
        name: &str,
        version: &str,
    ) -> Result<Option<Workflow>, RepositoryError> {
        let workflows = self.workflows.read().unwrap();
        Ok(workflows.get(tenant_id).and_then(|tenant_workflows| {
            tenant_workflows
                .values()
                .find(|w| w.metadata.name == name && w.metadata.version.as_deref() == Some(version))
                .cloned()
        }))
    }

    async fn list_by_name_for_tenant(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> Result<Vec<Workflow>, RepositoryError> {
        let workflows = self.workflows.read().unwrap();
        let mut results: Vec<Workflow> = workflows
            .get(tenant_id)
            .into_iter()
            .flat_map(|tenant_workflows| tenant_workflows.values())
            .filter(|w| w.metadata.name == name)
            .cloned()
            .collect();
        results.sort_by_key(|w| Reverse(w.created_at));
        Ok(results)
    }

    async fn list_all_for_tenant(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Vec<Workflow>, RepositoryError> {
        self.list_by_status(WorkflowListing::Tenant(tenant_id), StatusFilter::Active)
            .await
    }

    async fn list_all(&self) -> Result<Vec<Workflow>, RepositoryError> {
        self.list_by_status(WorkflowListing::All, StatusFilter::Active)
            .await
    }

    async fn list_by_status(
        &self,
        listing: WorkflowListing<'_>,
        filter: StatusFilter,
    ) -> Result<Vec<Workflow>, RepositoryError> {
        let workflows = self.workflows.read().unwrap();
        let system_tenant = TenantId::system();
        let mut result: Vec<Workflow> = Vec::new();
        for (tid, tenant_wfs) in workflows.iter() {
            for w in tenant_wfs.values() {
                let listed = match listing {
                    WorkflowListing::All => true,
                    WorkflowListing::Global => {
                        tid == &system_tenant && w.scope == WorkflowScope::Global
                    }
                    WorkflowListing::Tenant(tenant_id) => tid == tenant_id,
                    WorkflowListing::Visible(tenant_id) => {
                        (tid == tenant_id && w.scope == WorkflowScope::Tenant)
                            || (tid == &system_tenant && w.scope == WorkflowScope::Global)
                    }
                };
                if listed && filter.admits_workflow(w.status) {
                    result.push(w.clone());
                }
            }
        }
        result.sort_by(|a, b| {
            a.metadata
                .name
                .cmp(&b.metadata.name)
                .then(b.created_at.cmp(&a.created_at))
        });
        Ok(result)
    }

    async fn resolve_by_name(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> Result<Option<Workflow>, RepositoryError> {
        let workflows = self.workflows.read().unwrap();
        let system_tenant = TenantId::system();

        // Scope priority: tenant=0 (best), global=1 (worst).
        let scope_priority = |w: &Workflow| -> u8 {
            match &w.scope {
                WorkflowScope::Tenant => 0,
                WorkflowScope::Global => 1,
            }
        };

        let mut candidates: Vec<&Workflow> = Vec::new();

        // Tenant scope
        if let Some(tenant_wfs) = workflows.get(tenant_id) {
            for w in tenant_wfs.values() {
                if w.metadata.name == name
                    && w.scope == WorkflowScope::Tenant
                    && w.status == WorkflowStatus::Active
                {
                    candidates.push(w);
                }
            }
        }

        // Global scope
        if let Some(global_wfs) = workflows.get(&system_tenant) {
            for w in global_wfs.values() {
                if w.metadata.name == name
                    && w.scope == WorkflowScope::Global
                    && w.status == WorkflowStatus::Active
                {
                    candidates.push(w);
                }
            }
        }

        // Sort by priority (ascending), then the newest by `created_at`
        // (AEGIS ADR-148), never the greatest version text.
        candidates.sort_by(|a, b| {
            scope_priority(a)
                .cmp(&scope_priority(b))
                .then_with(|| b.created_at.cmp(&a.created_at))
        });

        Ok(candidates.first().cloned().cloned())
    }

    async fn resolve_by_name_and_version(
        &self,
        tenant_id: &TenantId,
        name: &str,
        version: &str,
    ) -> Result<Option<Workflow>, RepositoryError> {
        let workflows = self.workflows.read().unwrap();
        let system_tenant = TenantId::system();

        // Tenant scope (highest priority)
        if let Some(tenant_wfs) = workflows.get(tenant_id) {
            for w in tenant_wfs.values() {
                if w.metadata.name == name
                    && w.metadata.version.as_deref() == Some(version)
                    && w.scope == WorkflowScope::Tenant
                {
                    return Ok(Some(w.clone()));
                }
            }
        }

        // Global scope
        if let Some(global_wfs) = workflows.get(&system_tenant) {
            for w in global_wfs.values() {
                if w.metadata.name == name
                    && w.metadata.version.as_deref() == Some(version)
                    && w.scope == WorkflowScope::Global
                {
                    return Ok(Some(w.clone()));
                }
            }
        }

        Ok(None)
    }

    async fn list_visible(&self, tenant_id: &TenantId) -> Result<Vec<Workflow>, RepositoryError> {
        self.list_by_status(WorkflowListing::Visible(tenant_id), StatusFilter::Active)
            .await
    }

    async fn list_global(&self) -> Result<Vec<Workflow>, RepositoryError> {
        self.list_by_status(WorkflowListing::Global, StatusFilter::Active)
            .await
    }

    async fn update_scope(
        &self,
        id: WorkflowId,
        new_scope: WorkflowScope,
        new_tenant_id: &TenantId,
    ) -> Result<(), RepositoryError> {
        let mut workflows = self.workflows.write().unwrap();

        // Find the workflow across all tenants
        let mut found = None;
        for (tid, tenant_wfs) in workflows.iter() {
            if let Some(w) = tenant_wfs.get(&id) {
                found = Some((tid.clone(), w.clone()));
                break;
            }
        }

        let (old_tenant_id, mut workflow) =
            found.ok_or_else(|| RepositoryError::NotFound(format!("Workflow {id} not found")))?;

        // Remove from old tenant
        if let Some(tenant_wfs) = workflows.get_mut(&old_tenant_id) {
            tenant_wfs.remove(&id);
        }

        // Update scope and tenant
        workflow.scope = new_scope;
        workflow.tenant_id = new_tenant_id.clone();

        // Insert under new tenant
        workflows
            .entry(new_tenant_id.clone())
            .or_default()
            .insert(id, workflow);

        Ok(())
    }

    async fn find_by_name_visible(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> Result<Option<Workflow>, RepositoryError> {
        if let Some(workflow) = self.find_by_name_for_tenant(tenant_id, name).await? {
            return Ok(Some(workflow));
        }
        let system_tenant = TenantId::system();
        if tenant_id.as_str() != "aegis-system" {
            return self.find_by_name_for_tenant(&system_tenant, name).await;
        }
        Ok(None)
    }
}

#[derive(Clone)]
pub struct InMemoryWorkflowExecutionRepository {
    executions: Arc<
        RwLock<
            HashMap<
                TenantId,
                HashMap<
                    crate::domain::execution::ExecutionId,
                    crate::domain::workflow::WorkflowExecution,
                >,
            >,
        >,
    >,
    events: Arc<
        RwLock<
            HashMap<
                crate::domain::execution::ExecutionId,
                Vec<crate::domain::workflow::WorkflowExecutionEventRecord>,
            >,
        >,
    >,
}

impl InMemoryWorkflowExecutionRepository {
    pub fn new() -> Self {
        Self {
            executions: Arc::new(RwLock::new(HashMap::new())),
            events: Arc::new(RwLock::new(HashMap::new())),
        }
    }
}

impl Default for InMemoryWorkflowExecutionRepository {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl crate::domain::repository::WorkflowExecutionRepository
    for InMemoryWorkflowExecutionRepository
{
    async fn save_for_tenant(
        &self,
        tenant_id: &TenantId,
        execution: &crate::domain::workflow::WorkflowExecution,
    ) -> Result<(), RepositoryError> {
        let mut executions = self.executions.write().unwrap();
        let tenant_executions = executions.entry(tenant_id.clone()).or_default();
        let mut stored = execution.clone();
        // The starter is set once and never cleared, as the Postgres
        // repository's COALESCE keeps it (migration 041).
        if let Some(previous) = tenant_executions.get(&execution.id) {
            if stored.initiating_user_sub.is_none() {
                stored.initiating_user_sub = previous.initiating_user_sub.clone();
            }
            if stored.initiating_identity_kind.is_none() {
                stored.initiating_identity_kind = previous.initiating_identity_kind.clone();
            }
            if stored.workload_initiator.is_none() {
                stored.workload_initiator = previous.workload_initiator.clone();
            }
            if stored.key_scopes.is_none() {
                stored.key_scopes = previous.key_scopes.clone();
            }
            // Running states are written by add and remove alone, as the
            // Postgres repository's upsert keeps them.
            stored.running_states = previous.running_states.clone();
            // A run stays on the edge host it was placed on (migration 158).
            stored.edge_id = previous.edge_id.or(stored.edge_id);
            // The run that started it is never changed (migration 213).
            stored.parent_execution_id = previous.parent_execution_id;
        }
        if matches!(
            stored.status,
            crate::domain::execution::ExecutionStatus::Completed
                | crate::domain::execution::ExecutionStatus::Failed
                | crate::domain::execution::ExecutionStatus::Cancelled
        ) {
            stored.running_states.clear();
        }
        tenant_executions.insert(execution.id, stored);
        Ok(())
    }

    async fn save_child_for_tenant(
        &self,
        tenant_id: &TenantId,
        first: crate::domain::execution::ExecutionId,
        child: &crate::domain::workflow::WorkflowExecution,
        at_most: u32,
    ) -> Result<crate::domain::repository::ChildSaved, RepositoryError> {
        use crate::domain::repository::ChildSaved;
        let mut executions = self.executions.write().unwrap();
        if executions.values().any(|runs| runs.contains_key(&child.id)) {
            return Ok(ChildSaved::AlreadyThere);
        }
        let runs = executions.entry(tenant_id.clone()).or_default();
        if !runs.contains_key(&first) {
            return Err(RepositoryError::NotFound(format!(
                "workflow execution {first}"
            )));
        }
        let below = runs
            .values()
            .filter(|run| {
                let mut above = run.parent_execution_id;
                while let Some(id) = above {
                    if id == first {
                        return true;
                    }
                    above = runs.get(&id).and_then(|run| run.parent_execution_id);
                }
                false
            })
            .count();
        if below >= at_most as usize {
            return Ok(ChildSaved::LimitReached);
        }
        runs.insert(child.id, child.clone());
        Ok(ChildSaved::Saved)
    }

    async fn add_running_state(
        &self,
        tenant_id: &TenantId,
        execution_id: crate::domain::execution::ExecutionId,
        state: &crate::domain::workflow::StateName,
    ) -> Result<(), RepositoryError> {
        let mut executions = self.executions.write().unwrap();
        if let Some(execution) = executions
            .get_mut(tenant_id)
            .and_then(|tenant| tenant.get_mut(&execution_id))
        {
            let ended = matches!(
                execution.status,
                crate::domain::execution::ExecutionStatus::Completed
                    | crate::domain::execution::ExecutionStatus::Failed
                    | crate::domain::execution::ExecutionStatus::Cancelled
            );
            if !ended && !execution.running_states.contains(state) {
                execution.running_states.push(state.clone());
            }
        }
        Ok(())
    }

    async fn remove_running_state(
        &self,
        tenant_id: &TenantId,
        execution_id: crate::domain::execution::ExecutionId,
        state: &crate::domain::workflow::StateName,
    ) -> Result<(), RepositoryError> {
        let mut executions = self.executions.write().unwrap();
        if let Some(execution) = executions
            .get_mut(tenant_id)
            .and_then(|tenant| tenant.get_mut(&execution_id))
        {
            execution.running_states.retain(|running| running != state);
        }
        Ok(())
    }

    async fn find_by_id_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: crate::domain::execution::ExecutionId,
    ) -> Result<Option<crate::domain::workflow::WorkflowExecution>, RepositoryError> {
        let executions = self.executions.read().unwrap();
        Ok(executions
            .get(tenant_id)
            .and_then(|tenant_execs| tenant_execs.get(&id))
            .cloned())
    }

    async fn find_tenant_id_by_execution(
        &self,
        id: crate::domain::execution::ExecutionId,
    ) -> Result<Option<TenantId>, RepositoryError> {
        let executions = self.executions.read().unwrap();
        Ok(executions.iter().find_map(|(tenant_id, tenant_execs)| {
            tenant_execs.contains_key(&id).then(|| tenant_id.clone())
        }))
    }

    async fn find_active_for_tenant(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Vec<crate::domain::workflow::WorkflowExecution>, RepositoryError> {
        let executions = self.executions.read().unwrap();
        Ok(executions
            .get(tenant_id)
            .into_iter()
            .flat_map(|tenant_execs| tenant_execs.values())
            .filter(|e| e.status == crate::domain::execution::ExecutionStatus::Running)
            .cloned()
            .collect())
    }

    async fn find_by_workflow_for_tenant(
        &self,
        tenant_id: &TenantId,
        workflow_id: crate::domain::workflow::WorkflowId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<crate::domain::workflow::WorkflowExecution>, RepositoryError> {
        let executions = self.executions.read().unwrap();
        let mut list: Vec<_> = executions
            .get(tenant_id)
            .map(|tenant_execs| {
                tenant_execs
                    .values()
                    .filter(|execution| execution.workflow_id == workflow_id)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        list.sort_by_key(|e| Reverse(e.started_at));
        Ok(list.into_iter().skip(offset).take(limit).collect())
    }

    async fn save_started(
        &self,
        tenant_id: &TenantId,
        execution: &crate::domain::workflow::WorkflowExecution,
    ) -> Result<bool, RepositoryError> {
        let recorded = self.find_by_id_for_tenant(tenant_id, execution.id).await?;
        let pending = crate::domain::execution::ExecutionStatus::Pending;
        if recorded.is_some_and(|run| run.status != pending) {
            return Ok(false);
        }
        self.save_for_tenant(tenant_id, execution).await?;
        Ok(true)
    }

    async fn save_unfinished(
        &self,
        tenant_id: &TenantId,
        execution: &crate::domain::workflow::WorkflowExecution,
    ) -> Result<bool, RepositoryError> {
        use crate::domain::execution::ExecutionStatus;
        let recorded = self.find_by_id_for_tenant(tenant_id, execution.id).await?;
        if recorded.is_some_and(|run| {
            !matches!(
                run.status,
                ExecutionStatus::Pending | ExecutionStatus::Running
            )
        }) {
            return Ok(false);
        }
        self.save_for_tenant(tenant_id, execution).await?;
        Ok(true)
    }

    async fn claim_edge_host(
        &self,
        tenant_id: &TenantId,
        execution_id: ExecutionId,
        edge: uuid::Uuid,
    ) -> Result<bool, RepositoryError> {
        use crate::domain::execution::ExecutionStatus;
        let mut executions = self.executions.write().unwrap();
        let of_tenant = executions.get(tenant_id);
        let busy = of_tenant.into_iter().flat_map(HashMap::values).any(|run| {
            run.edge_id == Some(edge)
                && run.id != execution_id
                && matches!(
                    run.status,
                    ExecutionStatus::Pending | ExecutionStatus::Running
                )
        });
        let waiting = executions
            .get_mut(tenant_id)
            .and_then(|tenant| tenant.get_mut(&execution_id))
            .filter(|run| run.status == ExecutionStatus::Pending)
            .filter(|run| run.edge_id.is_none_or(|its| its == edge));
        let Some(run) = waiting.filter(|_| !busy) else {
            return Ok(false);
        };
        run.edge_id = Some(edge);
        run.last_transition_at = chrono::Utc::now();
        Ok(true)
    }

    async fn update_temporal_linkage_for_tenant(
        &self,
        _tenant_id: &TenantId,
        _execution_id: ExecutionId,
        _temporal_workflow_id: &str,
        _temporal_run_id: &str,
    ) -> Result<(), RepositoryError> {
        Ok(())
    }

    async fn append_event(
        &self,
        execution_id: ExecutionId,
        sequence_number: i64,
        event_type: String,
        payload: serde_json::Value,
        iteration_number: Option<u8>,
    ) -> Result<(), RepositoryError> {
        let mut events = self.events.write().unwrap();
        let trail = events.entry(execution_id).or_default();
        // A sequence already stored stays as it is, as the Postgres
        // repository's ON CONFLICT DO NOTHING keeps it.
        if trail.iter().any(|event| event.sequence == sequence_number) {
            return Ok(());
        }
        trail.push(crate::domain::workflow::WorkflowExecutionEventRecord {
            sequence: sequence_number,
            event_type,
            state_name: None,
            iteration_number,
            payload,
            recorded_at: chrono::Utc::now(),
        });
        trail.sort_by_key(|event| event.sequence);
        Ok(())
    }

    async fn find_events_by_execution(
        &self,
        id: ExecutionId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<crate::domain::workflow::WorkflowExecutionEventRecord>, RepositoryError> {
        let events = self.events.read().unwrap();
        let trail = events.get(&id).into_iter().flatten();
        Ok(trail.skip(offset).take(limit).cloned().collect())
    }

    async fn count_by_workflow_for_tenant(
        &self,
        tenant_id: &TenantId,
        workflow_id: crate::domain::workflow::WorkflowId,
    ) -> Result<i64, RepositoryError> {
        let executions = self.executions.read().unwrap();
        let count = executions
            .get(tenant_id)
            .map(|tenant_execs| {
                tenant_execs
                    .values()
                    .filter(|e| e.workflow_id == workflow_id)
                    .count() as i64
            })
            .unwrap_or(0);
        Ok(count)
    }

    async fn list_paginated_for_tenant(
        &self,
        tenant_id: &TenantId,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<crate::domain::workflow::WorkflowExecution>, RepositoryError> {
        let executions = self.executions.read().unwrap();
        let mut list: Vec<_> = executions
            .get(tenant_id)
            .map(|tenant_execs| tenant_execs.values().cloned().collect())
            .unwrap_or_default();
        list.sort_by_key(|e| Reverse(e.started_at));
        Ok(list.into_iter().skip(offset).take(limit).collect())
    }

    async fn list_paginated_all(
        &self,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<crate::domain::workflow::WorkflowExecution>, RepositoryError> {
        let executions = self.executions.read().unwrap();
        let mut list: Vec<crate::domain::workflow::WorkflowExecution> = executions
            .values()
            .flat_map(|tenant_execs| tenant_execs.values().cloned())
            .collect();
        list.sort_by_key(|e| Reverse(e.started_at));
        Ok(list.into_iter().skip(offset).take(limit).collect())
    }
}

// ============================================================================
// In-Memory StorageEventRepository (for testing)
// ============================================================================

#[derive(Clone)]
pub struct InMemoryStorageEventRepository {
    events: Arc<RwLock<Vec<crate::domain::events::StorageEvent>>>,
}

impl InMemoryStorageEventRepository {
    pub fn new() -> Self {
        Self {
            events: Arc::new(RwLock::new(Vec::new())),
        }
    }

    /// The owner of a refused operation, a run or a person; `None` for an
    /// event that is no refusal.
    fn refusal_owner(
        event: &crate::domain::events::StorageEvent,
    ) -> Option<(Option<uuid::Uuid>, Option<uuid::Uuid>, Option<String>)> {
        use crate::domain::events::StorageEvent;
        match event {
            StorageEvent::PathTraversalBlocked {
                execution_id,
                workflow_execution_id,
                ..
            }
            | StorageEvent::FilesystemPolicyViolation {
                execution_id,
                workflow_execution_id,
                ..
            }
            | StorageEvent::UnauthorizedVolumeAccess {
                execution_id,
                workflow_execution_id,
                ..
            } => Some((execution_id.map(|id| id.0), *workflow_execution_id, None)),
            StorageEvent::QuotaExceeded {
                execution_id,
                workflow_execution_id,
                user_id,
                ..
            } => Some((
                execution_id.map(|id| id.0),
                *workflow_execution_id,
                user_id.clone(),
            )),
            _ => None,
        }
    }
}

impl Default for InMemoryStorageEventRepository {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl StorageEventRepository for InMemoryStorageEventRepository {
    async fn save(
        &self,
        event: &crate::domain::events::StorageEvent,
    ) -> Result<(), RepositoryError> {
        let mut events = self.events.write().unwrap();
        events.push(event.clone());
        Ok(())
    }

    async fn find_by_execution(
        &self,
        execution_id: ExecutionId,
        limit: Option<usize>,
    ) -> Result<Vec<crate::domain::events::StorageEvent>, RepositoryError> {
        let events = self.events.read().unwrap();
        let mut results: Vec<_> = events
            .iter()
            .filter(|e| {
                use crate::domain::events::StorageEvent;
                match e {
                    StorageEvent::FileOpened {
                        execution_id: eid, ..
                    } => *eid == Some(execution_id),
                    StorageEvent::FileRead {
                        execution_id: eid, ..
                    } => *eid == Some(execution_id),
                    StorageEvent::FileWritten {
                        execution_id: eid, ..
                    } => *eid == Some(execution_id),
                    StorageEvent::FileClosed {
                        execution_id: eid, ..
                    } => *eid == Some(execution_id),
                    StorageEvent::DirectoryListed {
                        execution_id: eid, ..
                    } => *eid == Some(execution_id),
                    StorageEvent::FileCreated {
                        execution_id: eid, ..
                    } => *eid == Some(execution_id),
                    StorageEvent::FileDeleted {
                        execution_id: eid, ..
                    } => *eid == Some(execution_id),
                    StorageEvent::PathTraversalBlocked {
                        execution_id: eid, ..
                    } => *eid == Some(execution_id),
                    StorageEvent::FilesystemPolicyViolation {
                        execution_id: eid, ..
                    } => *eid == Some(execution_id),
                    StorageEvent::QuotaExceeded {
                        execution_id: eid, ..
                    } => *eid == Some(execution_id),
                    StorageEvent::UnauthorizedVolumeAccess {
                        execution_id: eid, ..
                    } => *eid == Some(execution_id),
                }
            })
            .cloned()
            .collect();

        // Apply limit if specified
        if let Some(limit) = limit {
            results.truncate(limit);
        }

        Ok(results)
    }

    async fn find_by_volume(
        &self,
        volume_id: crate::domain::volume::VolumeId,
        limit: Option<usize>,
    ) -> Result<Vec<crate::domain::events::StorageEvent>, RepositoryError> {
        let events = self.events.read().unwrap();
        let mut results: Vec<_> = events
            .iter()
            .filter(|e| {
                use crate::domain::events::StorageEvent;
                match e {
                    StorageEvent::FileOpened { volume_id: vid, .. } => *vid == volume_id,
                    StorageEvent::FileRead { volume_id: vid, .. } => *vid == volume_id,
                    StorageEvent::FileWritten { volume_id: vid, .. } => *vid == volume_id,
                    StorageEvent::FileClosed { volume_id: vid, .. } => *vid == volume_id,
                    StorageEvent::DirectoryListed { volume_id: vid, .. } => *vid == volume_id,
                    StorageEvent::FileCreated { volume_id: vid, .. } => *vid == volume_id,
                    StorageEvent::FileDeleted { volume_id: vid, .. } => *vid == volume_id,
                    StorageEvent::FilesystemPolicyViolation { volume_id: vid, .. } => {
                        *vid == volume_id
                    }
                    StorageEvent::QuotaExceeded { volume_id: vid, .. } => *vid == volume_id,
                    StorageEvent::UnauthorizedVolumeAccess { volume_id: vid, .. } => {
                        *vid == volume_id
                    }
                    // PathTraversalBlocked doesn't have volume_id
                    StorageEvent::PathTraversalBlocked { .. } => false,
                }
            })
            .cloned()
            .collect();

        // Apply limit if specified
        if let Some(limit) = limit {
            results.truncate(limit);
        }

        Ok(results)
    }

    async fn find_recent_violations(
        &self,
        per_owner: usize,
        limit: usize,
    ) -> Result<Vec<crate::domain::events::StorageEvent>, RepositoryError> {
        let events = self.events.read().unwrap();
        let mut shown = HashMap::new();
        let mut violations = Vec::new();
        // Stored oldest first: the newest is the last.
        for event in events.iter().rev() {
            if violations.len() >= limit {
                break;
            }
            let Some(owner) = Self::refusal_owner(event) else {
                continue;
            };
            let of_owner: &mut usize = shown.entry(owner).or_insert(0);
            if *of_owner < per_owner {
                *of_owner += 1;
                violations.push(event.clone());
            }
        }
        Ok(violations)
    }

    async fn count_violations(&self) -> Result<u64, RepositoryError> {
        let events = self.events.read().unwrap();
        Ok(events
            .iter()
            .filter(|event| Self::refusal_owner(event).is_some())
            .count() as u64)
    }
}

// ============================================================================
// In-Memory VolumeRepository (for testing)
// ============================================================================

#[derive(Clone)]
pub struct InMemoryVolumeRepository {
    volumes: Arc<RwLock<HashMap<crate::domain::volume::VolumeId, crate::domain::volume::Volume>>>,
}

impl InMemoryVolumeRepository {
    pub fn new() -> Self {
        Self {
            volumes: Arc::new(RwLock::new(HashMap::new())),
        }
    }
}

impl Default for InMemoryVolumeRepository {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl crate::domain::repository::VolumeRepository for InMemoryVolumeRepository {
    async fn save(&self, volume: &crate::domain::volume::Volume) -> Result<(), RepositoryError> {
        let mut volumes = self.volumes.write().unwrap();
        if volumes
            .get(&volume.id)
            .is_some_and(|stored| !stored.status.may_be_saved_as(volume.status))
        {
            return Err(RepositoryError::NotFound(format!(
                "volume {} is being deleted or is deleted; nothing was saved",
                volume.id
            )));
        }
        volumes.insert(volume.id, volume.clone());
        Ok(())
    }

    async fn find_by_id(
        &self,
        id: crate::domain::volume::VolumeId,
    ) -> Result<Option<crate::domain::volume::Volume>, RepositoryError> {
        let volumes = self.volumes.read().unwrap();
        Ok(volumes.get(&id).cloned())
    }

    async fn find_by_tenant(
        &self,
        tenant_id: crate::domain::volume::TenantId,
    ) -> Result<Vec<crate::domain::volume::Volume>, RepositoryError> {
        let volumes = self.volumes.read().unwrap();
        Ok(volumes
            .values()
            .filter(|v| v.tenant_id == tenant_id)
            .cloned()
            .collect())
    }

    async fn find_expired(&self) -> Result<Vec<crate::domain::volume::Volume>, RepositoryError> {
        let volumes = self.volumes.read().unwrap();
        let now = chrono::Utc::now();
        Ok(volumes
            .values()
            .filter(|v| {
                // Check if volume has an expiration time and it has passed
                if let Some(expires_at) = v.expires_at {
                    expires_at < now
                } else {
                    false
                }
            })
            .cloned()
            .collect())
    }

    async fn find_owned_by_people(
        &self,
    ) -> Result<Vec<crate::domain::volume::Volume>, RepositoryError> {
        use crate::domain::volume::{VolumeOwnership, VolumeStatus};

        let volumes = self.volumes.read().unwrap();
        Ok(volumes
            .values()
            .filter(|v| {
                matches!(v.ownership, VolumeOwnership::Persistent { .. })
                    && !matches!(
                        v.status,
                        VolumeStatus::Deleting | VolumeStatus::Deleted | VolumeStatus::Failed
                    )
            })
            .cloned()
            .collect())
    }

    async fn find_deleting(
        &self,
        limit: i64,
    ) -> Result<Vec<crate::domain::volume::Volume>, RepositoryError> {
        let volumes = self.volumes.read().unwrap();
        Ok(volumes
            .values()
            .filter(|v| v.status == crate::domain::volume::VolumeStatus::Deleting)
            .take(usize::try_from(limit).unwrap_or_default())
            .cloned()
            .collect())
    }

    async fn find_by_ownership(
        &self,
        ownership: &crate::domain::volume::VolumeOwnership,
    ) -> Result<Vec<crate::domain::volume::Volume>, RepositoryError> {
        let volumes = self.volumes.read().unwrap();
        Ok(volumes
            .values()
            .filter(|v| v.ownership == *ownership)
            .cloned()
            .collect())
    }

    async fn delete(&self, id: crate::domain::volume::VolumeId) -> Result<(), RepositoryError> {
        let mut volumes = self.volumes.write().unwrap();
        volumes.remove(&id);
        Ok(())
    }

    async fn find_by_owner(
        &self,
        tenant_id: &crate::domain::volume::TenantId,
        owner_user_id: &str,
    ) -> Result<Vec<crate::domain::volume::Volume>, RepositoryError> {
        let volumes = self.volumes.read().unwrap();
        Ok(volumes
            .values()
            .filter(|v| {
                v.tenant_id == *tenant_id
                    && !matches!(
                        v.status,
                        crate::domain::volume::VolumeStatus::Deleting
                            | crate::domain::volume::VolumeStatus::Deleted
                    )
                    && matches!(&v.ownership, crate::domain::volume::VolumeOwnership::Persistent { owner } if owner == owner_user_id)
            })
            .cloned()
            .collect())
    }

    async fn count_by_owner(
        &self,
        tenant_id: &crate::domain::volume::TenantId,
        owner_user_id: &str,
    ) -> Result<u32, RepositoryError> {
        let volumes = self.volumes.read().unwrap();
        let count = volumes
            .values()
            .filter(|v| v.counts_against_quota())
            .filter(|v| {
                v.tenant_id == *tenant_id
                    && !matches!(
                        v.status,
                        crate::domain::volume::VolumeStatus::Deleting
                            | crate::domain::volume::VolumeStatus::Deleted
                    )
                    && matches!(&v.ownership, crate::domain::volume::VolumeOwnership::Persistent { owner } if owner == owner_user_id)
            })
            .count();
        Ok(count as u32)
    }

    async fn sum_allocated_size_by_owner(
        &self,
        tenant_id: &crate::domain::volume::TenantId,
        owner_user_id: &str,
    ) -> Result<u64, RepositoryError> {
        let volumes = self.volumes.read().unwrap();
        let total = volumes
            .values()
            .filter(|v| v.counts_against_quota())
            .filter(|v| {
                v.tenant_id == *tenant_id
                    && !matches!(
                        v.status,
                        crate::domain::volume::VolumeStatus::Deleting
                            | crate::domain::volume::VolumeStatus::Deleted
                    )
                    && matches!(&v.ownership, crate::domain::volume::VolumeOwnership::Persistent { owner } if owner == owner_user_id)
            })
            .map(|v| v.size_limit_bytes)
            .sum();
        Ok(total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // Bring the trait into scope so trait methods (`save_for_tenant`,
    // `list_paginated_all`, etc.) can be invoked on the in-memory repo
    // structs in test bodies. The trait is only needed in test code; the
    // production `impl` blocks live in sibling files where the trait is
    // imported directly.
    use crate::domain::repository::WorkflowExecutionRepository;

    /// `VolumeStatus::may_be_saved_as`, held by the store in memory.
    #[tokio::test]
    async fn the_status_of_a_volume_in_deletion_only_moves_on() {
        use crate::domain::repository::VolumeRepository;
        use crate::domain::volume::{
            StorageClass, Volume, VolumeBackend, VolumeOwnership, VolumeStatus,
        };

        let repo = InMemoryVolumeRepository::new();
        let mut volume = Volume::new(
            "first".to_string(),
            TenantId::consumer(),
            StorageClass::persistent(),
            VolumeBackend::HostPath {
                path: "/aegis/volumes/local/first".into(),
            },
            1024,
            VolumeOwnership::persistent("user-372"),
        )
        .unwrap();
        volume.mark_available().unwrap();
        repo.save(&volume).await.unwrap();
        let available = volume.clone();

        volume.mark_deleting().unwrap();
        repo.save(&volume).await.unwrap();
        let deleting = volume.clone();
        assert!(repo.save(&available).await.is_err());
        let stored = repo.find_by_id(volume.id).await.unwrap().unwrap();
        assert_eq!(stored.status, VolumeStatus::Deleting);

        volume.mark_deleted().unwrap();
        repo.save(&volume).await.unwrap();
        assert!(repo.save(&available).await.is_err());
        assert!(repo.save(&deleting).await.is_err());
        let stored = repo.find_by_id(volume.id).await.unwrap().unwrap();
        assert_eq!(stored.status, VolumeStatus::Deleted);
    }

    #[tokio::test]
    async fn test_in_memory_agent_repository_basic() {
        let repo = InMemoryAgentRepository::new();
        let tenant = TenantId::consumer();

        // Test with empty repository
        let all_agents = repo.list_all_for_tenant(&tenant).await.unwrap();
        assert_eq!(all_agents.len(), 0);

        // Test finding non-existent agent
        let non_existent_id = AgentId::new();
        let result = repo
            .find_by_id_for_tenant(&tenant, non_existent_id)
            .await
            .unwrap();
        assert!(result.is_none());

        // Test finding by non-existent name
        let result = repo
            .find_by_name_for_tenant(&tenant, "non-existent")
            .await
            .unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn test_in_memory_execution_repository_basic() {
        let repo = InMemoryExecutionRepository::new();
        let tenant = TenantId::consumer();

        // Test with empty repository
        let agent_id = AgentId::new();
        let agent_executions = repo
            .find_by_agent_for_tenant(&tenant, agent_id, 100, 0)
            .await
            .unwrap();
        assert_eq!(agent_executions.len(), 0);

        // Test finding non-existent execution
        let execution_id = ExecutionId::new();
        let result = repo
            .find_by_id_for_tenant(&tenant, execution_id)
            .await
            .unwrap();
        assert!(result.is_none());

        // Test deleting non-existent execution (should not error)
        let delete_result = repo.delete_for_tenant(&tenant, execution_id).await;
        assert!(delete_result.is_ok());
    }

    /// The store itself keeps an execution that has not ended.
    #[tokio::test]
    async fn an_execution_that_has_not_ended_is_not_deleted() {
        use crate::domain::execution::ExecutionStatus;
        let repo = InMemoryExecutionRepository::new();
        let tenant = TenantId::consumer();
        let mut run = make_execution(&tenant, 0);
        for (status, stays) in [
            (ExecutionStatus::Pending, true),
            (ExecutionStatus::Running, true),
            (ExecutionStatus::Completed, false),
        ] {
            run.status = status.clone();
            repo.save_for_tenant(&tenant, &run).await.unwrap();
            repo.delete_for_tenant(&tenant, run.id).await.unwrap();
            let after = repo.find_by_id_for_tenant(&tenant, run.id).await.unwrap();
            assert_eq!(after.is_some(), stays, "{status:?}");
        }
    }

    fn make_execution(tenant: &TenantId, started_secs: i64) -> Execution {
        let mut exec = Execution::new(
            AgentId::new(),
            crate::domain::execution::ExecutionInput {
                intent: Some("t".into()),
                input: serde_json::json!({}),
                workspace_volume_id: None,
                workspace_volume_mount_path: None,
                workspace_remote_path: None,
                workflow_execution_id: None,
                attachments: Vec::new(),
            },
            5,
            "aegis-system-operator".into(),
        );
        exec.tenant_id = tenant.clone();
        exec.started_at = chrono::DateTime::from_timestamp(started_secs, 0).unwrap();
        exec
    }

    /// AEGIS DEC-83 c7 (CLAUSE-1040), ITEM-219: an operator's read of an
    /// execution by an id its request carried goes through the explicit
    /// operator lookup, never `find_by_id_unscoped`. Only an escalated scope
    /// (ADR-129 D17) opens that lookup, and it answers the execution in
    /// whatever tenant holds it, and none for an id no tenant holds.
    #[tokio::test]
    async fn operator_lookup_reads_another_tenants_execution_by_id() {
        use crate::domain::iam::tenant_scope::EscalationScope;
        use crate::domain::iam::{AegisRole, IdentityKind, TenantScope};
        use crate::domain::repository::OperatorRead;

        let repo = InMemoryExecutionRepository::new();
        let t_a = TenantId::new("t-a".to_string()).unwrap();
        let e_a = make_execution(&t_a, 1000);
        repo.save_for_tenant(&t_a, &e_a).await.unwrap();

        let plain = TenantScope::new(
            TenantId::system(),
            IdentityKind::Operator {
                aegis_role: AegisRole::Operator,
            },
        );
        assert!(
            OperatorRead::of_scope(&plain).is_none(),
            "a scope with no escalation opens no operator lookup"
        );
        let escalated = plain.with_operator_escalation(EscalationScope {
            aegis_role: AegisRole::Operator,
        });
        let read = OperatorRead::of_scope(&escalated)
            .expect("an escalated scope opens the operator lookup");

        let found = repo
            .find_by_id_for_operator(&read, e_a.id)
            .await
            .unwrap()
            .expect("the operator reads the execution of tenant t-a");
        assert_eq!(found.id, e_a.id);
        assert_eq!(found.tenant_id, t_a);
        assert!(repo
            .find_by_id_for_operator(&read, ExecutionId::new())
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn list_recent_all_paginated_returns_rows_from_multiple_tenants() {
        let repo = InMemoryExecutionRepository::new();
        let t_a = TenantId::new("t-a".to_string()).unwrap();
        let t_b = TenantId::new("t-b".to_string()).unwrap();
        let e_a = make_execution(&t_a, 1000);
        let e_b = make_execution(&t_b, 2000);
        repo.save_for_tenant(&t_a, &e_a).await.unwrap();
        repo.save_for_tenant(&t_b, &e_b).await.unwrap();

        let rows = repo.list_recent_all_paginated(100, 0).await.unwrap();
        assert_eq!(rows.len(), 2);
        let tenants: Vec<_> = rows.iter().map(|e| e.tenant_id.clone()).collect();
        assert!(tenants.contains(&t_a));
        assert!(tenants.contains(&t_b));
    }

    #[tokio::test]
    async fn list_recent_all_paginated_orders_newest_first() {
        let repo = InMemoryExecutionRepository::new();
        let t_a = TenantId::new("t-a".to_string()).unwrap();
        let t_b = TenantId::new("t-b".to_string()).unwrap();
        let older = make_execution(&t_a, 1000);
        let newer = make_execution(&t_b, 2000);
        repo.save_for_tenant(&t_a, &older).await.unwrap();
        repo.save_for_tenant(&t_b, &newer).await.unwrap();

        let rows = repo.list_recent_all_paginated(100, 0).await.unwrap();
        assert_eq!(rows[0].id, newer.id);
        assert_eq!(rows[1].id, older.id);
    }

    #[tokio::test]
    async fn list_recent_all_paginated_respects_offset_and_limit() {
        let repo = InMemoryExecutionRepository::new();
        let t = TenantId::new("t-a".to_string()).unwrap();
        for i in 0..5 {
            let e = make_execution(&t, 1000 + i);
            repo.save_for_tenant(&t, &e).await.unwrap();
        }
        let page1 = repo.list_recent_all_paginated(2, 0).await.unwrap();
        let page2 = repo.list_recent_all_paginated(2, 2).await.unwrap();
        assert_eq!(page1.len(), 2);
        assert_eq!(page2.len(), 2);
        assert_ne!(page1[0].id, page2[0].id);
    }

    /// A tenant's executions page by offset, newest first: the rows after
    /// the first `offset`, at most `limit`, another tenant's never among
    /// them (row `executions-list-no-offset-2026-10-21`).
    #[tokio::test]
    async fn find_recent_for_tenant_answers_the_rows_after_the_offset() {
        let repo = InMemoryExecutionRepository::new();
        let t = TenantId::new("t-a".to_string()).unwrap();
        let other = TenantId::new("t-b".to_string()).unwrap();
        let mut ids = Vec::new();
        for i in 0..5 {
            let e = make_execution(&t, 1000 + i);
            repo.save_for_tenant(&t, &e).await.unwrap();
            ids.push(e.id);
            let o = make_execution(&other, 1000 + i);
            repo.save_for_tenant(&other, &o).await.unwrap();
        }
        ids.reverse();
        let page = |rows: Vec<Execution>| rows.iter().map(|e| e.id).collect::<Vec<_>>();
        let second = page(repo.find_recent_for_tenant(&t, 2, 2).await.unwrap());
        let last = page(repo.find_recent_for_tenant(&t, 2, 4).await.unwrap());
        let past = page(repo.find_recent_for_tenant(&t, 2, 5).await.unwrap());
        println!("offset 2: {second:?}; offset 4: {last:?}; offset 5: {past:?}");
        assert_eq!(second, ids[2..4].to_vec());
        assert_eq!(last, ids[4..5].to_vec());
        assert!(past.is_empty());
    }

    /// One agent's executions page by offset, newest first, another agent's
    /// never among them.
    #[tokio::test]
    async fn find_by_agent_for_tenant_answers_the_rows_after_the_offset() {
        let repo = InMemoryExecutionRepository::new();
        let t = TenantId::new("t-a".to_string()).unwrap();
        let agent = AgentId::new();
        let mut ids = Vec::new();
        for i in 0..5 {
            let mut e = make_execution(&t, 1000 + 2 * i);
            e.agent_id = agent;
            repo.save_for_tenant(&t, &e).await.unwrap();
            ids.push(e.id);
            let o = make_execution(&t, 1001 + 2 * i);
            repo.save_for_tenant(&t, &o).await.unwrap();
        }
        ids.reverse();
        let rows = repo
            .find_by_agent_for_tenant(&t, agent, 2, 1)
            .await
            .unwrap();
        let page: Vec<_> = rows.iter().map(|e| e.id).collect();
        println!("agent, limit 2, offset 1: {page:?}");
        assert_eq!(page, ids[1..3].to_vec());
    }

    fn make_workflow_exec(
        tenant: &TenantId,
        started_secs: i64,
    ) -> crate::domain::workflow::WorkflowExecution {
        use crate::domain::workflow::{Blackboard, WorkflowExecution, WorkflowId};
        WorkflowExecution {
            key_scopes: None,
            workload_initiator: None,
            seal_attestation: None,
            id: ExecutionId::new(),
            workflow_id: WorkflowId::new(),
            tenant_id: tenant.clone(),
            status: crate::domain::execution::ExecutionStatus::Running,
            current_state: crate::domain::workflow::StateName::new("start").unwrap(),
            blackboard: Blackboard::new(),
            input: serde_json::json!({}),
            state_outputs: std::collections::HashMap::new(),
            final_output: None,
            started_at: chrono::DateTime::from_timestamp(started_secs, 0).unwrap(),
            last_transition_at: chrono::DateTime::from_timestamp(started_secs, 0).unwrap(),
            initiating_user_sub: None,
            initiating_identity_kind: None,
            security_context_name: "aegis-system-operator".to_string(),
            parent_execution_id: None,
            running_states: Vec::new(),
            edge_id: None,
        }
    }

    #[tokio::test]
    async fn list_paginated_all_workflow_executions_aggregates_across_tenants() {
        let repo = InMemoryWorkflowExecutionRepository::new();
        let t_a = TenantId::new("t-a".to_string()).unwrap();
        let t_b = TenantId::new("t-b".to_string()).unwrap();
        let older = make_workflow_exec(&t_a, 1000);
        let newer = make_workflow_exec(&t_b, 2000);
        repo.save_for_tenant(&t_a, &older).await.unwrap();
        repo.save_for_tenant(&t_b, &newer).await.unwrap();

        let rows = repo.list_paginated_all(100, 0).await.unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id, newer.id);
        assert_eq!(rows[1].id, older.id);
    }

    #[tokio::test]
    async fn list_paginated_all_workflow_executions_respects_pagination() {
        let repo = InMemoryWorkflowExecutionRepository::new();
        let t = TenantId::new("t-a".to_string()).unwrap();
        for i in 0..5 {
            let e = make_workflow_exec(&t, 1000 + i);
            repo.save_for_tenant(&t, &e).await.unwrap();
        }
        let p1 = repo.list_paginated_all(2, 0).await.unwrap();
        let p2 = repo.list_paginated_all(2, 2).await.unwrap();
        assert_eq!(p1.len(), 2);
        assert_eq!(p2.len(), 2);
        assert_ne!(p1[0].id, p2[0].id);
    }

    #[tokio::test]
    async fn test_in_memory_workflow_repository_basic() {
        let repo = InMemoryWorkflowRepository::new();
        let tenant = TenantId::consumer();

        // Test with empty repository
        let all_workflows = repo.list_all_for_tenant(&tenant).await.unwrap();
        assert_eq!(all_workflows.len(), 0);

        // Test finding non-existent workflow
        let workflow_id = WorkflowId::new();
        let result = repo
            .find_by_id_for_tenant(&tenant, workflow_id)
            .await
            .unwrap();
        assert!(result.is_none());

        // Test finding by non-existent name
        let result = repo
            .find_by_name_for_tenant(&tenant, "non-existent")
            .await
            .unwrap();
        assert!(result.is_none());
    }
}

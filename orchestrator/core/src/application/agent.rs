// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Agent Lifecycle Application Service (BC-1)
//!
//! Defines [`AgentLifecycleService`] — the primary interface for managing agent
//! manifest registration, retrieval, and removal. The concrete implementation lives
//! in [`crate::application::lifecycle::StandardAgentLifecycleService`].
//!
//! ## Relationship to other contexts
//!
//! - The Execution Context (BC-2) calls [`AgentLifecycleService::get_agent_for_tenant`] before
//!   every execution to resolve the manifest and security policy.
//! - The Zaru client (BC-12) calls `deploy_agent` / `list_agents` via the gRPC API.
//! - Agent manifests drive the `SecurityContext` name used to initialise SEAL sessions.
//!
//! # Code Quality Principles
//!
//! - Treat manifest validation as a hard boundary before persistence or execution.
//! - Keep the service interface transport-agnostic and side-effect free beyond its repository.
//! - Fail closed on malformed or incomplete agent definitions.

use crate::domain::agent::{Agent, AgentId, AgentManifest, AgentScope};
// AgentScope retained: used in `deploy_agent_for_tenant` signature.
use crate::domain::iam::{IdentityKind, UserIdentity};
use crate::domain::repository::AgentVersion;
use crate::domain::tenant::TenantId;
use anyhow::Result;
use async_trait::async_trait;

/// Primary interface for agent manifest management (BC-1 Agent Lifecycle Context).
///
/// All methods are async and return `anyhow::Result` to allow implementations to
/// propagate database, validation, or manifest-parsing errors upstream.
///
/// # See Also
///
/// `crate::application::lifecycle::StandardAgentLifecycleService` — the production
/// implementation backed by Postgres.
#[async_trait]
pub trait AgentLifecycleService: Send + Sync {
    async fn deploy_agent_for_tenant(
        &self,
        tenant_id: &TenantId,
        manifest: AgentManifest,
        force: bool,
        scope: AgentScope,
        caller_identity: Option<&UserIdentity>,
    ) -> Result<AgentId>;

    /// [`Self::deploy_agent_for_tenant`] with the caller known by its
    /// identity kind alone, as a tool dispatch knows it (ITEM-1472, AEGIS
    /// ADR-102 D3). The default passes no identity; the lifecycle service
    /// overrides it.
    async fn deploy_agent_as(
        &self,
        tenant_id: &TenantId,
        manifest: AgentManifest,
        force: bool,
        scope: AgentScope,
        caller: Option<&IdentityKind>,
    ) -> Result<AgentId> {
        let _ = caller;
        self.deploy_agent_for_tenant(tenant_id, manifest, force, scope, None)
            .await
    }

    async fn get_agent_for_tenant(&self, tenant_id: &TenantId, id: AgentId) -> Result<Agent>;

    /// Fetch an agent by ID, checking the requesting tenant first then falling through to aegis-system.
    ///
    /// The default implementation delegates to [`Self::get_agent_for_tenant`] — concrete repository-backed
    /// implementations override this to perform an efficient single-pass fallthrough query.
    async fn get_agent_visible(&self, tenant_id: &TenantId, id: AgentId) -> Result<Agent> {
        self.get_agent_for_tenant(tenant_id, id).await
    }

    /// [`Self::get_agent_visible`], answering `None` for an id that names no
    /// agent the tenant sees and `Err` only when the read itself failed, so a
    /// caller can tell an agent that is not there from a store that cannot
    /// be reached.
    ///
    /// The default implementation cannot tell the two apart and answers
    /// `None` for both; an implementation over a store overrides it.
    async fn find_agent_visible(&self, tenant_id: &TenantId, id: AgentId) -> Result<Option<Agent>> {
        Ok(self.get_agent_visible(tenant_id, id).await.ok())
    }

    async fn update_agent_for_tenant(
        &self,
        tenant_id: &TenantId,
        id: AgentId,
        manifest: AgentManifest,
    ) -> Result<()>;

    /// [`Self::update_agent_for_tenant`] with the caller's identity kind, so
    /// a security context the update names is judged against the caller,
    /// never the tenant (ITEM-1472, AEGIS ADR-102 D3). The default passes no
    /// identity; the lifecycle service overrides it.
    async fn update_agent_as(
        &self,
        tenant_id: &TenantId,
        id: AgentId,
        manifest: AgentManifest,
        caller: Option<&IdentityKind>,
    ) -> Result<()> {
        let _ = caller;
        self.update_agent_for_tenant(tenant_id, id, manifest).await
    }

    async fn list_agents_for_tenant(&self, tenant_id: &TenantId) -> Result<Vec<Agent>>;

    async fn list_agents_visible_for_tenant(&self, tenant_id: &TenantId) -> Result<Vec<Agent>>;

    async fn lookup_agent_for_tenant(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> Result<Option<AgentId>>;

    async fn lookup_agent_visible_for_tenant(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> Result<Option<AgentId>>;

    async fn list_versions_for_tenant(
        &self,
        tenant_id: &TenantId,
        agent_id: AgentId,
    ) -> Result<Vec<AgentVersion>>;

    /// Every row of the name the tenant sees, any status, newest first: its
    /// own rows and, for a tenant other than the system's, the global rows
    /// (AEGIS ADR-148).
    async fn list_agent_versions_by_name(
        &self,
        tenant_id: &TenantId,
        name: &str,
    ) -> Result<Vec<Agent>>;

    /// Archive or unarchive the tenant's agent row named by `id_or_name`
    /// (and `version`); a built-in is answered `Global` (AEGIS ADR-148).
    /// Nothing is ever deleted: archive is how a version leaves.
    async fn change_agent_status(
        &self,
        tenant_id: &TenantId,
        id_or_name: &str,
        version: Option<&str>,
        status: crate::domain::agent::AgentStatus,
    ) -> Result<crate::domain::repository::StatusChange<Agent>>;

    /// Resolve an agent name + version to its [`AgentId`], or `None` if not found.
    async fn lookup_agent_for_tenant_with_version(
        &self,
        tenant_id: &TenantId,
        name: &str,
        version: &str,
    ) -> Result<Option<AgentId>>;
}
